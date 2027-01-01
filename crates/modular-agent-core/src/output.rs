use crate::context::ModuleContext;
use crate::error::Result;
use crate::message::Route;
use crate::module::{Module, ModuleLogLevel};
use crate::sequence::SequenceWriter;
use crate::value::Value;
use std::future::Future;
use std::pin::Pin;

/// Trait for sending output values and emitting events from modules.
///
/// This trait is automatically implemented for all types that implement `Module`.
/// It provides methods for sending values to output ports and notifying the
/// orchestrator about configuration changes and errors.
pub trait ModuleOutput {
    /// Opens an independent stream on this output, before its first value
    /// exists. The writer can outlive this call and other streams can open
    /// on the same port. Call [`SequenceWriter::finish`] even for an empty stream.
    fn open_sequence(
        &self,
        ctx: ModuleContext,
        port: impl Into<String>,
    ) -> impl Future<Output = Result<SequenceWriter>> + Send
    where
        Self: Module,
    {
        let port = port.into();
        async move {
            let routes = Route::outputs(self.ma(), self.id(), &port);
            let owner = self
                .ma()
                .module_tokens
                .lock()
                .get(self.id())
                .map(|(_, token)| token.clone());
            SequenceWriter::open(self.ma(), ctx, routes, None, owner).await
        }
    }

    /// Sends a value to an output port asynchronously (raw version with String port).
    ///
    /// This is the low-level method; prefer using `output()` which accepts
    /// any type that can be converted to String.
    fn output_raw(
        &self,
        ctx: ModuleContext,
        port: String,
        value: Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>>;

    /// Sends a value to an output port.
    ///
    /// The value goes into the queue of each connection leaving the port.
    /// Where a queue is full and its connection waits (the default), this
    /// waits until the consumer makes room: a slow consumer slows down the
    /// modules that feed it. A wait longer than the stall threshold is
    /// reported as [`ModularAgentEvent::DeliveryStalled`](crate::ModularAgentEvent::DeliveryStalled).
    ///
    /// Call it from a module's own tasks (timers, listeners) too, so they are
    /// paced by their consumers instead of dropping values.
    fn output<S: Into<String>>(
        &self,
        ctx: ModuleContext,
        port: S,
        value: Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        self.output_raw(ctx, port.into(), value)
    }

    /// Sends a value to an output port without waiting (raw version).
    fn try_output_raw(&self, ctx: ModuleContext, port: String, value: Value) -> Result<()>;

    /// Sends a value to an output port without waiting.
    ///
    /// Best effort, for synchronous code that cannot await: a full
    /// connection that would make [`output`](Self::output) wait does not
    /// get the value, and a warning is logged. Discouraged — use `output`
    /// wherever an await is possible.
    fn try_output<S: Into<String>>(&self, ctx: ModuleContext, port: S, value: Value) -> Result<()> {
        self.try_output_raw(ctx, port.into(), value)
    }

    /// Emits a configuration update event (raw version with String key).
    fn emit_config_updated_raw(&self, key: String, value: Value);

    /// Emits a configuration update event.
    ///
    /// Notifies the orchestrator that a configuration value has changed,
    /// typically used when a module updates its own configuration.
    fn emit_config_updated<S: Into<String>>(&self, key: S, value: Value) {
        self.emit_config_updated_raw(key.into(), value);
    }

    /// Emits a module spec update event (raw version).
    fn emit_module_spec_updated_raw(&self);

    /// Emits a module spec update event.
    ///
    /// Notifies the orchestrator that the module's specification has changed
    /// (e.g., ports were added or removed dynamically).
    fn emit_module_spec_updated(&self) {
        self.emit_module_spec_updated_raw();
    }

    /// Emits an error event (raw version with String message).
    fn emit_error_raw(&self, message: String);

    /// Emits an error event.
    ///
    /// Notifies the orchestrator that an error occurred in this module.
    #[allow(unused)]
    fn emit_error<S: Into<String>>(&self, message: S) {
        self.emit_error_raw(message.into());
    }

    /// Emits a log record event (raw version with String message).
    fn emit_log_raw(&self, level: ModuleLogLevel, message: String);

    /// Emits a log record event.
    ///
    /// Hosts write the record to their log, tagged with this module.
    fn emit_log<S: Into<String>>(&self, level: ModuleLogLevel, message: S) {
        self.emit_log_raw(level, message.into());
    }
}

impl<T: Module + ?Sized> ModuleOutput for T {
    fn output_raw(
        &self,
        ctx: ModuleContext,
        port: String,
        value: Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            self.ma()
                .send_module_out(self.id().into(), ctx, port, value)
                .await
        })
    }

    fn try_output_raw(&self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        self.ma()
            .try_send_module_out(self.id().into(), ctx, port, value)
    }

    fn emit_config_updated_raw(&self, key: String, value: Value) {
        self.ma()
            .emit_module_config_updated(self.id().to_string(), key, value);
    }

    fn emit_module_spec_updated_raw(&self) {
        self.ma().emit_module_spec_updated(self.id().to_string());
    }

    fn emit_error_raw(&self, message: String) {
        self.ma().emit_module_error(self.id().to_string(), message);
    }

    fn emit_log_raw(&self, level: ModuleLogLevel, message: String) {
        self.ma()
            .emit_module_log(self.id().to_string(), level, message);
    }
}
