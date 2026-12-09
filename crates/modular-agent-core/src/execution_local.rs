use crate::{Error, ExecutionScope, Result};
use std::marker::PhantomData;

/// A typed key for state owned by an execution, namespaced by runtime module id.
/// Unlike FlowLocal, retaining this key never retains a finished execution's value.
pub struct ExecutionLocal<T> {
    module: String,
    name: String,
    _type: PhantomData<fn() -> T>,
}
struct Slot<T> {
    value: T,
}

impl<T: Send + 'static> ExecutionLocal<T> {
    pub fn new(module: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            module: module.into(),
            name: name.into(),
            _type: PhantomData,
        }
    }

    pub fn insert(&self, scope: &ExecutionScope, value: T) -> Result<()> {
        scope.check()?;
        let mut state = scope.inner.state.lock();
        if state.stopping.is_some() || scope.cancel_token().is_cancelled() {
            return Err(Error::ExecutionClosed);
        }
        let key = (self.module.clone(), self.name.clone());
        if state.locals.get(&key).is_some_and(|v| !v.is::<Slot<T>>()) {
            return Err(Error::ExecutionContract(
                "execution-local type mismatch".into(),
            ));
        }
        let previous = state.locals.insert(key, Box::new(Slot { value }));
        drop(state);
        drop(previous);
        Ok(())
    }

    /// The callback must not re-enter execution APIs while the state is borrowed.
    pub fn with<R>(
        &self,
        scope: &ExecutionScope,
        f: impl FnOnce(Option<&mut T>) -> R,
    ) -> Result<R> {
        scope.check()?;
        let mut state = scope.inner.state.lock();
        if state.stopping.is_some() || scope.cancel_token().is_cancelled() {
            return Err(Error::ExecutionClosed);
        }
        let value = state
            .locals
            .get_mut(&(self.module.clone(), self.name.clone()));
        let slot = value
            .map(|v| {
                v.downcast_mut::<Slot<T>>()
                    .ok_or_else(|| Error::ExecutionContract("execution-local type mismatch".into()))
            })
            .transpose()?;
        Ok(f(slot.map(|s| &mut s.value)))
    }

    pub fn take(&self, scope: &ExecutionScope) -> Result<Option<T>> {
        scope.check()?;
        let mut state = scope.inner.state.lock();
        if state.stopping.is_some() || scope.cancel_token().is_cancelled() {
            return Err(Error::ExecutionClosed);
        }
        let key = (self.module.clone(), self.name.clone());
        if state.locals.get(&key).is_some_and(|v| !v.is::<Slot<T>>()) {
            return Err(Error::ExecutionContract(
                "execution-local type mismatch".into(),
            ));
        }
        let value = state.locals.remove(&key);
        drop(state);
        value
            .map(|v| {
                v.downcast::<Slot<T>>()
                    .map(|s| s.value)
                    .map_err(|_| Error::ExecutionContract("execution-local type mismatch".into()))
            })
            .transpose()
    }
}
