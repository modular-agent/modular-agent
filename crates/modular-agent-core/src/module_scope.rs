//! Resources owned by one running module (and therefore by its instance).
use std::{any::Any, collections::HashMap, future::Future, sync::Arc};

use parking_lot::Mutex;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{Error, Result};

/// A module's current lifetime. Clones are capabilities, not owners: the engine
/// closes the scope on stop, failed start, and instance removal. A restart gets
/// a fresh scope; retained old capabilities remain closed.
#[derive(Clone, Default)]
pub struct ModuleScope(Arc<Inner>);

#[derive(Default)]
struct Inner {
    state: Mutex<HashMap<String, Box<dyn Any + Send>>>,
    cancelled: CancellationToken,
    tasks: TaskTracker,
}

impl ModuleScope {
    /// Access typed instance-local state without retaining execution contexts.
    /// The callback must not re-enter this scope. State is cleared on stop.
    pub fn with_state<T: Default + Send + 'static, R>(
        &self,
        key: &str,
        f: impl FnOnce(&mut T) -> R,
    ) -> Result<R> {
        let mut state = self.0.state.lock();
        if self.is_closed() {
            return Err(Error::ExecutionClosed);
        }
        let slot = state
            .entry(key.into())
            .or_insert_with(|| Box::<T>::default());
        let value = slot
            .downcast_mut::<T>()
            .ok_or_else(|| Error::ExecutionContract("module-local type mismatch".into()))?;
        Ok(f(value))
    }

    pub fn is_closed(&self) -> bool {
        self.0.cancelled.is_cancelled()
    }

    /// Register before scheduling. Dropping the returned future unregisters the
    /// work. Closing this scope drops its body. For stream work use
    /// spawn_execution_task, which cancels the execution before dropping streams.
    pub fn track<F>(&self, future: F) -> Result<impl Future<Output = Result<()>> + Send + 'static>
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        self.track_inner(None, future)
    }

    /// Register work with both its module and execution. Stopping either owner
    /// cancels the execution before dropping unfinished stream producers.
    pub fn spawn_execution_task<F>(
        &self,
        execution: &crate::ExecutionScope,
        future: F,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        execution.spawn_task(self.track_inner(Some(execution.handle()), future)?)
    }

    fn track_inner<F>(
        &self,
        execution: Option<crate::ExecutionHandle>,
        future: F,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static>
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let _lock = self.0.state.lock();
        if self.is_closed() {
            return Err(Error::ExecutionClosed);
        }
        let guard = self.0.tasks.token();
        let cancel = self.0.cancelled.clone();
        Ok(async move {
            let _guard = guard;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    if let Some(execution) = execution { execution.cancel(); }
                    Err(Error::Cancelled)
                },
                result = future => result,
            }
        })
    }

    /// Prevent new work and cancel registered futures. Use close to await cleanup.
    pub fn cancel(&self) {
        let state = {
            let mut state = self.0.state.lock();
            self.0.cancelled.cancel();
            self.0.tasks.close();
            std::mem::take(&mut *state)
        };
        drop(state);
    }

    pub async fn close(&self) {
        self.cancel();
        self.0.tasks.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn close_cancels_work_clears_state_and_rejects_old_capabilities() {
        let scope = ModuleScope::default();
        let value = Arc::new(());
        let weak = Arc::downgrade(&value);
        scope
            .with_state::<Option<Arc<()>>, _>("value", |slot| *slot = Some(value))
            .unwrap();
        let task = tokio::spawn(scope.track(std::future::pending()).unwrap());
        scope.close().await;
        assert!(matches!(task.await.unwrap(), Err(Error::Cancelled)));
        assert!(weak.upgrade().is_none());
        assert!(scope.with_state::<usize, _>("new", |_| ()).is_err());
        assert!(scope.track(async { Ok(()) }).is_err());
    }
}
