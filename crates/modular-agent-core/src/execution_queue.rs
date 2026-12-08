//! Bounded admission and scheduling of finite child calls.
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    sync::Arc,
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use crate::{
    CallBody, CallResult, Error, ExecutionHandle, ExecutionOutcome, ExecutionScope, Result, Value,
    call_body,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExecutionPolicy {
    #[default]
    Sequential,
    Parallel {
        concurrency: usize,
    },
    Latest,
    IgnoreWhileRunning,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AdmissionPolicy {
    #[default]
    Wait,
    Reject,
    DropOldest,
}

#[derive(Clone, Debug)]
pub struct ExecutionQueueOptions {
    pub policy: ExecutionPolicy,
    /// Waiting requests only; active requests have separate concurrency slots.
    pub capacity: usize,
    pub admission: AdmissionPolicy,
    pub max_values_per_call: usize,
}
impl Default for ExecutionQueueOptions {
    fn default() -> Self {
        Self {
            policy: ExecutionPolicy::Sequential,
            capacity: 256,
            admission: AdmissionPolicy::Wait,
            max_values_per_call: 4096,
        }
    }
}

#[derive(Clone, Debug)]
pub enum RequestResult {
    Completed(CallResult),
    Rejected,
    Ignored,
    Superseded,
    Cancelled,
}

/// Dropping a receipt does not cancel an accepted request. Queue ownership does.
pub struct RequestHandle {
    result: oneshot::Receiver<RequestResult>,
}
impl RequestHandle {
    pub async fn wait(self) -> RequestResult {
        self.result.await.unwrap_or(RequestResult::Cancelled)
    }
}

struct Request {
    generation: u64,
    body: CallBody,
    result: oneshot::Sender<RequestResult>,
}
#[derive(Default)]
struct QueueState {
    pending: VecDeque<Request>,
    running: HashMap<u64, ExecutionHandle>,
    generation: u64,
    closed: bool,
}
#[derive(Default)]
struct QueueShared {
    state: Mutex<QueueState>,
    changed: Notify,
}

// Constructed before the body is polled: even immediate cancellation releases
// pending receipts. Active call futures cancel their owned children on drop.
struct Drain(Arc<QueueShared>);
impl Drop for Drain {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.closed = true;
        for request in state.pending.drain(..) {
            let _ = request.result.send(RequestResult::Cancelled);
        }
        for (_, handle) in state.running.drain() {
            handle.cancel();
        }
        self.0.changed.notify_waiters();
    }
}

/// An owned scheduling boundary. Call close() after the last input, then wait()
/// for all accepted calls. Dropping the queue cancels it, without affecting siblings.
pub struct ExecutionQueue {
    shared: Arc<QueueShared>,
    execution: ExecutionHandle,
    options: ExecutionQueueOptions,
}
impl ExecutionQueue {
    /// Admit a request with its own variables/frames but this queue's ownership.
    pub async fn submit_with_context<F, Fut>(
        &self,
        context: crate::ModuleContext,
        body: F,
    ) -> Result<RequestHandle>
    where
        F: FnOnce(ExecutionScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
    {
        self.submit(move |scope| async move {
            let cancel = context.cancel_token().cloned().unwrap_or_default();
            let scope = scope.with_context(context)?;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(Error::Cancelled),
                result = body(scope) => result,
            }
        })
        .await
    }
    pub fn id(&self) -> crate::ExecutionId {
        self.execution.id()
    }
    pub fn close(&self) {
        self.shared.state.lock().closed = true;
        self.shared.changed.notify_waiters();
    }
    pub fn cancel(&self) {
        self.execution.cancel();
    }
    /// Close admission and drain accepted requests. Individual failures are
    /// returned by their receipts, not implicitly raised in the queue's parent.
    pub async fn wait(&self) -> ExecutionOutcome {
        self.close();
        self.execution.wait().await
    }
    pub async fn submit<F, Fut>(&self, body: F) -> Result<RequestHandle>
    where
        F: FnOnce(ExecutionScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
    {
        self.submit_boxed(call_body(body)).await
    }
    pub async fn submit_boxed(&self, body: CallBody) -> Result<RequestHandle> {
        let mut body = Some(body);
        loop {
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.shared.state.lock();
                if state.closed || self.execution.0.token.is_cancelled() {
                    return Err(Error::ExecutionClosed);
                }
                let (tx, rx) = oneshot::channel();
                if self.options.policy == ExecutionPolicy::IgnoreWhileRunning
                    && (!state.running.is_empty() || !state.pending.is_empty())
                {
                    let _ = tx.send(RequestResult::Ignored);
                    return Ok(RequestHandle { result: rx });
                }
                if self.options.policy == ExecutionPolicy::Latest {
                    for request in state.pending.drain(..) {
                        let _ = request.result.send(RequestResult::Superseded);
                    }
                    for handle in state.running.values() {
                        handle.cancel();
                    }
                } else if state.pending.len() >= self.options.capacity {
                    match self.options.admission {
                        AdmissionPolicy::Wait => { /* wait outside the lock */ }
                        AdmissionPolicy::Reject => {
                            let _ = tx.send(RequestResult::Rejected);
                            return Ok(RequestHandle { result: rx });
                        }
                        AdmissionPolicy::DropOldest => {
                            let old = state.pending.pop_front().unwrap();
                            let _ = old.result.send(RequestResult::Superseded);
                        }
                    }
                }
                if state.pending.len() < self.options.capacity {
                    state.generation = state.generation.checked_add(1).ok_or_else(|| {
                        Error::ExecutionContract("request generation exhausted".into())
                    })?;
                    let generation = state.generation;
                    state.pending.push_back(Request {
                        generation,
                        body: body.take().unwrap(),
                        result: tx,
                    });
                    self.shared.changed.notify_waiters();
                    return Ok(RequestHandle { result: rx });
                }
            }
            tokio::select! {
                biased;
                _ = self.execution.0.token.cancelled() => return Err(Error::ExecutionClosed),
                _ = &mut changed => {}
            }
        }
    }
}
impl Drop for ExecutionQueue {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl ExecutionScope {
    pub fn execution_queue(&self, options: ExecutionQueueOptions) -> Result<ExecutionQueue> {
        let concurrency = match options.policy {
            ExecutionPolicy::Parallel { concurrency } => concurrency,
            _ => 1,
        };
        if options.capacity == 0 || concurrency == 0 {
            return Err(Error::InvalidConfig(
                "queue capacity and concurrency must be positive".into(),
            ));
        }
        let shared = Arc::new(QueueShared::default());
        let drain = Drain(shared.clone());
        let worker = shared.clone();
        let settings = options.clone();
        let execution = self.spawn_child(move |scope| async move {
            let _drain = drain;
            let mut active = FuturesUnordered::new();
            loop {
                let changed = worker.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                {
                    let mut state = worker.state.lock();
                    while active.len() < concurrency {
                        let Some(request) = state.pending.pop_front() else { break };
                        let call = scope.spawn_call(settings.max_values_per_call, request.body)?;
                        state.running.insert(request.generation, call.execution());
                        active.push(async move { (request.generation, request.result, call.wait().await) });
                        worker.changed.notify_waiters();
                    }
                    if state.closed && active.is_empty() && state.pending.is_empty() { return Ok(()); }
                }
                tokio::select! {
                    biased;
                    _ = scope.cancel_token().cancelled() => return Err(Error::Cancelled),
                    next = active.next(), if !active.is_empty() => {
                        let (generation, tx, result) = next.unwrap();
                        let mut state = worker.state.lock();
                        state.running.remove(&generation);
                        // Linearize publication with Latest admission: cancellation may
                        // race completion, but an older generation cannot publish later.
                        let result = if settings.policy == ExecutionPolicy::Latest && generation != state.generation {
                            RequestResult::Superseded
                        } else if scope.cancel_token().is_cancelled() {
                            RequestResult::Cancelled
                        } else { RequestResult::Completed(result) };
                        let _ = tx.send(result);
                        worker.changed.notify_waiters();
                    }
                    _ = &mut changed => {}
                }
            }
        })?;
        Ok(ExecutionQueue {
            shared,
            execution,
            options,
        })
    }
}
