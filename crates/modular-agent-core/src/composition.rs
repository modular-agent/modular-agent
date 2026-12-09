//! Finite calls and result composition. Values become results only after child cleanup.
use std::{collections::HashSet, future::Future, sync::Arc, time::Duration};

use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use crate::{
    EdgePolicy, Error, ExecutionHandle, ExecutionId, ExecutionOutcome, ExecutionScope, Result,
    StreamId, StreamInput, StreamNotification, StreamOutcome, StreamReceiver, Value,
};

/// A finite operation, reusable by policy queues and composition operators.
pub type CallBody =
    Box<dyn FnOnce(ExecutionScope) -> BoxFuture<'static, Result<Vec<Value>>> + Send>;

/// Boxes an operation without requiring callers to name its future type.
pub fn call_body<F, Fut>(body: F) -> CallBody
where
    F: FnOnce(ExecutionScope) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
{
    Box::new(move |scope| Box::pin(body(scope)))
}

#[derive(Clone, Debug)]
pub struct CallResult {
    pub execution_id: ExecutionId,
    /// On failure these are partial observations, never a successful result.
    pub values: Vec<Value>,
    pub outcome: ExecutionOutcome,
}

impl CallResult {
    pub fn into_values(self) -> Result<Vec<Value>> {
        match self.outcome {
            ExecutionOutcome::Succeeded => Ok(self.values),
            ExecutionOutcome::Failed(error) => Err(error),
            ExecutionOutcome::Cancelled => Err(Error::Cancelled),
        }
    }
}

/// Owns a call. Unlike an observational ExecutionHandle, dropping this cancels
/// unfinished work. The parent still joins that work before it can complete.
pub struct CallHandle {
    execution: ExecutionHandle,
    result: watch::Receiver<Option<CallResult>>,
    started: Instant,
    parent: tokio_util::sync::CancellationToken,
}

impl CallHandle {
    pub fn id(&self) -> ExecutionId {
        self.execution.id()
    }
    pub fn cancel(&self) {
        self.execution.cancel();
    }
    pub(crate) fn execution(&self) -> ExecutionHandle {
        self.execution.clone()
    }
    pub async fn wait(&self) -> CallResult {
        let mut result = self.result.clone();
        loop {
            if let Some(value) = result.borrow_and_update().clone() {
                return value;
            }
            if result.changed().await.is_err() {
                self.cancel();
                self.execution.wait().await;
                return CallResult {
                    execution_id: self.id(),
                    values: vec![],
                    outcome: ExecutionOutcome::Failed(Error::ExecutionContract(
                        "call supervisor stopped".into(),
                    )),
                };
            }
        }
    }

    /// Deadline measured from call creation, including registered descendants.
    /// A result already ready at the deadline wins. Parent cancellation is not
    /// converted to a recoverable timeout. Cleanup is awaited after the deadline.
    pub async fn timeout(self, duration: Duration) -> CallResult {
        let deadline = self.started.checked_add(duration);
        let Some(deadline) = deadline else {
            return self.wait().await;
        };
        tokio::select! {
            biased;
            result = self.wait() => result,
            _ = tokio::time::sleep_until(deadline) => {
                self.cancel();
                let mut result = self.wait().await;
                // The call may have finished between the deadline and the cancel:
                // only a cancellation is the deadline's doing.
                if matches!(result.outcome, ExecutionOutcome::Cancelled)
                    && !self.parent.is_cancelled()
                {
                    result.outcome = ExecutionOutcome::Failed(Error::Timeout(
                        "subflow call deadline exceeded".into(),
                    ));
                }
                result
            }
        }
    }
}

impl Drop for CallHandle {
    fn drop(&mut self) {
        if self.result.borrow().is_none() {
            self.cancel();
        }
    }
}

/// Collects exactly one finite stream; an empty successful stream yields [].
/// Capacity is a count of values, not bytes. No value is silently evicted.
pub struct StreamCollector {
    stream: Option<StreamId>,
    values: Vec<Value>,
    end: Option<StreamOutcome>,
    limit: usize,
    error: Option<Error>,
}

impl StreamCollector {
    pub fn new(max_values: usize) -> Self {
        Self {
            stream: None,
            values: vec![],
            end: None,
            limit: max_values,
            error: None,
        }
    }
    pub fn push(&mut self, input: StreamInput) -> Result<()> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        let result = self.accept(input);
        if let Err(error) = &result {
            self.error = Some(error.clone());
        }
        result
    }
    fn accept(&mut self, input: StreamInput) -> Result<()> {
        if self.end.is_some() || self.stream.is_some_and(|id| id != input.stream_id) {
            return Err(Error::ExecutionContract(
                "expected exactly one finite output stream".into(),
            ));
        }
        self.stream = Some(input.stream_id);
        match input.notification {
            StreamNotification::Item(value) => {
                if self.values.len() == self.limit {
                    return Err(Error::ExecutionContract(
                        "collection capacity exceeded".into(),
                    ));
                }
                self.values.push(value);
            }
            StreamNotification::End(end) => self.end = Some(end),
        }
        Ok(())
    }
    pub fn values(&self) -> &[Value] {
        &self.values
    }
    pub fn is_finished(&self) -> bool {
        self.end.is_some()
    }
    fn validate(&self) -> Result<()> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        match &self.end {
            Some(StreamOutcome::Succeeded) => Ok(()),
            Some(StreamOutcome::Failed(error)) => Err(error.clone()),
            Some(StreamOutcome::Cancelled) => Err(Error::Cancelled),
            None => Err(Error::ExecutionContract(
                "output stream did not terminate".into(),
            )),
        }
    }
    pub fn finish(self) -> Result<Vec<Value>> {
        self.validate()?;
        Ok(self.values)
    }
}

impl StreamReceiver {
    /// Collect one stream. For whole-call success, also await its ExecutionHandle
    /// or use call_subflow, which checks both lifetimes.
    pub async fn collect(mut self, max_values: usize) -> Result<Vec<Value>> {
        let mut collector = StreamCollector::new(max_values);
        while !collector.is_finished() {
            collector.push(self.recv().await?)?;
        }
        collector.finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SubflowPort {
    pub module: String,
    pub port: String,
}
impl SubflowPort {
    pub fn new(module: impl Into<String>, port: impl Into<String>) -> Self {
        Self {
            module: module.into(),
            port: port.into(),
        }
    }
}

/// Exact runtime ports of an existing graph. Each declared output must emit
/// exactly one stream (including an end for zero values) per invocation.
#[derive(Clone, Debug)]
pub struct SubflowCall {
    pub input: SubflowPort,
    pub outputs: Vec<SubflowPort>,
    pub queue_capacity: usize,
    /// Total retained values across all outputs.
    pub max_values: usize,
}

/// A wired boundary starts at an output port, without re-entering its caller.
#[derive(Clone, Debug)]
pub struct OutputSubflowCall {
    pub source: SubflowPort,
    pub outputs: Vec<SubflowPort>,
    pub queue_capacity: usize,
    pub max_values: usize,
}

fn receive(
    index: usize,
    mut receiver: StreamReceiver,
) -> BoxFuture<'static, (usize, StreamReceiver, Result<StreamInput>)> {
    Box::pin(async move {
        let input = receiver.recv().await;
        (index, receiver, input)
    })
}

impl ExecutionScope {
    pub fn spawn_call<F, Fut>(&self, max_values: usize, body: F) -> Result<CallHandle>
    where
        F: FnOnce(ExecutionScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
    {
        let work = self.inner.work()?;
        let started = Instant::now();
        let values = Arc::new(Mutex::new(vec![]));
        let collected = values.clone();
        let execution = self.spawn_child(move |scope| async move {
            let result = body(scope).await?;
            if result.len() > max_values {
                return Err(Error::ExecutionContract(
                    "call result capacity exceeded".into(),
                ));
            }
            *collected.lock() = result;
            Ok(())
        })?;
        let handle = execution.clone();
        let (tx, result) = watch::channel(None);
        self.ma.tasks.spawn(async move {
            let _work = work;
            let outcome = handle.wait().await;
            tx.send_replace(Some(CallResult {
                execution_id: handle.id(),
                values: std::mem::take(&mut *values.lock()),
                outcome,
            }));
        });
        Ok(CallHandle {
            execution,
            result,
            started,
            parent: self.cancel_token().clone(),
        })
    }

    pub fn call_subflow(&self, graph: SubflowCall, inputs: Vec<Value>) -> Result<CallHandle> {
        self.call_subflow_from(graph, inputs, false)
    }

    pub fn call_output_subflow(
        &self,
        graph: OutputSubflowCall,
        inputs: Vec<Value>,
    ) -> Result<CallHandle> {
        self.call_subflow_from(
            SubflowCall {
                input: graph.source,
                outputs: graph.outputs,
                queue_capacity: graph.queue_capacity,
                max_values: graph.max_values,
            },
            inputs,
            true,
        )
    }

    fn call_subflow_from(
        &self,
        graph: SubflowCall,
        inputs: Vec<Value>,
        from_output: bool,
    ) -> Result<CallHandle> {
        if graph.queue_capacity == 0 || graph.outputs.is_empty() {
            return Err(Error::InvalidConfig(
                "subflow needs outputs and positive queue capacity".into(),
            ));
        }
        let mut unique = HashSet::new();
        for output in &graph.outputs {
            if !unique.insert(output.clone()) {
                return Err(Error::InvalidConfig("duplicate subflow output".into()));
            }
            self.ma
                .validate_execution_port(self, &output.module, &output.port, true)?;
        }
        self.ma.validate_execution_port(
            self,
            &graph.input.module,
            &graph.input.port,
            from_output,
        )?;
        let work = self.inner.work()?;
        let started = Instant::now();
        let max_values = graph.max_values;
        let count = graph.outputs.len();
        let (ready_tx, ready_rx) = oneshot::channel();
        let execution = self.spawn_child(move |scope| async move {
            let receivers = graph
                .outputs
                .iter()
                .map(|port| {
                    scope.subscribe_output(
                        &port.module,
                        &port.port,
                        EdgePolicy::Wait,
                        graph.queue_capacity,
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            let input = if from_output {
                scope
                    .ma
                    .open_output_stream(scope.context(), &graph.input.module, &graph.input.port)
                    .await?
            } else {
                scope.input_stream(
                    &graph.input.module,
                    &graph.input.port,
                    EdgePolicy::Wait,
                    graph.queue_capacity,
                )?
            };
            ready_tx.send(receivers).map_err(|_| Error::Cancelled)?;
            for value in inputs {
                input.send(value).await?;
            }
            input.finish(StreamOutcome::Succeeded).await
        })?;
        let handle = execution.clone();
        let (tx, result) = watch::channel(None);
        self.ma.tasks.spawn(async move {
            let _work = work;
            let mut collectors = (0..count).map(|_| StreamCollector::new(max_values)).collect::<Vec<_>>();
            let mut receiving = FuturesUnordered::new();
            if let Ok(receivers) = ready_rx.await {
                for (index, receiver) in receivers.into_iter().enumerate() {
                    receiving.push(receive(index, receiver));
                }
            }
            let mut total = 0usize;
            let outcome = loop {
                tokio::select! {
                    biased;
                    next = receiving.next(), if !receiving.is_empty() => {
                        let (index, receiver, input) = next.unwrap();
                        let accepted = input.and_then(|input| {
                            if matches!(&input.notification, StreamNotification::Item(_)) {
                                if total == max_values {
                                    return Err(Error::ExecutionContract("collection capacity exceeded".into()));
                                }
                                total += 1;
                            }
                            collectors[index].push(input)?;
                            if collectors[index].is_finished() { collectors[index].validate()?; }
                            Ok(())
                        });
                        if let Err(error) = accepted {
                            // Preserve a real execution failure rather than the receiver's
                            // secondary ExecutionClosed error after cancellation.
                            let stopped = handle.0.token.is_cancelled() || handle.0.state.lock().stopping.is_some();
                            if !stopped { handle.cancel(); }
                            drop(receiver);
                            receiving.clear();
                            let outcome = handle.wait().await;
                            break if stopped { outcome } else if matches!(error, Error::Cancelled) {
                                ExecutionOutcome::Cancelled
                            } else { ExecutionOutcome::Failed(error) };
                        }
                        receiving.push(receive(index, receiver));
                    }
                    outcome = handle.wait() => break outcome,
                }
            };
            let outcome = if matches!(outcome, ExecutionOutcome::Succeeded) {
                match collectors.iter().try_for_each(StreamCollector::validate) {
                    Ok(()) => outcome,
                    Err(Error::Cancelled) => ExecutionOutcome::Cancelled,
                    Err(error) => ExecutionOutcome::Failed(error),
                }
            } else { outcome };
            // Keep subscriptions until the execution ends, detecting extra streams.
            drop(receiving);
            let values = collectors.into_iter().flat_map(|c| c.values).collect();
            tx.send_replace(Some(CallResult { execution_id: handle.id(), values, outcome }));
        });
        Ok(CallHandle {
            execution,
            result,
            started,
            parent: self.cancel_token().clone(),
        })
    }

    /// Recover only a failed call, after its descendants and local state are gone.
    /// The fallback is a fresh child. Cancellation is never caught.
    pub async fn recover<F, Fut>(
        &self,
        call: CallHandle,
        max_values: usize,
        fallback: F,
    ) -> Result<CallResult>
    where
        F: FnOnce(ExecutionScope, CallResult) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
    {
        let result = call.wait().await;
        self.recover_result(result, max_values, fallback).await
    }

    /// Also accepts the result of CallHandle::timeout.
    pub async fn recover_result<F, Fut>(
        &self,
        result: CallResult,
        max_values: usize,
        fallback: F,
    ) -> Result<CallResult>
    where
        F: FnOnce(ExecutionScope, CallResult) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
    {
        if !matches!(result.outcome, ExecutionOutcome::Failed(_)) {
            return Ok(result);
        }
        self.check()?;
        Ok(self
            .spawn_call(max_values, move |scope| fallback(scope, result))?
            .wait()
            .await)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FailurePolicy {
    #[default]
    FailFast,
    AllSettled,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResultOrder {
    #[default]
    Input,
    Completion,
}

#[derive(Clone, Debug)]
pub struct GroupOptions {
    pub concurrency: usize,
    pub failure: FailurePolicy,
    pub order: ResultOrder,
    /// Bounds branch bookkeeping, including branches that emit no values.
    pub max_branches: usize,
    /// Bounds both each call and the total retained result / reorder buffer.
    pub max_values: usize,
}
impl Default for GroupOptions {
    fn default() -> Self {
        Self {
            concurrency: 1,
            failure: FailurePolicy::FailFast,
            order: ResultOrder::Input,
            max_branches: 1024,
            max_values: 4096,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BranchResult {
    pub index: usize,
    pub name: String,
    /// None means the branch was cancelled before admission.
    pub execution_id: Option<ExecutionId>,
    pub values: Vec<Value>,
    pub outcome: ExecutionOutcome,
}
#[derive(Clone, Debug)]
pub struct GroupResult {
    pub execution_id: ExecutionId,
    pub branches: Vec<BranchResult>,
    pub outcome: ExecutionOutcome,
}
impl GroupResult {
    /// Flatten successful branches; AllSettled callers can inspect failures in branches.
    pub fn into_values(self) -> Result<Vec<Value>> {
        match self.outcome {
            ExecutionOutcome::Succeeded => Ok(self
                .branches
                .into_iter()
                .filter(|b| matches!(b.outcome, ExecutionOutcome::Succeeded))
                .flat_map(|b| b.values)
                .collect()),
            ExecutionOutcome::Failed(error) => Err(error),
            ExecutionOutcome::Cancelled => Err(Error::Cancelled),
        }
    }
}

impl ExecutionScope {
    /// Join a declared set of named branches within a fresh composition execution.
    pub async fn join_calls(
        &self,
        branches: Vec<(String, CallBody)>,
        options: GroupOptions,
    ) -> Result<GroupResult> {
        if options.concurrency == 0 || branches.len() > options.max_branches {
            return Err(Error::InvalidConfig(
                "invalid group concurrency or branch capacity".into(),
            ));
        }
        let mut names = HashSet::new();
        if branches.iter().any(|(name, _)| !names.insert(name.clone())) {
            return Err(Error::InvalidConfig("duplicate join branch".into()));
        }
        let results = Arc::new(Mutex::new(
            branches
                .iter()
                .enumerate()
                .map(|(index, (name, _))| BranchResult {
                    index,
                    name: name.clone(),
                    execution_id: None,
                    values: vec![],
                    outcome: ExecutionOutcome::Cancelled,
                })
                .collect::<Vec<_>>(),
        ));
        let stored = results.clone();
        let completion = Arc::new(Mutex::new(vec![]));
        let completed = completion.clone();
        let order = options.order;
        let group = self.spawn_call(0, move |scope| async move {
            let mut pending = branches.into_iter().enumerate();
            let mut active = FuturesUnordered::new();
            let mut handles = std::collections::HashMap::<usize, ExecutionHandle>::new();
            let mut stopped = None;
            let mut retained = 0usize;
            loop {
                while stopped.is_none() && active.len() < options.concurrency {
                    let Some((index, (_, body))) = pending.next() else {
                        break;
                    };
                    let call = scope.spawn_call(options.max_values, body)?;
                    handles.insert(index, call.execution());
                    stored.lock()[index].execution_id = Some(call.id());
                    active.push(async move { (index, call.wait().await) });
                }
                let Some((index, result)) = active.next().await else {
                    break;
                };
                handles.remove(&index);
                let mut result = result;
                if retained.saturating_add(result.values.len()) > options.max_values {
                    result.values.clear();
                    let error = Error::ExecutionContract("group result capacity exceeded".into());
                    result.outcome = ExecutionOutcome::Failed(error.clone());
                    stopped = Some(error);
                } else {
                    retained += result.values.len();
                }
                if stopped.is_none() && options.failure == FailurePolicy::FailFast {
                    stopped = match &result.outcome {
                        ExecutionOutcome::Failed(error) => Some(error.clone()),
                        ExecutionOutcome::Cancelled => Some(Error::Cancelled),
                        _ => None,
                    };
                }
                {
                    let mut stored = stored.lock();
                    stored[index].values = result.values;
                    stored[index].outcome = result.outcome;
                }
                completed.lock().push(index);
                if stopped.is_some() {
                    for handle in handles.values() {
                        handle.cancel();
                    }
                }
            }
            if let Some(error) = stopped {
                return Err(error);
            }
            Ok(vec![])
        })?;
        let outcome = group.wait().await;
        let mut branches = std::mem::take(&mut *results.lock());
        if order == ResultOrder::Completion {
            let completion = completion.lock();
            let mut positions = vec![usize::MAX; branches.len()];
            for (position, index) in completion.iter().enumerate() {
                positions[*index] = position;
            }
            branches.sort_by_key(|b| positions[b.index]);
        }
        Ok(GroupResult {
            execution_id: outcome.execution_id,
            branches,
            outcome: outcome.outcome,
        })
    }

    /// Self-contained array processing: each item can emit zero or more values.
    /// Defaults preserve input order; no separate Collect wiring is necessary.
    pub async fn for_each<F, Fut>(
        &self,
        inputs: Vec<Value>,
        options: GroupOptions,
        body: F,
    ) -> Result<GroupResult>
    where
        F: Fn(ExecutionScope, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
    {
        if inputs.len() > options.max_branches {
            return Err(Error::InvalidConfig(
                "for-each branch capacity exceeded".into(),
            ));
        }
        let body = Arc::new(body);
        let branches = inputs
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                let body = body.clone();
                (
                    index.to_string(),
                    call_body(move |scope| body(scope, value)),
                )
            })
            .collect();
        self.join_calls(branches, options).await
    }
}
