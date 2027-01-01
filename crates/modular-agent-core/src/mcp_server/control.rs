//! One MCP invocation owns one execution, its host and its operation log.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{EventRing, Operations, OutputRecord, operations::OperationError};
use crate::{
    CancellationToken, Error, Execution, ExecutionContext, Host, InterpreterConfig,
    InterpreterPurpose, Result, Value, async_trait,
};
use parking_lot::Mutex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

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
    records: Mutex<Vec<Record>>,
    // Serialize edits in this invocation. Output waits must not block a write.
    serial: tokio::sync::Mutex<()>,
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
            records: Mutex::new(Vec::new()),
            serial: tokio::sync::Mutex::new(()),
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
        let Execution::Async(mut execution) = program.start()? else {
            return Err(Error::InvalidConfig(
                "Control requires asynchronous execution".into(),
            ));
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
            "write_channel" => ops.write_channel(input.to_deserialize()?).await?.into(),
            "get_module_errors" => {
                Value::from_serialize(&ops.get_module_errors(input.to_deserialize()?).await?)?
            }
            "get_external_outputs" => {
                Value::from_serialize(&ops.get_external_outputs(input.to_deserialize()?).await?)?
            }
            "wait_external_output" => {
                let record =
                    wait_output(&ops.ring, self.start_seq, input.to_deserialize()?).await?;
                Value::from_serialize(&record)?
            }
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
                        record.message = value.get_str("warning").map(str::to_owned);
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

#[derive(Deserialize)]
struct WaitParams {
    channel: String,
    since_seq: Option<u64>,
    timeout_ms: u64,
}

async fn wait_output(ring: &EventRing, start_seq: u64, params: WaitParams) -> Result<OutputRecord> {
    let since = params.since_seq.unwrap_or(start_seq);
    let wait = async {
        loop {
            // Register before checking history to close the check/sleep race.
            let ready = ring.output_ready.notified();
            if let Some(output) = ring
                .outputs
                .lock()
                .iter()
                .find(|r| r.seq > since && r.channel == params.channel)
                .cloned()
            {
                return output;
            }
            ready.await;
        }
    };
    tokio::time::timeout(Duration::from_millis(params.timeout_ms), wait)
        .await
        .map_err(|_| Error::Timeout(format!("waiting for output on {}", params.channel)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ModularAgent;
    use serde_json::json;

    #[tokio::test]
    async fn output_wait_observes_only_new_matching_records() {
        let ring = EventRing::new();
        let params = |since_seq| WaitParams {
            channel: "out".into(),
            since_seq,
            timeout_ms: 1000,
        };
        ring.push_output(1, "out".into(), Value::integer(1));
        ring.push_output(2, "another".into(), Value::integer(2));
        let wait = wait_output(&ring, 1, params(None));
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        ring.push_output(3, "out".into(), Value::integer(3));
        let first = wait.await.unwrap();
        assert_eq!(first.seq, 3);
        ring.push_output(4, "out".into(), Value::integer(4));
        let next = wait_output(&ring, 1, params(Some(first.seq)))
            .await
            .unwrap();
        assert_eq!(next.seq, 4);
    }

    #[tokio::test]
    async fn queued_edits_do_not_start_after_request_or_server_cancellation() {
        for stop_server in [false, true] {
            let shutdown = CancellationToken::new();
            let context = ExecutionContext::default();
            let ma = ModularAgent::init().unwrap();
            let session = Session::new(
                Arc::new(Operations {
                    ma: ma.clone(),
                    patches_dir: None,
                    ring: Arc::new(EventRing::new()),
                }),
                shutdown.clone(),
            );
            let lock = session.serial.lock().await;
            let mut call = session.call(
                "create_patch",
                Value::from_json(json!({"name": "Queued"})).unwrap(),
                &context,
            );
            assert!(futures_util::poll!(&mut call).is_pending());
            if stop_server {
                shutdown.cancel();
            } else {
                context.cancel.cancel();
            }
            drop(lock);
            assert!(matches!(call.await, Err(Error::Cancelled)));
            assert!(matches!(
                session.records.lock()[0].status,
                Status::NotStarted
            ));
            assert!(ma.find_patch_id_by_name("Queued").is_none());
            ma.quit();
        }
    }
}
