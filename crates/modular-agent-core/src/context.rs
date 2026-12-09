use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::instance::InstanceKey;
use crate::value::Value;

/// Event-scoped context that identifies a single flow across modules and carries auxiliary metadata.
///
/// A context is created per externally triggered event (user input, timer, webhook, etc.) so that
/// modules connected through connections can recognize they are handling the same flow. It can carry
/// auxiliary metadata useful for processing without altering the primary payload.
///
/// When a single datum fans out into multiple derived items (e.g., a `map` operation), frames track
/// the branching lineage. Because mapping can nest, frames behave like a stack to preserve ancestry.
/// Instances are cheap to clone and return new copies instead of mutating in place.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModuleContext {
    #[serde(skip)]
    #[cfg(feature = "structured-execution")]
    origins: Option<Arc<Vec<InputOrigin>>>,
    #[serde(skip)]
    #[cfg(feature = "structured-execution")]
    pub(crate) stream_output: Option<Arc<crate::managed_stream::StreamCallback>>,
    /// Explicit execution ownership; never restored from serialized contexts.
    #[serde(skip)]
    #[cfg(feature = "structured-execution")]
    execution: Option<Arc<crate::ExecutionScope>>,
    /// Unique identifier assigned when the context is created.
    id: usize,

    /// Variables stored in this context.
    #[serde(skip_serializing_if = "Option::is_none")]
    vars: Option<im::HashMap<String, Value>>,

    /// Frame stack for tracking branching (e.g., map operations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frames: Option<im::Vector<Frame>>,

    /// Cancellation token for aborting processing of this flow.
    ///
    /// Attached by the module loop before `process()` is invoked; never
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

    /// The instance of a patch this flow belongs to. A dedicated field
    /// rather than a variable: core reads it on delivery, and a module must
    /// not be able to overwrite it as it can a variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<InstanceKey>,
}

/// Lightweight provenance for an input retained by a combining operator.
/// Contains identifiers only, never capabilities that extend a lifetime.
#[cfg(feature = "structured-execution")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputOrigin {
    pub port: String,
    pub context_id: usize,
    pub execution_id: Option<crate::ExecutionId>,
    pub stream_id: Option<crate::StreamId>,
}

#[cfg(feature = "structured-execution")]
impl InputOrigin {
    pub fn new(
        port: impl Into<String>,
        ctx: &ModuleContext,
        stream_id: Option<crate::StreamId>,
    ) -> Self {
        Self {
            port: port.into(),
            context_id: ctx.id(),
            execution_id: ctx.execution().map(|s| s.id()),
            stream_id,
        }
    }
}

/// Frame type for map operations.
pub const FRAME_MAP: &str = "map";

/// Key for the index value in map frames.
pub const FRAME_KEY_INDEX: &str = "index";

/// Key for the length value in map frames.
pub const FRAME_KEY_LENGTH: &str = "length";

impl ModuleContext {
    /// The immediate inputs used by the latest combining operator.
    #[cfg(feature = "structured-execution")]
    pub fn input_origins(&self) -> &[InputOrigin] {
        self.origins
            .as_deref()
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    #[cfg(feature = "structured-execution")]
    pub fn with_input_origins(&self, origins: Vec<InputOrigin>) -> Self {
        Self {
            origins: Some(Arc::new(origins)),
            ..self.clone()
        }
    }
    /// The explicit execution delivering this input, if it has one. Legacy
    /// contexts have no scope. This capability is never serialized.
    #[cfg(feature = "structured-execution")]
    pub fn execution(&self) -> Option<&crate::ExecutionScope> {
        self.execution.as_deref()
    }

    #[cfg(feature = "structured-execution")]
    pub(crate) fn with_execution(&self, scope: crate::ExecutionScope) -> Self {
        Self {
            stream_output: None,
            cancel: Some(Arc::new(scope.cancel_token().clone())),
            execution: Some(Arc::new(scope)),
            wind_down: false,
            ..self.clone()
        }
    }

    #[cfg(feature = "structured-execution")]
    pub(crate) fn clear_execution(&mut self) {
        self.stream_output = None;
        self.execution = None;
        self.cancel = None;
        self.wind_down = false;
    }

    /// Creates a new context with a unique identifier and no state.
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "structured-execution")]
            origins: None,
            #[cfg(feature = "structured-execution")]
            stream_output: None,
            #[cfg(feature = "structured-execution")]
            execution: None,
            id: new_id(),
            vars: None,
            frames: None,
            cancel: None,
            wind_down: false,
            key: None,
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
        let mut vars = if let Some(vars) = &self.vars {
            vars.clone()
        } else {
            im::HashMap::new()
        };
        vars.insert(key, value);
        Self {
            id: self.id,
            vars: Some(vars),
            frames: self.frames.clone(),
            cancel: self.cancel.clone(),
            wind_down: self.wind_down,
            key: self.key.clone(),
            #[cfg(feature = "structured-execution")]
            execution: self.execution.clone(),
            #[cfg(feature = "structured-execution")]
            stream_output: self.stream_output.clone(),
            #[cfg(feature = "structured-execution")]
            origins: self.origins.clone(),
        }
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

    /// Returns a new context carrying the given cancellation token.
    pub fn with_cancel_token(&self, token: impl Into<Arc<CancellationToken>>) -> Self {
        Self {
            id: self.id,
            vars: self.vars.clone(),
            frames: self.frames.clone(),
            cancel: Some(token.into()),
            wind_down: self.wind_down,
            key: self.key.clone(),
            #[cfg(feature = "structured-execution")]
            execution: self.execution.clone(),
            #[cfg(feature = "structured-execution")]
            stream_output: self.stream_output.clone(),
            #[cfg(feature = "structured-execution")]
            origins: self.origins.clone(),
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
    /// (the final message of an interrupted stream, the results of tool
    /// calls that were cut short) emits that value with a marked context.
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

    // Instance key

    /// Returns the key that says which instance of a patch this flow
    /// belongs to, if it has one.
    pub fn key(&self) -> Option<&InstanceKey> {
        self.key.as_ref()
    }

    /// Returns a new context carrying `key` in place of the one it had.
    pub(crate) fn with_key(&self, key: InstanceKey) -> Self {
        Self {
            key: Some(key),
            ..self.clone()
        }
    }

    /// Returns a new context carrying no key.
    #[cfg(feature = "llm")]
    pub(crate) fn without_key(&self) -> Self {
        Self {
            key: None,
            ..self.clone()
        }
    }
}

// ID generation
static CONTEXT_ID_COUNTER: AtomicUsize = AtomicUsize::new(1);

/// Generates a monotonically increasing identifier for contexts.
fn new_id() -> usize {
    CONTEXT_ID_COUNTER.fetch_add(1, Ordering::Relaxed)
}

// Frame stack

/// Describes a single stack frame captured during module execution.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Frame {
    /// The frame type name (e.g., "map").
    pub name: String,

    /// Data associated with this frame.
    pub data: Value,
}

fn map_frame_data(index: usize, len: usize) -> Value {
    let mut data = Value::object_default();
    let _ = data.set(FRAME_KEY_INDEX.to_string(), Value::integer(index as i64));
    let _ = data.set(FRAME_KEY_LENGTH.to_string(), Value::integer(len as i64));
    data
}

fn read_map_frame(frame: &Frame) -> Result<(usize, usize)> {
    let idx = frame
        .data
        .get(FRAME_KEY_INDEX)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| Error::InvalidValue("map frame missing integer index".into()))?;
    let len = frame
        .data
        .get(FRAME_KEY_LENGTH)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| Error::InvalidValue("map frame missing integer length".into()))?;
    if idx < 0 || len < 1 {
        return Err(Error::InvalidValue("Invalid map frame values".into()));
    }
    let (idx, len) = (idx as usize, len as usize);
    if idx >= len {
        return Err(Error::InvalidValue(
            "map frame index is out of bounds".into(),
        ));
    }
    Ok((idx, len))
}

impl ModuleContext {
    /// Returns the current frame stack, if any frames have been pushed.
    pub fn frames(&self) -> Option<&im::Vector<Frame>> {
        self.frames.as_ref()
    }

    /// Appends a new frame to the end of the stack and returns the updated context.
    pub fn push_frame(&self, name: String, data: Value) -> Self {
        let mut frames = if let Some(frames) = &self.frames {
            frames.clone()
        } else {
            im::Vector::new()
        };
        frames.push_back(Frame { name, data });
        Self {
            id: self.id,
            vars: self.vars.clone(),
            frames: Some(frames),
            cancel: self.cancel.clone(),
            wind_down: self.wind_down,
            key: self.key.clone(),
            #[cfg(feature = "structured-execution")]
            execution: self.execution.clone(),
            #[cfg(feature = "structured-execution")]
            stream_output: self.stream_output.clone(),
            #[cfg(feature = "structured-execution")]
            origins: self.origins.clone(),
        }
    }

    /// Pushes a map frame with index/length metadata after validating bounds.
    pub fn push_map_frame(&self, index: usize, len: usize) -> Result<Self> {
        if len == 0 {
            return Err(Error::InvalidValue(
                "map frame length must be positive".into(),
            ));
        }
        if index >= len {
            return Err(Error::InvalidValue(
                "map frame index is out of bounds".into(),
            ));
        }
        Ok(self.push_frame(FRAME_MAP.to_string(), map_frame_data(index, len)))
    }

    /// Returns the most recent map frame's (index, length) if present at the top of the stack.
    pub fn current_map_frame(&self) -> Result<Option<(usize, usize)>> {
        let frames = match self.frames() {
            Some(frames) => frames,
            None => return Ok(None),
        };
        let Some(last_index) = frames.len().checked_sub(1) else {
            return Ok(None);
        };
        let Some(frame) = frames.get(last_index) else {
            return Ok(None);
        };
        if frame.name != FRAME_MAP {
            return Ok(None);
        }
        read_map_frame(frame).map(Some)
    }

    /// Removes the most recent map frame, erroring if the top frame is missing or not a map frame.
    pub fn pop_map_frame(&self) -> Result<ModuleContext> {
        let (frame, next_ctx) = self.pop_frame();
        match frame {
            Some(f) if f.name == FRAME_MAP => Ok(next_ctx),
            Some(f) => Err(Error::InvalidValue(format!(
                "Unexpected frame '{}', expected map",
                f.name
            ))),
            None => Err(Error::InvalidValue("Missing map frame in context".into())),
        }
    }

    /// Collects all map frame (index, length) tuples in order, validating each entry.
    pub fn map_frame_indices(&self) -> Result<Vec<(usize, usize)>> {
        let mut indices = Vec::new();
        let Some(frames) = self.frames() else {
            return Ok(indices);
        };
        for frame in frames.iter() {
            if frame.name != FRAME_MAP {
                continue;
            }
            let (idx, len) = read_map_frame(frame)?;
            indices.push((idx, len));
        }
        Ok(indices)
    }

    /// Returns a stable key combining the context id with all map frame indices, if present.
    pub fn ctx_key(&self) -> Result<String> {
        let map_frames = self.map_frame_indices()?;
        if map_frames.is_empty() {
            return Ok(self.id().to_string());
        }
        let parts: Vec<String> = map_frames
            .iter()
            .map(|(idx, len)| format!("{}:{}", idx, len))
            .collect();
        Ok(format!("{}:{}", self.id(), parts.join(",")))
    }

    /// Removes the most recently pushed frame and returns it together with the updated context.
    /// If the stack is empty, `None` is returned alongside an unchanged context.
    pub fn pop_frame(&self) -> (Option<Frame>, Self) {
        if let Some(frames) = &self.frames {
            if frames.is_empty() {
                return (None, self.clone());
            }
            let mut frames = frames.clone();
            let last = frames.pop_back().unwrap(); // safe unwrap after is_empty check

            let new_frames = if frames.is_empty() {
                None
            } else {
                Some(frames)
            };
            return (
                Some(last),
                Self {
                    id: self.id,
                    vars: self.vars.clone(),
                    frames: new_frames,
                    cancel: self.cancel.clone(),
                    wind_down: self.wind_down,
                    key: self.key.clone(),
                    #[cfg(feature = "structured-execution")]
                    execution: self.execution.clone(),
                    #[cfg(feature = "structured-execution")]
                    stream_output: self.stream_output.clone(),
                    #[cfg(feature = "structured-execution")]
                    origins: self.origins.clone(),
                },
            );
        }
        (None, self.clone())
    }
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
    fn push_and_pop_frames() {
        let ctx = ModuleContext::new();
        assert!(ctx.frames().is_none());

        let ctx = ctx
            .push_frame("first".into(), Value::string("a"))
            .push_frame("second".into(), Value::integer(2));

        let frames = ctx.frames().expect("frames should be present");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].name, "first");
        assert_eq!(frames[1].name, "second");
        assert_eq!(frames[1].data, Value::integer(2));

        let (popped_second, ctx) = ctx.pop_frame();
        let popped_second = popped_second.expect("second frame should exist");
        assert_eq!(popped_second.name, "second");
        assert_eq!(ctx.frames().unwrap().len(), 1);
        assert_eq!(ctx.frames().unwrap()[0].name, "first");

        let (popped_first, ctx) = ctx.pop_frame();
        assert_eq!(popped_first.unwrap().name, "first");
        assert!(ctx.frames().is_none());

        let (no_frame, ctx_after_empty) = ctx.pop_frame();
        assert!(no_frame.is_none());
        assert!(ctx_after_empty.frames().is_none());
    }

    #[test]
    fn clone_preserves_vars() {
        let ctx = ModuleContext::new().with_var("key".into(), Value::integer(1));
        let cloned = ctx.clone();

        assert_eq!(cloned.get_var("key"), Some(&Value::integer(1)));
        assert_eq!(cloned.id(), ctx.id());
    }

    #[test]
    fn clone_preserves_frames() {
        let ctx = ModuleContext::new().push_frame("frame".into(), Value::string("data"));
        let cloned = ctx.clone();

        let frames = cloned.frames().expect("cloned frames should exist");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].name, "frame");
        assert_eq!(frames[0].data, Value::string("data"));
        assert_eq!(cloned.id(), ctx.id());
    }

    #[test]
    fn serialization_skips_empty_optional_fields() {
        let ctx = ModuleContext::new();
        let json_ctx = serde_json::to_value(&ctx).unwrap();

        assert!(json_ctx.get("id").and_then(|v| v.as_u64()).is_some());
        assert!(json_ctx.get("vars").is_none());
        assert!(json_ctx.get("frames").is_none());

        let populated = ctx
            .with_var("key".into(), Value::string("value"))
            .push_frame("frame".into(), Value::integer(1));
        let json_populated = serde_json::to_value(&populated).unwrap();

        assert_eq!(json_populated["vars"]["key"], json!("value"));
        let frames = json_populated["frames"]
            .as_array()
            .expect("frames should serialize as array");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["name"], json!("frame"));
        assert_eq!(frames[0]["data"], json!(1));
    }

    #[test]
    fn map_frame_helpers_validate_and_track_indices() -> Result<()> {
        let ctx = ModuleContext::new();
        let ctx = ctx.push_map_frame(0, 2)?;
        let ctx = ctx.push_map_frame(1, 3)?;

        let indices = ctx.map_frame_indices()?;
        assert_eq!(indices, vec![(0, 2), (1, 3)]);

        let current = ctx.current_map_frame()?.expect("map frame should exist");
        assert_eq!(current, (1, 3));

        let key = ctx.ctx_key()?;
        assert_eq!(key, format!("{}:0:2,1:3", ctx.id()));

        let ctx = ctx.pop_map_frame()?;
        let current_after_pop = ctx.current_map_frame()?.expect("map frame should remain");
        assert_eq!(current_after_pop, (0, 2));

        Ok(())
    }

    #[test]
    fn pop_map_frame_errors_when_missing_or_wrong_kind() {
        let ctx = ModuleContext::new();
        assert!(ctx.pop_map_frame().is_err());

        let ctx = ctx.push_frame("other".into(), Value::unit());
        assert!(ctx.pop_map_frame().is_err());
    }

    #[test]
    fn push_map_frame_rejects_invalid_bounds() {
        let ctx = ModuleContext::new();
        assert!(ctx.push_map_frame(0, 0).is_err());
        assert!(ctx.push_map_frame(2, 1).is_err());
    }
}
