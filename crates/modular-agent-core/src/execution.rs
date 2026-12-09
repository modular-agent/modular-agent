//! Explicit, structured execution lifetimes. Context identity is not execution identity.

use std::{
    any::Any,
    collections::HashMap,
    fmt,
    future::Future,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::managed_stream::ManagedStream;
use crate::{Error, InstanceId, ModularAgent, ModuleContext, Result};

static NEXT_EXECUTION: AtomicU64 = AtomicU64::new(1);

/// Unique within this process; never reconstructed from a context or map frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExecutionId(pub u64);

/// Published only after registered work and execution-local state are released.
#[derive(Clone, Debug)]
pub enum ExecutionOutcome {
    Succeeded,
    Failed(Error),
    Cancelled,
}

#[derive(Default)]
pub(crate) struct Executions(pub Mutex<HashMap<ExecutionId, Weak<ExecutionInner>>>);

pub(crate) struct ExecutionInner {
    pub id: ExecutionId,
    pub parent: Option<ExecutionId>,
    pub patch: String,
    pub instance: Option<InstanceId>,
    pub frame: Option<String>,
    pub token: CancellationToken,
    pub state: Mutex<ExecutionState>,
    changed: Notify,
}

#[derive(Default)]
pub(crate) struct ExecutionState {
    pub outcome: Option<ExecutionOutcome>,
    pub(crate) stopping: Option<ExecutionOutcome>,
    work: usize,
    admission: u64,
    pub streams: Vec<Weak<ManagedStream>>,
    pub locals: HashMap<(String, String), Box<dyn Any + Send>>,
}

impl fmt::Debug for ExecutionInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Execution")
            .field("id", &self.id)
            .field("parent", &self.parent)
            .finish()
    }
}

/// Observation and cancellation do not confer ownership of the execution's lifetime.
/// Dropping a handle does not cancel it; its parent or patch still owns it.
#[derive(Clone, Debug)]
pub struct ExecutionHandle(pub(crate) Arc<ExecutionInner>);

impl ExecutionHandle {
    pub fn id(&self) -> ExecutionId {
        self.0.id
    }
    pub fn parent_id(&self) -> Option<ExecutionId> {
        self.0.parent
    }
    pub fn cancel(&self) {
        self.0.stop(ExecutionOutcome::Cancelled);
    }
    pub async fn wait(&self) -> ExecutionOutcome {
        loop {
            let notified = self.0.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(outcome) = self.0.state.lock().outcome.clone() {
                return outcome;
            }
            notified.await;
        }
    }
}

/// The capability used to register work before starting it. Detached `tokio::spawn`
/// tasks and blocking code that never yields are outside this contract.
#[derive(Clone)]
pub struct ExecutionScope {
    pub(crate) inner: Arc<ExecutionInner>,
    pub(crate) ma: ModularAgent,
    // Always stripped of its execution reference, avoiding a recursive context.
    context: ModuleContext,
    pub(crate) in_delivery: bool,
}

impl fmt::Debug for ExecutionScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl ExecutionScope {
    /// Keep this execution's lifetime and instance, replacing only request data.
    pub fn with_context(&self, mut context: ModuleContext) -> Result<Self> {
        self.check()?;
        if context.key() != self.context.key() {
            return Err(Error::ExecutionContract(
                "request cannot change the execution instance".into(),
            ));
        }
        context.clear_execution();
        Ok(Self {
            context,
            ..self.clone()
        })
    }
    pub(crate) fn for_delivery(&self, mut context: ModuleContext) -> Self {
        context.clear_execution();
        Self {
            context,
            in_delivery: true,
            ..self.clone()
        }
    }
    pub fn handle(&self) -> ExecutionHandle {
        ExecutionHandle(self.inner.clone())
    }
    pub fn id(&self) -> ExecutionId {
        self.inner.id
    }
    pub fn context(&self) -> ModuleContext {
        self.context.with_execution(self.clone())
    }
    /// Explicit Value boundary: preserve request data and cancellation, without
    /// allowing ordinary module output to masquerade as a managed stream.
    pub fn output_context(&self) -> ModuleContext {
        self.context.with_cancel_token(self.inner.token.clone())
    }
    pub fn cancel_token(&self) -> &CancellationToken {
        &self.inner.token
    }

    pub fn spawn_child<F, Fut>(&self, body: F) -> Result<ExecutionHandle>
    where
        F: FnOnce(ExecutionScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let guard = self.inner.work()?;
        Ok(start(
            self.ma.clone(),
            self.inner.patch.clone(),
            self.context.clone(),
            ExecutionStart {
                parent: Some(self.id()),
                token: self.inner.token.child_token(),
                owner: None,
                parent_guard: Some(guard),
            },
            body,
        ))
    }

    /// Registers a helper (including a timer). Failure fails this execution.
    /// Registration completes before the helper starts. Cancellation drops the
    /// helper future; use RAII for cleanup rather than an untracked cleanup task.
    pub fn spawn_task<Fut>(&self, task: Fut) -> Result<()>
    where
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let guard = self.inner.work()?;
        let inner = self.inner.clone();
        self.ma.tasks.spawn(async move {
            let _guard = guard;
            let task_inner = inner.clone();
            let mut task = tokio::spawn(async move {
                task_inner.check()?;
                task.await
            });
            let result = tokio::select! {
                biased;
                _ = inner.token.cancelled() => {
                    task.abort();
                    let _ = task.await;
                    return;
                }
                result = &mut task => result,
            };
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => inner.fail(error),
                Err(error) => inner.stop(ExecutionOutcome::Failed(Error::ExecutionContract(
                    error.to_string(),
                ))),
            }
        });
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.inner.check()
    }
    pub(crate) fn fail(&self, error: Error) {
        self.inner.fail(error);
    }

    /// Number of registered tasks, children and deliveries still in flight.
    pub fn pending_work(&self) -> usize {
        self.inner.state.lock().work
    }
}

impl ExecutionInner {
    fn fail(&self, error: Error) {
        self.stop(
            if matches!(error, Error::Cancelled) || self.token.is_cancelled() {
                ExecutionOutcome::Cancelled
            } else {
                ExecutionOutcome::Failed(error)
            },
        );
    }

    fn has_open_streams(&self, body_only: bool) -> bool {
        let streams = self
            .state
            .lock()
            .streams
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        streams
            .iter()
            .any(|s| s.is_open() && (!body_only || s.body_owned))
    }
    pub(crate) fn check(&self) -> Result<()> {
        let state = self.state.lock();
        if state.outcome.is_some() || state.stopping.is_some() || self.token.is_cancelled() {
            Err(Error::ExecutionClosed)
        } else {
            Ok(())
        }
    }

    pub(crate) fn work(self: &Arc<Self>) -> Result<WorkGuard> {
        let mut state = self.state.lock();
        if state.outcome.is_some() || state.stopping.is_some() || self.token.is_cancelled() {
            return Err(Error::ExecutionClosed);
        }
        state.work += 1;
        state.admission = state.admission.wrapping_add(1);
        Ok(WorkGuard(self.clone()))
    }

    pub(crate) fn stop(&self, outcome: ExecutionOutcome) {
        let streams = {
            let mut state = self.state.lock();
            if state.outcome.is_some() || state.stopping.is_some() {
                return;
            }
            state.stopping = Some(outcome.clone());
            state
                .streams
                .iter()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>()
        };
        self.token.cancel();
        for stream in streams {
            stream.abort(&outcome);
        }
        self.changed.notify_waiters();
    }
}

pub(crate) struct WorkGuard(Arc<ExecutionInner>);
impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.0.state.lock().work -= 1;
        self.0.changed.notify_waiters();
    }
}

struct ExecutionStart {
    parent: Option<ExecutionId>,
    token: CancellationToken,
    owner: Option<CancellationToken>,
    parent_guard: Option<WorkGuard>,
}

fn start<F, Fut>(
    ma: ModularAgent,
    patch: String,
    mut context: ModuleContext,
    options: ExecutionStart,
    body: F,
) -> ExecutionHandle
where
    F: FnOnce(ExecutionScope) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let ExecutionStart {
        parent,
        token,
        owner,
        parent_guard,
    } = options;
    context.clear_execution();
    let inner = Arc::new(ExecutionInner {
        id: ExecutionId(NEXT_EXECUTION.fetch_add(1, Ordering::Relaxed)),
        parent,
        patch,
        instance: context.key().map(|k| k.id().clone()),
        frame: context.key().map(|k| k.frame_id().to_owned()),
        token,
        state: Mutex::new(ExecutionState::default()),
        changed: Notify::new(),
    });
    ma.executions
        .0
        .lock()
        .insert(inner.id, Arc::downgrade(&inner));
    let scope = ExecutionScope {
        inner: inner.clone(),
        ma: ma.base(),
        context,
        in_delivery: false,
    };
    let handle = scope.handle();
    let tracker = ma.tasks.clone();
    tracker.spawn(async move {
        let _parent_guard = parent_guard;
        tracing::info!(target: crate::trace::TARGET, execution = inner.id.0,
            parent = ?inner.parent, patch = inner.patch, instance = ?inner.instance, "execution started");
        let owner = owner.unwrap_or_default();
        if owner.is_cancelled() || ma.shutdown_token.is_cancelled() {
            inner.stop(ExecutionOutcome::Cancelled);
        }
        let mut task = tokio::spawn(async move {
            scope.check()?;
            body(scope).await
        });
        let result = tokio::select! {
            biased;
            _ = inner.token.cancelled() => None,
            _ = owner.cancelled() => None,
            _ = ma.shutdown_token.cancelled() => None,
            result = &mut task => Some(result),
        };
        match result {
            None => {
                inner.stop(ExecutionOutcome::Cancelled);
                task.abort();
                let _ = task.await;
            }
            Some(Ok(Ok(()))) => {}
            Some(Ok(Err(error))) => inner.fail(error),
            Some(Err(error)) => inner.stop(ExecutionOutcome::Failed(Error::ExecutionContract(error.to_string()))),
        }
        // A source must close what it opens before returning. Downstream callbacks
        // may still be processing; their work guards prevent premature success.
        if inner.has_open_streams(true) {
            inner.stop(ExecutionOutcome::Failed(Error::ExecutionContract("execution body left a stream open".into())));
        }
        loop {
            let notified = inner.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if inner.token.is_cancelled() || owner.is_cancelled() || ma.shutdown_token.is_cancelled() {
                inner.stop(ExecutionOutcome::Cancelled);
            }
            let (ready, admission) = {
                let state = inner.state.lock();
                (state.work == 0, state.admission)
            };
            if ready {
                let open = inner.has_open_streams(false);
                if open { inner.stop(ExecutionOutcome::Failed(Error::ExecutionContract("unfinished stream".into()))); }
                let (outcome, locals, streams) = {
                    let mut state = inner.state.lock();
                    // Serializes admission against finalization.
                    if state.work != 0 || state.admission != admission { continue; }
                    let outcome = state.stopping.clone().unwrap_or_else(|| {
                        if inner.token.is_cancelled() || owner.is_cancelled() || ma.shutdown_token.is_cancelled() {
                            ExecutionOutcome::Cancelled
                        } else { ExecutionOutcome::Succeeded }
                    });
                    state.stopping = Some(outcome.clone());
                    let streams = state.streams.iter().filter_map(Weak::upgrade).collect::<Vec<_>>();
                    state.streams.clear();
                    (outcome, std::mem::take(&mut state.locals), streams)
                };
                drop(locals);
                for stream in &streams { stream.release(); }
                drop(streams);
                ma.stream_outputs.0.lock().retain(|(execution, _, _), _| *execution != inner.id);
                inner.state.lock().outcome = Some(outcome.clone());
                ma.executions.0.lock().remove(&inner.id);
                tracing::info!(target: crate::trace::TARGET, execution = inner.id.0, outcome = ?outcome, "execution ended");
                inner.changed.notify_waiters();
                break;
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = inner.token.cancelled(), if !inner.token.is_cancelled() => {}
                _ = owner.cancelled(), if !owner.is_cancelled() => {}
                _ = ma.shutdown_token.cancelled(), if !ma.shutdown_token.is_cancelled() => {}
            }
        }
    });
    handle
}

impl ModularAgent {
    /// Starts an explicit execution in a running patch. A context may name an
    /// existing instance of that patch; this does not create an instance.
    ///
    /// A successful body return requests completion; registered children,
    /// helpers and deliveries are joined before publishing the outcome. Close
    /// streams opened by the body before returning. Module callbacks own their
    /// downstream streams and may continue draining after the body returns.
    /// A child failure is observed through its handle, not automatically raised
    /// in its parent. Helper failures fail their owning execution.
    ///
    /// ```no_run
    /// # #![recursion_limit = "256"]
    /// # use modular_agent_core::*;
    /// # async fn example() -> Result<()> {
    /// let ma = ModularAgent::init()?;
    /// let patch = ma.new_patch()?;
    /// ma.start_patch(&patch).await?;
    /// let execution = ma.start_execution(&patch, ModuleContext::new(), |scope| async move {
    ///     let child = scope.spawn_child(|child| async move {
    ///         ExecutionLocal::new("worker", "count").insert(&child, 1u64)?;
    ///         Ok(())
    ///     })?;
    ///     match child.wait().await {
    ///         ExecutionOutcome::Succeeded => Ok(()),
    ///         ExecutionOutcome::Failed(error) => Err(error),
    ///         ExecutionOutcome::Cancelled => Err(Error::Cancelled),
    ///     }
    /// }).await?;
    /// let outcome = execution.wait().await;
    /// ma.shutdown(std::time::Duration::from_secs(5)).await?;
    /// # Ok(()) }
    /// ```
    pub async fn start_execution<F, Fut>(
        &self,
        patch_id: &str,
        context: ModuleContext,
        body: F,
    ) -> Result<ExecutionHandle>
    where
        F: FnOnce(ExecutionScope) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.into()))?;
        let patch = patch.lock().await;
        if !patch.running() || self.shutdown_token.is_cancelled() {
            return Err(Error::PatchNotRunning(patch_id.into()));
        }
        let tokens = self.patch_tokens.lock();
        let token = tokens
            .get(patch_id)
            .filter(|t| !t.is_cancelled())
            .ok_or_else(|| Error::PatchNotRunning(patch_id.into()))?
            .child_token();
        self.with_execution_owner(patch_id, &context.clone(), |owner| {
            start(
                self.base(),
                patch_id.into(),
                context,
                ExecutionStart {
                    parent: None,
                    token,
                    owner,
                    parent_guard: None,
                },
                body,
            )
        })
    }

    pub(crate) async fn finish_executions(
        &self,
        patch: &str,
        instance: Option<(&str, &InstanceId)>,
    ) {
        let handles = self
            .executions
            .0
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .filter(|e| {
                e.patch == patch
                    && instance.is_none_or(|(frame, id)| {
                        e.frame.as_deref() == Some(frame) && e.instance.as_ref() == Some(id)
                    })
            })
            .map(ExecutionHandle)
            .collect::<Vec<_>>();
        for handle in &handles {
            handle.cancel();
        }
        for handle in handles {
            handle.wait().await;
        }
    }
}
