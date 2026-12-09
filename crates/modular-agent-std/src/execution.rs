use modular_agent_core::*;
use std::{collections::HashMap, sync::Arc, time::Instant};
use tokio::sync::{Semaphore, oneshot};

const CATEGORY: &str = "Std/Execution";

/// Collects a finite stream into one array when it completes successfully.
///
/// An empty stream produces an empty array. Array items remain nested arrays.
/// Plain values have no completion boundary and are rejected, including arrays.
/// Failure or cancellation produces no partial result. For old Map workflows,
/// use Legacy Collect instead.
/// # Ports
/// - Input `value`: Items of a finite stream and its completion notification.
/// - Output `array`: One collected array followed by completion.
/// # Configuration
/// - `max_values`: Maximum items per stream (default: 1024). Zero permits only
///   empty streams. Changes apply to streams that have not started yet.
#[modular_agent(
    title = "Collect", category = CATEGORY,
    inputs = ["value"], outputs = ["array"],
    integer_config(name = "max_values", default = 1024),
)]
struct CollectModule {
    data: ModuleData,
    max_values: usize,
}

impl CollectModule {
    fn limit(spec: &ModuleSpec) -> Result<usize> {
        let value = spec
            .configs
            .as_ref()
            .map(|c| c.get_integer_or("max_values", 1024))
            .unwrap_or(1024);
        usize::try_from(value)
            .map_err(|_| Error::InvalidConfig("max_values must be non-negative".into()))
    }
}

#[async_trait]
impl AsModule for CollectModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let max_values = Self::limit(&spec)?;
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            max_values,
        })
    }
    fn configs_changed(&mut self) -> Result<()> {
        self.max_values = Self::limit(&self.data.spec)?;
        Ok(())
    }
    async fn process(&mut self, _: ModuleContext, _: String, _: Value) -> Result<()> {
        Err(Error::ExecutionContract("Collect requires a finite stream with an explicit end; plain values (including arrays) are not streams".into()))
    }
    async fn process_stream(
        &mut self,
        ctx: ModuleContext,
        port: String,
        input: StreamInput,
    ) -> Result<()> {
        let scope = ctx
            .execution()
            .ok_or_else(|| Error::ExecutionContract("missing execution".into()))?;
        let key = ExecutionLocal::<StreamCollector>::new(
            self.id(),
            format!("collect:{}:{port}", input.stream_id.0),
        );
        let mut collector = key
            .take(scope)?
            .unwrap_or_else(|| StreamCollector::new(self.max_values));
        let end = matches!(input.notification, StreamNotification::End(_));
        collector.push(input)?;
        if end {
            let values = collector.finish()?;
            let output = self
                .ma()
                .open_output_stream(ctx, self.id(), "array")
                .await?;
            output
                .send(Value::array(values.into_iter().collect()))
                .await?;
            output.finish(StreamOutcome::Succeeded).await
        } else {
            key.insert(scope, collector)
        }
    }
}

#[derive(Clone)]
struct Settings {
    queue: ExecutionQueueOptions,
    group: GroupOptions,
    each: bool,
}
fn positive(config: &ModuleConfigs, key: &str, default: i64) -> Result<usize> {
    let n = config.get_integer_or(key, default);
    if !(1..=65536).contains(&n) {
        return Err(Error::InvalidConfig(format!("{key} must be 1..65536")));
    }
    Ok(n as usize)
}
impl Settings {
    fn read(config: &ModuleConfigs, each: bool) -> Result<Self> {
        let concurrency = positive(config, "concurrency", 2)?;
        let policy = if each {
            ExecutionPolicy::Sequential
        } else {
            match config.get_string_or("policy", "sequential").as_str() {
                "sequential" => ExecutionPolicy::Sequential,
                "parallel" => ExecutionPolicy::Parallel { concurrency },
                "latest" => ExecutionPolicy::Latest,
                "ignore_while_running" => ExecutionPolicy::IgnoreWhileRunning,
                _ => {
                    return Err(Error::InvalidConfig(
                        "policy must be sequential, parallel, latest or ignore_while_running"
                            .into(),
                    ));
                }
            }
        };
        let admission = match config.get_string_or("admission", "wait").as_str() {
            "wait" => AdmissionPolicy::Wait,
            "reject" => AdmissionPolicy::Reject,
            "drop_oldest" => AdmissionPolicy::DropOldest,
            _ => {
                return Err(Error::InvalidConfig(
                    "admission must be wait, reject or drop_oldest".into(),
                ));
            }
        };
        let order = match config.get_string_or("order", "input").as_str() {
            "input" => ResultOrder::Input,
            "completion" => ResultOrder::Completion,
            _ => {
                return Err(Error::InvalidConfig(
                    "order must be input or completion".into(),
                ));
            }
        };
        let max_values = positive(config, "max_values", 1024)?;
        Ok(Self {
            queue: ExecutionQueueOptions {
                policy,
                admission,
                capacity: positive(config, "capacity", 32)?,
                max_values_per_call: 0,
            },
            group: GroupOptions {
                concurrency,
                order,
                failure: FailurePolicy::FailFast,
                max_branches: positive(config, "max_items", 1024)?,
                max_values,
            },
            each,
        })
    }
}

struct Controller {
    root: ExecutionHandle,
    scope: ExecutionScope,
    queue: Arc<ExecutionQueue>,
    slots: Arc<Semaphore>,
    publication: Option<CancellationToken>,
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.root.cancel();
    }
}

#[derive(Default)]
struct ExecutionNode {
    settings: Option<Settings>,
    controllers: HashMap<Option<(String, String, InstanceId)>, Controller>,
    sequence: u64,
}

#[derive(Clone)]
struct Reporter {
    ma: ModularAgent,
    module: String,
    ctx: ModuleContext,
    request: u64,
    started: Instant,
}
impl Reporter {
    fn emit(&self, state: &str, detail: Value) {
        let event = Value::object(im::hashmap! {
            "request".into() => Value::integer(self.request as i64),
            "state".into() => Value::string(state),
            "elapsed_ms".into() => Value::integer(self.started.elapsed().as_millis().min(i64::MAX as u128) as i64),
            "detail".into() => detail,
        });
        // Status is diagnostic: never hold up work behind a slow status viewer.
        // The log always observes it, even if a status wire is full.
        self.ma.emit_module_log(
            self.module.clone(),
            ModuleLogLevel::Info,
            event.to_json().to_string(),
        );
        let _ = self.ma.try_send_module_out(
            self.module.clone(),
            self.ctx.clone(),
            "status".into(),
            event,
        );
    }
}
struct Publication {
    token: CancellationToken,
    committed: bool,
}
impl Drop for Publication {
    fn drop(&mut self) {
        if !self.committed {
            self.token.cancel();
        }
    }
}

impl ExecutionNode {
    fn start(
        &mut self,
        ma: &ModularAgent,
        id: &str,
        config: &ModuleConfigs,
        each: bool,
    ) -> Result<()> {
        let settings = Settings::read(config, each)?;
        ma.resolve_output_subflow(
            id,
            "body",
            SubflowReturnModule::DEF_NAME,
            1,
            settings.group.max_values,
        )?;
        self.settings = Some(settings);
        Ok(())
    }
    async fn stop(&mut self) {
        for controller in self.controllers.values() {
            controller.root.cancel();
        }
        for (_, controller) in self.controllers.drain() {
            controller.root.wait().await;
        }
        self.settings = None;
    }
    async fn process(
        &mut self,
        ma: ModularAgent,
        id: String,
        patch: String,
        ctx: ModuleContext,
        value: Value,
    ) -> Result<()> {
        let settings = self.settings.clone().ok_or_else(|| {
            Error::ExecutionContract("restart the patch after fixing the execution boundary".into())
        })?;
        if settings.each {
            let array = value
                .as_array()
                .ok_or_else(|| Error::InvalidValue("For Each requires an array".into()))?;
            if array.len() > settings.group.max_branches {
                return Err(Error::InvalidValue("array exceeds max_items".into()));
            }
        }
        let graph = ma.resolve_output_subflow(
            &id,
            "body",
            SubflowReturnModule::DEF_NAME,
            1,
            settings.group.max_values,
        )?;
        self.controllers
            .retain(|_, c| !c.scope.cancel_token().is_cancelled());
        let key = ctx.key().map(|k| {
            (
                k.patch_id().to_owned(),
                k.frame_id().to_owned(),
                k.id().clone(),
            )
        });
        if !self.controllers.contains_key(&key) {
            if self.controllers.len() >= 1024 {
                return Err(Error::ExecutionContract(
                    "too many active instance controllers".into(),
                ));
            }
            let (tx, rx) = oneshot::channel();
            let options = settings.queue.clone();
            let root = ma
                .start_execution(&patch, ctx.clone(), move |scope| async move {
                    let queue = Arc::new(scope.execution_queue(options)?);
                    tx.send((scope.clone(), queue))
                        .map_err(|_| Error::Cancelled)?;
                    scope.cancel_token().cancelled().await;
                    Err(Error::Cancelled)
                })
                .await?;
            // Cancellation while waiting for initialization must cancel the root too.
            struct CancelOnDrop(Option<ExecutionHandle>);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    if let Some(handle) = &self.0 {
                        handle.cancel();
                    }
                }
            }
            let mut guard = CancelOnDrop(Some(root.clone()));
            let (scope, queue) = rx.await.map_err(|_| Error::ExecutionClosed)?;
            let active = match settings.queue.policy {
                ExecutionPolicy::Parallel { concurrency } => concurrency,
                _ => 1,
            };
            self.controllers.insert(
                key.clone(),
                Controller {
                    root,
                    scope,
                    queue,
                    slots: Arc::new(Semaphore::new(settings.queue.capacity + active)),
                    publication: None,
                },
            );
            // The controller now owns cancellation. Do not leak the handle guard.
            guard.0.take();
        }
        let controller = self.controllers.get_mut(&key).unwrap();
        let publication = controller.scope.cancel_token().child_token();
        if settings.queue.policy == ExecutionPolicy::Latest
            && let Some(previous) = controller.publication.replace(publication.clone())
        {
            previous.cancel();
        }
        self.sequence += 1;
        let reporter = Reporter {
            ma: ma.clone(),
            module: id.clone(),
            ctx: controller.scope.with_context(ctx.clone())?.output_context(),
            request: self.sequence,
            started: Instant::now(),
        };
        reporter.emit("queued", value.clone());
        let progress = reporter.clone();
        let input = value.clone();
        let result_token = publication.clone();
        let receipt = controller.queue.submit_with_context(ctx, move |child| async move {
            let mut publication = Publication { token: publication, committed: false };
            progress.emit("started", input.clone());
            let values = if settings.each {
                // For Each refused anything but an array before queueing the request.
                let items = input.as_array().unwrap().iter().cloned().collect();
                let reporter = progress.clone();
                child.for_each(items, settings.group, move |item_scope, item| {
                    let graph = graph.clone(); let reporter = reporter.clone();
                    async move {
                        let values = item_scope.call_output_subflow(graph, vec![item.clone()])?.wait().await.into_values()?;
                        reporter.emit("item_completed", item);
                        Ok(values)
                    }
                }).await?.into_values()?
            } else {
                child.call_output_subflow(graph, vec![input])?.wait().await.into_values()?
            };
            let ctx = child.output_context().with_cancel_token(publication.token.clone());
            tokio::select! {
                biased;
                _ = publication.token.cancelled() => return Err(Error::Cancelled),
                _ = child.cancel_token().cancelled() => return Err(Error::Cancelled),
                result = ma.send_module_out(id, ctx, "result".into(), Value::array(values.into_iter().collect())) => result?,
            }
            publication.committed = true;
            Ok(vec![])
        }).await?;
        // Submit first so reject/drop-oldest/latest semantics are not turned into
        // waiting by the diagnostic observer limit. Callbacks are serialized, so
        // at most one extra receipt waits here while an old observer retires.
        let mut outcome = Box::pin(receipt.wait());
        let report = move |result| {
            if !matches!(
                &result,
                RequestResult::Completed(CallResult {
                    outcome: ExecutionOutcome::Succeeded,
                    ..
                })
            ) {
                result_token.cancel();
            }
            let (state, detail) = match result {
                RequestResult::Completed(result) => match result.outcome {
                    ExecutionOutcome::Succeeded => ("completed", Value::unit()),
                    ExecutionOutcome::Failed(error) => ("failed", Value::string(error.to_string())),
                    ExecutionOutcome::Cancelled => ("cancelled", Value::unit()),
                },
                RequestResult::Rejected => ("rejected", value),
                RequestResult::Ignored => ("ignored", value),
                RequestResult::Superseded => ("superseded", value),
                RequestResult::Cancelled => ("cancelled", value),
            };
            reporter.emit(state, detail);
        };
        let permit = tokio::select! {
            biased;
            result = &mut outcome => { report(result); return Ok(()); },
            _ = controller.scope.cancel_token().cancelled() => return Err(Error::Cancelled),
            permit = controller.slots.clone().acquire_owned() => permit.map_err(|_| Error::Cancelled)?,
        };
        controller.scope.spawn_task(async move {
            let _permit = permit;
            report(outcome.await);
            Ok(())
        })?;
        Ok(())
    }
}

/// Runs a finite wired subflow for each input.
/// # Ports
/// - Input `value`: One request.
/// - Output `body`: Stream input to a single path ending in Subflow Return.
/// - Output `result`: Successful output values as an array.
/// - Output `status`: Request state and elapsed time; also recorded in the log.
/// # Configuration
/// - `policy`: sequential, parallel, latest, or ignore_while_running.
/// - `concurrency`: Active requests in parallel mode.
/// - `capacity`: Waiting requests; `admission`: wait, reject, or drop_oldest.
/// - `max_values`: Maximum collected values. Restart to apply configuration edits.
#[modular_agent(title = "Run", category = CATEGORY, inputs = ["value"], outputs = ["body", "result", "status"],
    string_config(name = "policy", default = "sequential"),
    integer_config(name = "concurrency", default = 2), integer_config(name = "capacity", default = 32),
    string_config(name = "admission", default = "wait"), integer_config(name = "max_values", default = 1024, detail),
    hint(color = 3))]
struct RunModule {
    data: ModuleData,
    execution: ExecutionNode,
}
#[async_trait]
impl AsModule for RunModule {
    // This operator has a separate lifetime/buffering contract. Reject before
    // changing state until its managed-stream semantics are implemented.
    async fn process_stream(
        &mut self,
        _: ModuleContext,
        _: String,
        _: modular_agent_core::StreamInput,
    ) -> Result<()> {
        Err(Error::ExecutionContract(
            "RunModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            execution: ExecutionNode::default(),
        })
    }
    async fn start(&mut self) -> Result<()> {
        let config = self.configs()?.clone();
        self.execution
            .start(&self.data.ma, &self.data.spec.id, &config, false)
    }
    async fn stop(&mut self) -> Result<()> {
        self.execution.stop().await;
        Ok(())
    }
    async fn process(&mut self, ctx: ModuleContext, _: String, value: Value) -> Result<()> {
        self.execution
            .process(
                self.ma().clone(),
                self.id().into(),
                self.data.patch_id.clone(),
                ctx,
                value,
            )
            .await
    }
}

/// Runs the wired subflow for each array item and returns one result array.
/// # Ports
/// - Input `array`: Array to process; empty arrays succeed immediately.
/// - Output `body`: Item stream to a single path ending in Subflow Return.
/// - Output `result`: Collected values; filtered items contribute no values.
/// - Output `status`: Request and item completion events, also written to the log.
/// # Configuration
/// - `concurrency`: Simultaneous items; `order`: input or completion.
/// - `capacity` and `admission`: Waiting arrays (wait, reject, drop_oldest).
/// - `max_items` and `max_values`: Explicit limits. Failures cancel remaining items.
/// Restart the patch to apply configuration edits.
#[modular_agent(title = "For Each", category = CATEGORY, inputs = ["array"], outputs = ["body", "result", "status"],
    integer_config(name = "concurrency", default = 2), string_config(name = "order", default = "input"),
    integer_config(name = "capacity", default = 32), string_config(name = "admission", default = "wait"),
    integer_config(name = "max_items", default = 1024, detail), integer_config(name = "max_values", default = 1024, detail), hint(color = 3))]
struct ForEachModule {
    data: ModuleData,
    execution: ExecutionNode,
}
#[async_trait]
impl AsModule for ForEachModule {
    // This operator has a separate lifetime/buffering contract. Reject before
    // changing state until its managed-stream semantics are implemented.
    async fn process_stream(
        &mut self,
        _: ModuleContext,
        _: String,
        _: modular_agent_core::StreamInput,
    ) -> Result<()> {
        Err(Error::ExecutionContract(
            "ForEachModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            execution: ExecutionNode::default(),
        })
    }
    async fn start(&mut self) -> Result<()> {
        let config = self.configs()?.clone();
        self.execution
            .start(&self.data.ma, &self.data.spec.id, &config, true)
    }
    async fn stop(&mut self) -> Result<()> {
        self.execution.stop().await;
        Ok(())
    }
    async fn process(&mut self, ctx: ModuleContext, _: String, value: Value) -> Result<()> {
        self.execution
            .process(
                self.ma().clone(),
                self.id().into(),
                self.data.patch_id.clone(),
                ctx,
                value,
            )
            .await
    }
}

/// Returns finite subflow output to its Run or For Each caller.
/// # Ports
/// - Input `value`: Values and the stream's terminal notification.
/// - Output `result`: Reserved for the caller; leave it unconnected.
#[modular_agent(title = "Subflow Return", category = CATEGORY, inputs = ["value"], outputs = ["result"],
    hint(color = 3))]
struct SubflowReturnModule {
    data: ModuleData,
}
#[async_trait]
impl AsModule for SubflowReturnModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }
    async fn process(&mut self, _: ModuleContext, _: String, _: Value) -> Result<()> {
        Err(Error::ExecutionContract(
            "Subflow Return requires a managed stream".into(),
        ))
    }
    async fn process_stream(
        &mut self,
        ctx: ModuleContext,
        _: String,
        input: StreamInput,
    ) -> Result<()> {
        let item = match &input.notification {
            StreamNotification::Item(v) => Some(v.clone()),
            _ => None,
        };
        crate::streams::forward(self.ma(), self.id(), ctx, input, vec![("result", item)]).await
    }
}
