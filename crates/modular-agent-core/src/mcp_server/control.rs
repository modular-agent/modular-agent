//! One MCP invocation owns one execution, its host and its operation log.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    GetExternalOutputsParams, GetExternalOutputsResponse, Operations, OutputRecord,
    operations::OperationError,
};
use crate::{
    CancellationToken, Error, Execution, ExecutionContext, Host, InterpreterConfig,
    InterpreterPurpose, Result, Value, async_trait, value_object,
};
use parking_lot::Mutex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Deserialize, JsonSchema)]
pub(super) struct ControlParams {
    /// JavaScript expression or async function body in braces. Use ma for patch operations and x for input.
    source: String,
    /// JSON input available as x. Defaults to null.
    #[serde(default)]
    input: JsonValue,
    /// Deadline for the whole session in milliseconds (default 30000).
    timeout_ms: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ControlReport {
    /// Script return value on success.
    result: JsonValue,
    /// Uncaught failure, cancellation or deadline expiry.
    pub(super) error: Option<String>,
    /// Calls submitted to the host, including caught errors. Changes are not rolled back.
    operations: Vec<Record>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Status {
    Completed,
    Failed,
    Partial,
    Interrupted,
    NotStarted,
}

#[derive(Serialize, JsonSchema)]
struct Record {
    operation: String,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    module_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl Record {
    fn new(operation: &str, input: &Value) -> Self {
        Self {
            operation: operation.into(),
            status: Status::NotStarted,
            patch_id: input.get_str("patch_id").map(str::to_owned),
            module_id: input.get_str("module_id").map(str::to_owned),
            message: None,
        }
    }
}

struct Session {
    ops: Arc<Operations>,
    start_seq: u64,
    cursors: Mutex<HashMap<String, Arc<AsyncMutex<u64>>>>,
    records: Mutex<Vec<Record>>,
    // Serialize edits in this invocation. Output waits must not block a write.
    serial: AsyncMutex<()>,
    shutdown: CancellationToken,
}

pub(super) async fn run(
    ops: Arc<Operations>,
    params: ControlParams,
    request: CancellationToken,
    shutdown: &CancellationToken,
) -> ControlReport {
    let session = Arc::new(Session::new(ops, shutdown.clone()));
    let cancel = request.child_token();
    let _revoke = cancel.clone().drop_guard();
    let execution = session.execute(params, cancel.clone());
    tokio::pin!(execution);
    let outcome = tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            cancel.cancel();
            execution.await
        }
        outcome = &mut execution => outcome,
    };
    let operations = std::mem::take(&mut *session.records.lock());
    if matches!(outcome, Err(Error::Cancelled)) {
        // rmcp drops responses to cancelled requests. Keep a local summary
        // without logging source, arguments, module values or exception text.
        for record in &operations {
            log::info!(
                "Control cancelled: {:?} {:?} patch={:?} module={:?}",
                record.operation,
                record.status,
                record.patch_id,
                record.module_id
            );
        }
    }
    let (result, error) = match outcome {
        Ok(value) => (value.to_json(), None),
        Err(error) => (JsonValue::Null, Some(error.to_string())),
    };
    ControlReport {
        result,
        error,
        operations,
    }
}

impl Session {
    fn new(ops: Arc<Operations>, shutdown: CancellationToken) -> Self {
        Self {
            start_seq: ops.ring.seq.load(std::sync::atomic::Ordering::Relaxed),
            ops,
            cursors: Mutex::new(HashMap::new()),
            records: Mutex::new(Vec::new()),
            serial: AsyncMutex::new(()),
            shutdown,
        }
    }

    async fn execute(
        self: &Arc<Self>,
        params: ControlParams,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(params.timeout_ms.unwrap_or(30_000)))
            .ok_or_else(|| Error::InvalidValue("timeout_ms".into()))?;
        let config = InterpreterConfig {
            language: "javascript".into(),
            source: params.source,
        };
        let program = self
            .ops
            .ma
            .compile_program(&config, InterpreterPurpose::Control)?;
        let Execution::Control(execution) = program.start()? else {
            return Err(Error::InvalidConfig("Expected a control execution".into()));
        };
        execution
            .run(
                Value::from_json(params.input)?,
                self.clone(),
                ExecutionContext {
                    cancel,
                    deadline: Some(deadline),
                },
            )
            .await
    }

    async fn wait_output(&self, params: WaitParams) -> Result<OutputRecord> {
        let ring = &self.ops.ring;
        let wait = async {
            if let Some(since) = params.since_seq {
                return ring.next_output(&params.channel, since).await;
            }

            // Hold only this channel's FIFO lock across the wait. Dropping the
            // future releases our place without advancing the cursor.
            let cursor = self
                .cursors
                .lock()
                .entry(params.channel.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(self.start_seq)))
                .clone();
            let mut since = cursor.lock().await;
            let record = ring.next_output(&params.channel, *since).await;
            *since = record.seq;
            record
        };
        tokio::time::timeout(Duration::from_millis(params.timeout_ms), wait)
            .await
            .map_err(|_| Error::Timeout(format!("waiting for output on {}", params.channel)))
    }

    async fn dispatch(&self, operation: &str, input: Value) -> Result<Value, OperationError> {
        let ops = &self.ops;
        // Only explicit operations are callable. In particular run_script cannot recurse.
        let value = match operation {
            "list_module_definitions" => ops.list_module_definitions().await?.into(),
            "get_module_definition" => {
                Value::from_serialize(&ops.get_module_definition(input.to_deserialize()?).await?)?
            }
            "list_patches" => Value::from_serialize(&ops.list_patches().await?)?,
            "create_patch" => {
                Value::from_serialize(&ops.create_patch(input.to_deserialize()?).await?)?
            }
            "get_patch_spec" => {
                Value::from_serialize(&ops.get_patch_spec(input.to_deserialize()?).await?)?
            }
            "add_module" => Value::from_serialize(&ops.add_module(input.to_deserialize()?).await?)?,
            "update_module_spec" => ops
                .update_module_spec(input.to_deserialize()?)
                .await?
                .into(),
            "set_module_configs" => ops
                .set_module_configs(input.to_deserialize()?)
                .await?
                .into(),
            "remove_module" => ops.remove_module(input.to_deserialize()?).await?.into(),
            "add_connection" => ops.add_connection(input.to_deserialize()?).await?.into(),
            "remove_connection" => ops.remove_connection(input.to_deserialize()?).await?.into(),
            "save_patch" => ops.save_patch(input.to_deserialize()?).await?.into(),
            "start_patch" => ops.start_patch(input.to_deserialize()?).await?.into(),
            "stop_patch" => ops.stop_patch(input.to_deserialize()?).await?.into(),
            "write_channel" => {
                let channel = required_channel(&input)?;
                let value = input
                    .get("value")
                    .ok_or_else(|| "write_channel requires a value".to_owned())?;
                ops.write_channel(channel, value.clone()).await?.into()
            }
            "get_module_errors" => {
                Value::from_serialize(&ops.get_module_errors(input.to_deserialize()?).await?)?
            }
            "get_external_outputs" => ops.get_external_outputs((&input).try_into()?).into(),
            "wait_external_output" => self.wait_output((&input).try_into()?).await?.into(),
            _ => return Err(format!("Unknown Control operation: {operation}").into()),
        };
        Ok(value)
    }
}

#[async_trait]
impl Host for Session {
    fn skipped(&self, operation: &str, input: &Value) {
        self.records.lock().push(Record::new(operation, input));
    }

    async fn call(
        &self,
        operation: &str,
        input: Value,
        context: &ExecutionContext,
    ) -> Result<Value> {
        let index = {
            let mut records = self.records.lock();
            records.push(Record::new(operation, &input));
            records.len() - 1
        };
        let _guard = if operation == "wait_external_output" {
            None
        } else {
            Some(self.serial.lock().await)
        };
        if context.cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if context.deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(Error::Timeout("Control".into()));
        }
        // If the adapter drops this future (e.g. Promise.race), the log still
        // distinguishes an in-flight operation from one waiting for the lock.
        self.records.lock()[index].status = Status::Interrupted;
        let result = self.dispatch(operation, input).await;
        let mut records = self.records.lock();
        let record = &mut records[index];
        match result {
            Ok(value) => {
                record.status = Status::Completed;
                match operation {
                    "create_patch" => {
                        record.patch_id = value.get_str("patch_id").map(str::to_owned)
                    }
                    "add_module" => {
                        record.module_id = value
                            .get_str("id")
                            .or_else(|| value.get_str("module_id"))
                            .map(str::to_owned);
                        if let Some(warning) = value.get_str("warning") {
                            record.status = Status::Partial;
                            record.message = Some(warning.to_owned());
                        }
                    }
                    _ => {}
                }
                Ok(value)
            }
            Err(error) => {
                record.status = if error.partial {
                    Status::Partial
                } else {
                    Status::Failed
                };
                record.message = Some(error.message.clone());
                Err(Error::Other(error.message))
            }
        }
    }
}

// Read only the operation's fields. Even an ignored option can hold a large
// shared branch, so deserializing the entire argument through JSON is costly.
fn required_channel(input: &Value) -> Result<String> {
    input
        .get_str("channel")
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidValue("channel".into()))
}

fn optional_uint<T: TryFrom<i64>>(input: &Value, key: &str) -> Result<Option<T>> {
    match input.get(key) {
        None | Some(Value::Unit) => Ok(None),
        Some(Value::Integer(n)) => T::try_from(*n)
            .map(Some)
            .map_err(|_| Error::InvalidValue(key.into())),
        _ => Err(Error::InvalidValue(key.into())),
    }
}

impl TryFrom<&Value> for GetExternalOutputsParams {
    type Error = Error;

    fn try_from(input: &Value) -> Result<Self> {
        if !input.is_object() {
            return Err(Error::InvalidValue("get_external_outputs options".into()));
        }
        Ok(Self {
            channel: match input.get("channel") {
                None | Some(Value::Unit) => None,
                _ => Some(required_channel(input)?),
            },
            since_seq: optional_uint(input, "since_seq")?,
            limit: optional_uint(input, "limit")?,
        })
    }
}

struct WaitParams {
    channel: String,
    since_seq: Option<u64>,
    timeout_ms: u64,
}

impl TryFrom<&Value> for WaitParams {
    type Error = Error;

    fn try_from(input: &Value) -> Result<Self> {
        Ok(Self {
            channel: required_channel(input)?,
            since_seq: optional_uint(input, "since_seq")?,
            timeout_ms: optional_uint(input, "timeout_ms")?
                .ok_or_else(|| Error::InvalidValue("timeout_ms".into()))?,
        })
    }
}

impl From<OutputRecord> for Value {
    fn from(record: OutputRecord) -> Self {
        Value::object(value_object! {
            "seq" => record.seq.into(),
            "time_ms" => record.time_ms.into(),
            "channel" => record.channel.into(),
            "value" => record.value,
        })
    }
}

impl From<GetExternalOutputsResponse> for Value {
    fn from(page: GetExternalOutputsResponse) -> Self {
        Value::object(value_object! {
            "latest_seq" => page.latest_seq.into(),
            "dropped" => page.dropped.into(),
            "outputs" => Value::array(page.outputs.into_iter().map(Value::from).collect()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChannelKey, ModularAgent, ValueArray, mcp_server::EventRing, value::JSON_VISITS};
    use serde_json::json;

    fn test_session() -> Session {
        Session::new(
            Arc::new(Operations {
                ma: ModularAgent::init().unwrap(),
                patches_dir: None,
                ring: Arc::new(EventRing::new()),
            }),
            CancellationToken::new(),
        )
    }

    #[tokio::test]
    async fn channel_relay_shares_unread_branches_without_json_visits() {
        let session = test_session();
        let context = ExecutionContext::default();
        let large: ValueArray = (0..10_000).map(Value::integer).collect();
        let payload = Value::object(value_object! {
            "large" => Value::array(large.clone()),
            "meta" => 42.into(),
        });
        session
            .ops
            .ring
            .push_output(123, "source".into(), payload.clone());
        let options = Value::object(value_object! {
            "channel" => "source".into(),
            "timeout_ms" => 1000.into(),
            "ignored" => payload,
        });

        let before = JSON_VISITS.get();
        let record = session
            .call("wait_external_output", options.clone(), &context)
            .await
            .unwrap();
        let page = session
            .call("get_external_outputs", options, &context)
            .await
            .unwrap();
        for record in [&record, &page.get_array("outputs").unwrap()[0]] {
            let value = record.get("value").unwrap();
            assert_eq!(value.get_i64("meta"), Some(42));
            assert!(large.ptr_eq(value.get_array("large").unwrap()));
            let write = Value::object(value_object! {
                "channel" => "sink".into(),
                "value" => value.clone(),
            });
            session
                .call("write_channel", write, &context)
                .await
                .unwrap();
            let sent = session
                .ops
                .ma
                .get_channel_value(&ChannelKey::global("sink"))
                .unwrap();
            assert!(large.ptr_eq(sent.get_array("large").unwrap()));
        }
        assert_eq!(JSON_VISITS.get(), before);
        session.ops.ma.quit();
    }

    #[tokio::test]
    async fn channel_calls_reject_missing_fields_and_invalid_options() {
        let session = test_session();
        for (operation, input) in [
            ("write_channel", json!({"channel": "sink"})),
            ("get_external_outputs", json!(null)),
            ("get_external_outputs", json!({"channel": false})),
            (
                "wait_external_output",
                json!({"channel": "out", "timeout_ms": null}),
            ),
        ] {
            let input = Value::from_json(input).unwrap();
            assert!(session.dispatch(operation, input).await.is_err());
        }
        assert!(
            session
                .ops
                .ma
                .get_channel_value(&ChannelKey::global("sink"))
                .is_none()
        );
        session.ops.ma.quit();
    }

    fn output_params(since_seq: Option<u64>, timeout_ms: u64) -> WaitParams {
        WaitParams {
            channel: "out".into(),
            since_seq,
            timeout_ms,
        }
    }

    #[tokio::test]
    async fn output_wait_observes_only_new_matching_records() {
        let original = test_session();
        let ring = &original.ops.ring;
        ring.push_output(1, "out".into(), Value::integer(1));
        let session = Session::new(original.ops.clone(), CancellationToken::new());
        ring.push_output(2, "another".into(), Value::integer(2));
        let wait = session.wait_output(output_params(None, 1000));
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        ring.push_output(3, "out".into(), Value::integer(3));
        let first = wait.await.unwrap();
        assert_eq!(first.seq, 3);
        ring.push_output(4, "out".into(), Value::integer(4));
        let next = session
            .wait_output(output_params(Some(first.seq), 1000))
            .await
            .unwrap();
        assert_eq!(next.seq, 4);
        let implicit = session
            .wait_output(output_params(None, 1000))
            .await
            .unwrap();
        assert_eq!(implicit.seq, next.seq);
        original.ops.ma.quit();
    }

    #[tokio::test]
    async fn output_waits_are_fifo_but_replays_and_other_sessions_are_independent() {
        let session = test_session();
        let other = Session::new(session.ops.clone(), CancellationToken::new());
        let first = session.wait_output(output_params(None, 1000));
        let second = session.wait_output(output_params(None, 1000));
        tokio::pin!(first, second);
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());

        let ring = &session.ops.ring;
        ring.push_output(1, "out".into(), Value::integer(11));
        ring.push_output(2, "out".into(), Value::integer(22));
        // Even if polled first on wakeup, the second call cannot overtake the first.
        assert!(futures_util::poll!(&mut second).is_pending());
        let independent = other.wait_output(output_params(None, 1000)).await.unwrap();
        assert_eq!(independent.seq, 1);
        for _ in 0..2 {
            let replay = session
                .wait_output(output_params(Some(0), 1000))
                .await
                .unwrap();
            assert_eq!(replay.seq, 1);
        }
        assert_eq!(first.await.unwrap().seq, 1);
        assert_eq!(second.await.unwrap().seq, 2);
        session.ops.ma.quit();
    }

    #[tokio::test]
    async fn output_timeouts_include_queueing_and_leave_the_next_record_unread() {
        let session = test_session();
        let first = session.wait_output(output_params(None, 10));
        let queued = session.wait_output(output_params(None, 10));
        let next = session.wait_output(output_params(None, 1000));
        tokio::pin!(first, queued, next);
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut queued).is_pending());
        assert!(futures_util::poll!(&mut next).is_pending());

        // Leave the lock holder unpolled until the queued wait times out.
        let result = tokio::time::timeout(Duration::from_secs(1), queued)
            .await
            .unwrap();
        assert!(matches!(result, Err(Error::Timeout(_))));
        assert!(matches!(first.await, Err(Error::Timeout(_))));
        session
            .ops
            .ring
            .push_output(1, "out".into(), Value::integer(11));
        assert_eq!(next.await.unwrap().seq, 1);
        session.ops.ma.quit();
    }

    #[tokio::test]
    async fn cancelling_active_and_queued_waits_releases_the_next_waiter() {
        let session = test_session();
        let wait = || Box::pin(session.wait_output(output_params(None, 1000)));
        let mut first = wait();
        let mut queued = wait();
        let mut next = wait();
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut queued).is_pending());
        assert!(futures_util::poll!(&mut next).is_pending());

        drop(queued);
        session
            .ops
            .ring
            .push_output(1, "out".into(), Value::integer(11));
        drop(first);
        assert_eq!(next.await.unwrap().seq, 1);
        session.ops.ma.quit();
    }

    #[tokio::test]
    async fn queued_edits_do_not_start_after_request_or_server_cancellation() {
        for stop_server in [false, true] {
            let context = ExecutionContext::default();
            let session = test_session();
            let lock = session.serial.lock().await;
            let mut call = session.call(
                "create_patch",
                Value::from_json(json!({"name": "Queued"})).unwrap(),
                &context,
            );
            assert!(futures_util::poll!(&mut call).is_pending());
            if stop_server {
                session.shutdown.cancel();
            } else {
                context.cancel.cancel();
            }
            drop(lock);
            assert!(matches!(call.await, Err(Error::Cancelled)));
            assert!(matches!(
                session.records.lock()[0].status,
                Status::NotStarted
            ));
            assert!(session.ops.ma.find_patch_id_by_name("Queued").is_none());
            session.ops.ma.quit();
        }
    }
}
