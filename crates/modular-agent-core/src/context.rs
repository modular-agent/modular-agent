use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::value::{Value, ValueObject};

/// Event-scoped context that identifies a single flow across modules and carries auxiliary metadata.
///
/// A context is created per externally triggered event (user input, timer, webhook, etc.) so that
/// modules connected through connections can recognize they are handling the same flow. It can carry
/// auxiliary metadata useful for processing without altering the primary payload.
/// Instances are cheap to clone and return new copies instead of mutating in place.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModuleContext {
    /// Unique identifier assigned when the context is created.
    id: usize,

    /// Variables stored in this context.
    #[serde(skip_serializing_if = "Option::is_none")]
    vars: Option<ValueObject>,

    /// Cancellation token for aborting processing of this flow.
    ///
    /// Attached when opening a sequence or receiving a single value; never
    /// serialized. Cancellation is cooperative: long-running modules observe
    /// it via [`cancel_token()`](Self::cancel_token) to abort gracefully.
    ///
    /// Arc-wrapped so the orchestrator's context-token registry can hold a
    /// `Weak` reference and detect when a flow has ended (no context clone
    /// holds the token anymore).
    #[serde(skip)]
    cancel: Option<Arc<CancellationToken>>,

    /// Set by [`with_wind_down()`](Self::with_wind_down); never serialized.
    #[serde(skip)]
    wind_down: bool,
}

impl ModuleContext {
    /// Hold one token for the whole lifetime of a sequence, including
    /// pauses between writes while all input queues are empty.
    pub(crate) fn tracked(self, ma: &crate::ModularAgent) -> Self {
        if self.cancel.is_some() {
            self
        } else {
            self.with_cancel_token(ma.context_token(self.id))
        }
    }

    pub(crate) async fn interrupted(&self) {
        match &self.cancel {
            Some(token) if !self.wind_down => token.cancelled().await,
            _ => std::future::pending().await,
        }
    }

    /// Creates a new context with a unique identifier and no state.
    pub fn new() -> Self {
        Self {
            id: new_id(),
            vars: None,
            cancel: None,
            wind_down: false,
        }
    }

    /// Returns the unique identifier for this context.
    pub fn id(&self) -> usize {
        self.id
    }

    // Variables

    /// Retrieves an immutable reference to a stored variable, if present.
    pub fn get_var(&self, key: &str) -> Option<&Value> {
        self.vars.as_ref().and_then(|vars| vars.get(key))
    }

    /// Returns a new context with the provided variable inserted while keeping the current context unchanged.
    pub fn with_var(&self, key: String, value: Value) -> Self {
        let mut ctx = self.clone();
        ctx.vars.get_or_insert_default().insert(key, value);
        ctx
    }

    // Cancellation

    /// Returns the cancellation token attached to this context, if any.
    ///
    /// Long-running `process()` implementations can `select!` on
    /// `token.cancelled()` to abort gracefully when the flow is cancelled
    /// via [`ModularAgent::abort_context`](crate::ModularAgent::abort_context)
    /// (the token is shared by every module handling the same flow).
    pub fn cancel_token(&self) -> Option<&CancellationToken> {
        self.cancel.as_deref()
    }

    /// Keep the registry's weak token alive while an evaluator is in flight.
    /// Wind-down deliveries must still be processed after a flow abort.
    pub(crate) fn execution_cancel(&self) -> Arc<CancellationToken> {
        if self.wind_down {
            Arc::default()
        } else {
            self.cancel.clone().unwrap_or_default()
        }
    }

    /// Returns a new context carrying the given cancellation token.
    pub fn with_cancel_token(&self, token: impl Into<Arc<CancellationToken>>) -> Self {
        Self {
            cancel: Some(token.into()),
            ..self.clone()
        }
    }

    /// Returns `true` if this context carries a token that has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|t| t.is_cancelled())
    }

    /// Returns a context whose values are still delivered after the flow is
    /// aborted.
    ///
    /// An aborted flow's inputs are discarded before `process()` is called.
    /// A module that has to tell the rest of the graph how the flow ended
    /// emits its final value with a marked context.
    /// The mark travels with the context, so modules that pass the value on
    /// with the context they received need no change. Mark only such closing
    /// values: everything else a cancelled flow emits is meant to be dropped.
    pub fn with_wind_down(&self) -> Self {
        Self {
            wind_down: true,
            ..self.clone()
        }
    }

    /// Returns `true` if this context was marked by
    /// [`with_wind_down()`](Self::with_wind_down).
    pub fn is_wind_down(&self) -> bool {
        self.wind_down
    }
}

// ID generation
static CONTEXT_ID_COUNTER: AtomicUsize = AtomicUsize::new(1);

/// Generates a monotonically increasing identifier for contexts.
fn new_id() -> usize {
    CONTEXT_ID_COUNTER.fetch_add(1, Ordering::Relaxed)
}

// Tests
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn new_assigns_unique_ids() {
        let ctx1 = ModuleContext::new();
        let ctx2 = ModuleContext::new();

        assert_ne!(ctx1.id(), 0);
        assert_ne!(ctx2.id(), 0);
        assert_ne!(ctx1.id(), ctx2.id());
        assert_eq!(ctx1.id(), ctx1.clone().id());
    }

    #[test]
    fn with_var_sets_value_without_mutating_original() {
        let ctx = ModuleContext::new();
        assert!(ctx.get_var("answer").is_none());

        let updated = ctx.with_var("answer".into(), Value::integer(42));

        assert!(ctx.get_var("answer").is_none());
        assert_eq!(updated.get_var("answer"), Some(&Value::integer(42)));
        assert_eq!(ctx.id(), updated.id());
    }

    #[test]
    fn clone_preserves_vars() {
        let ctx = ModuleContext::new().with_var("key".into(), Value::integer(1));
        let cloned = ctx.clone();

        assert_eq!(cloned.get_var("key"), Some(&Value::integer(1)));
        assert_eq!(cloned.id(), ctx.id());
    }

    #[test]
    fn serialization_skips_empty_optional_fields() {
        let ctx = ModuleContext::new();
        let json_ctx = serde_json::to_value(&ctx).unwrap();

        assert!(json_ctx.get("id").and_then(|v| v.as_u64()).is_some());
        assert!(json_ctx.get("vars").is_none());

        let populated = ctx
            .with_var("key".into(), Value::string("value"))
            .with_cancel_token(CancellationToken::new())
            .with_wind_down();
        let json_populated = serde_json::to_value(&populated).unwrap();

        assert_eq!(json_populated["vars"]["key"], json!("value"));
        assert_eq!(
            json_populated,
            json!({"id": ctx.id(), "vars": {"key": "value"}})
        );
    }
}
