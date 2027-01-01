use std::any::Any;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::sync::watch;

use crate::config::ModuleConfigs;
use crate::context::ModuleContext;
use crate::error::{Error, Result};
use crate::modular_agent::ModularAgent;
use crate::runtime::runtime;
use crate::sequence::{StreamReceiver, StreamStart};
use crate::spec::ModuleSpec;
use crate::value::Value;

/// The lifecycle status of a module.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModuleStatus {
    #[default]
    Init,
    Start,
    Stop,
}

/// The severity of a record a module emits as [`ModularAgentEvent::ModuleLog`].
///
/// Kept independent of any logging crate so each host maps it onto its own
/// logger.
///
/// [`ModularAgentEvent::ModuleLog`]: crate::ModularAgentEvent::ModuleLog
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModuleLogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

impl std::str::FromStr for ModuleLogLevel {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            _ => Err(Error::InvalidConfig(format!(
                "log level must be one of error, warn, info, debug: {s}"
            ))),
        }
    }
}

/// A failed edit can still leave an editable change in the patch.
#[derive(Debug, thiserror::Error)]
pub enum ModuleEditError {
    /// The edit was rejected before storage.
    #[error(transparent)]
    Rejected(#[from] Error),
    /// Storage succeeded but application failed, even if the same values
    /// were submitted again.
    #[error(transparent)]
    Changed(Error),
}

impl ModuleEditError {
    pub fn into_error(self) -> Error {
        match self {
            Self::Rejected(error) | Self::Changed(error) => error,
        }
    }
}

pub type ModuleEditResult = Result<(), ModuleEditError>;

/// Control messages sent to a running module's loop. Input values do not
/// travel here: they are queued on the module's incoming connections.
pub(crate) enum ModuleMessage {
    /// Configuration value update.
    Config { key: String, value: Value },

    /// Configuration patch with an optional application receipt.
    Configs {
        configs: ModuleConfigs,
        reply: Option<tokio::sync::oneshot::Sender<ModuleEditResult>>,
    },

    /// The modules started along with this one are all up.
    PatchStarted,

    /// Stop the module.
    Stop,
}

/// The core trait for all modules.
///
/// All modules implement this trait. Defines lifecycle management,
/// configuration access, and message processing.
#[async_trait]
pub trait Module: Send + Sync + 'static {
    /// Constructs a new module instance.
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self>
    where
        Self: Sized;

    /// Returns the `ModularAgent`.
    fn ma(&self) -> &ModularAgent;

    /// Returns the unique module ID.
    fn id(&self) -> &str;

    /// Returns the current lifecycle status.
    fn status(&self) -> &ModuleStatus;

    /// Returns the module specification.
    fn spec(&self) -> &ModuleSpec;

    /// Updates the module specification.
    fn update_spec(&mut self, spec_update: &JsonValue) -> Result<()>;

    /// Report whether a failed edit reached the stored spec. Implementations
    /// which commit before validation must distinguish application failures.
    fn edit_spec(&mut self, value: &JsonValue) -> ModuleEditResult {
        self.update_spec(value).map_err(ModuleEditError::Rejected)
    }

    /// Like set_configs, with the storage outcome preserved.
    fn edit_configs(&mut self, configs: ModuleConfigs) -> ModuleEditResult {
        self.set_configs(configs).map_err(ModuleEditError::Rejected)
    }

    /// Returns the module definition name.
    fn def_name(&self) -> &str;

    /// Returns the module's configuration.
    ///
    /// # Errors
    ///
    /// Returns `NoConfig` if no configuration is available.
    fn configs(&self) -> Result<&ModuleConfigs>;

    /// A retained configuration failure. The spec remains editable.
    fn config_error(&self) -> Option<&Error> {
        None
    }

    /// Observe diagnostics while process() holds the module lock. AsModule
    /// supplies a live receiver. Direct implementations of Module with
    /// changing diagnostics must override this initial snapshot.
    fn subscribe_config_errors(&mut self) -> watch::Receiver<Option<String>> {
        watch::channel(self.config_error().map(ToString::to_string)).1
    }

    /// Sets a configuration value.
    fn set_config(&mut self, key: String, value: Value) -> Result<()>;

    /// Merges configuration values, preserving untouched keys.
    fn set_configs(&mut self, configs: ModuleConfigs) -> Result<()>;

    /// Gets global configuration for this module.
    fn get_global_configs(&self) -> Option<ModuleConfigs> {
        self.ma().get_global_configs(self.def_name())
    }

    /// Returns the patch ID this module belongs to.
    fn patch_id(&self) -> &str;

    /// Sets the patch ID.
    fn set_patch_id(&mut self, patch_id: String);

    /// Starts the module.
    ///
    /// Called when the workflow starts. Use for initialization and initial output.
    async fn start(&mut self) -> Result<()>;

    /// Stops the module.
    async fn stop(&mut self) -> Result<()>;

    /// Called once the modules started along with this one are all up.
    async fn patch_started(&mut self) -> Result<()>;

    /// Opens a receiver for one input stream. See [`AsModule::open_stream`].
    async fn open_stream(
        &mut self,
        _start: StreamStart,
    ) -> Result<Option<Box<dyn StreamReceiver>>> {
        Ok(None)
    }

    /// Processes an input message.
    ///
    /// Called when the module receives a value on an input port.
    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()>;

    /// Returns the shared tokio runtime, or an error if it could not be created.
    fn runtime(&self) -> Result<&tokio::runtime::Runtime> {
        runtime()
    }

    fn as_any(&self) -> &dyn Any;

    fn as_any_mut(&mut self) -> &mut dyn Any;
}

impl dyn Module {
    pub fn as_module<T: Module>(&self) -> Option<&T> {
        self.as_any().downcast_ref::<T>()
    }

    pub fn as_module_mut<T: Module>(&mut self) -> Option<&mut T> {
        self.as_any_mut().downcast_mut::<T>()
    }
}

/// Core data structure for a module.
///
/// Used by modules implementing `AsModule` to store common state.
/// The `#[modular_agent]` macro generates a struct with this as a field.
pub struct ModuleData {
    /// The ModularAgent instance.
    pub ma: ModularAgent,

    /// The unique identifier for this module.
    pub id: String,

    /// The specification of the module (definition, config, etc.).
    pub spec: ModuleSpec,

    /// The patch identifier for the module.
    /// Empty string when the module does not belong to any patch.
    pub patch_id: String,

    /// The current lifecycle status of the module.
    pub status: ModuleStatus,

    // Created only for registered instances, never for temporary ma check builds.
    config_errors: Option<watch::Sender<Option<String>>>,
}

impl ModuleData {
    /// Creates a new `ModuleData` instance.
    ///
    /// Removes any `_`-prefixed config keys that were preserved by
    /// `ModuleDefinition::reconcile_spec()` for lazy migration.
    /// Modules can read these keys from the `spec` parameter in `AsModule::new()`
    /// before calling this method.
    pub fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Self {
        if let Some(ref mut configs) = spec.configs {
            configs.retain(|key, _| !key.starts_with('_'));
        }
        Self {
            ma,
            id,
            spec,
            patch_id: String::new(),
            status: ModuleStatus::Init,
            config_errors: None,
        }
    }
}

/// Trait for types that contain `ModuleData`.
///
/// Required by `AsModule`. Usually implemented automatically via `#[modular_agent]` macro.
pub trait HasModuleData {
    fn data(&self) -> &ModuleData;

    fn mut_data(&mut self) -> &mut ModuleData;
}

/// Simplified trait for implementing custom modules.
///
/// Implement this trait instead of `Module` directly.
/// The `Module` trait is automatically implemented for all types that implement `AsModule`.
///
/// # Cancellation safety
///
/// The module loop races [`process()`](Self::process) against the module's
/// cancellation token, which fires when the module (or its whole patch) is
/// stopped. On cancellation the in-flight `process()` future is **dropped at
/// whatever await point it has reached** — implementations must not rely on
/// running to completion. In particular, outputs emitted before the drop
/// stay emitted, and internal bookkeeping updated across await points (e.g.
/// entries in a pending map) may be left behind; keep such state consistent
/// at every await point or clean it up in [`stop()`](Self::stop).
///
/// A flow-level abort ([`ModularAgent::abort_context`](crate::ModularAgent::abort_context))
/// fires the context's token. From then on the flow's inputs are discarded
/// when a module takes them from its queue, so `process()` is not called for
/// them. A `process()` already running is not interrupted: select on
/// [`ctx.cancel_token()`](crate::ModuleContext::cancel_token) at long awaits
/// to wind down promptly.
///
/// To deliver a final value after aborting a flow, emit it with
/// [`ctx.with_wind_down()`](crate::ModuleContext::with_wind_down): values
/// carrying the mark are processed, and the mark stays on whatever
/// downstream modules emit from them. A module that receives one and starts
/// external work (network requests, DB writes, message posts) should check
/// [`ctx.is_cancelled()`](crate::ModuleContext::is_cancelled) first.
#[async_trait]
pub trait AsModule: HasModuleData + Send + Sync + 'static {
    /// Constructs a new module instance.
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self>
    where
        Self: Sized;

    /// A retained configuration failure. The spec remains editable.
    fn config_error(&self) -> Option<&Error> {
        None
    }

    /// Called when configuration values change.
    ///
    /// Override to react to configuration changes at runtime.
    fn configs_changed(&mut self) -> Result<()> {
        Ok(())
    }

    /// Called when the module starts.
    ///
    /// Override for initialization logic or to emit initial values.
    ///
    /// A `start()` that returns `Err` must release whatever it acquired
    /// before failing: the module goes back to `Init` and `stop()` is not
    /// called for a failed start.
    async fn start(&mut self) -> Result<()> {
        Ok(())
    }

    /// Called when the module stops.
    ///
    /// Override for cleanup logic.
    async fn stop(&mut self) -> Result<()> {
        Ok(())
    }

    /// Called after [`start()`](Self::start), once every module started
    /// along with this one can take input: all the enabled modules of the
    /// patch when the patch starts, the module alone when it is started by
    /// itself.
    ///
    /// Override to emit values at startup. A value emitted from `start()`
    /// is lost when its target starts later; from here it is not. The
    /// other modules' `start()` may still be running, in which case the
    /// value waits in their queue.
    async fn patch_started(&mut self) -> Result<()> {
        Ok(())
    }

    /// Called once at the start of each input stream, even for an empty
    /// stream or a single value. Return a receiver to handle its values and
    /// successful end. Each receiver owns its state, so other streams may
    /// open and finish on this port while this one is still in progress.
    ///
    /// The default (`None`) sends each value to [`process`](Self::process).
    /// The module decides which output streams to open, if any.
    async fn open_stream(
        &mut self,
        _start: StreamStart,
    ) -> Result<Option<Box<dyn StreamReceiver>>> {
        Ok(None)
    }

    /// Processes an input message.
    ///
    /// Override to implement the module's main logic.
    ///
    /// This method may be cancelled by being dropped at any await point (see
    /// the [trait-level docs](AsModule#cancellation-safety)). Long-running
    /// implementations can additionally observe
    /// [`ModuleContext::cancel_token`] to abort gracefully when the flow is
    /// cancelled via [`ModularAgent::abort_context`], recording the
    /// interruption as [`Error::Cancelled`].
    async fn process(&mut self, _ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        Ok(())
    }
}

/// All config writes, including direct calls on a locked module, arrive here
/// after storage. Publish the resulting diagnostic even on application failure.
fn reconfigure<T: AsModule>(module: &mut T) -> ModuleEditResult {
    let result = module.configs_changed();
    if let Some(tx) = &module.data().config_errors {
        let error = AsModule::config_error(module).map(ToString::to_string);
        let changed = *tx.borrow() != error;
        if changed && tx.send(error).is_ok() {
            module
                .ma()
                .emit_module_config_errors_changed(module.patch_id().to_owned());
        }
    }
    result.map_err(ModuleEditError::Changed)
}

/// Records a lifecycle transition and announces it, so hosts can mirror the
/// status without locking the module.
fn set_status<T: AsModule>(module: &mut T, status: ModuleStatus) {
    module.mut_data().status = status;
    module
        .ma()
        .emit_module_status_changed(module.id().to_string(), status);
}

#[async_trait]
impl<T: AsModule> Module for T {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let mut module = T::new(ma, id, spec)?;
        module.mut_data().status = ModuleStatus::Init;
        Ok(module)
    }

    fn ma(&self) -> &ModularAgent {
        &self.data().ma
    }

    fn id(&self) -> &str {
        &self.data().id
    }

    fn spec(&self) -> &ModuleSpec {
        &self.data().spec
    }

    fn update_spec(&mut self, value: &JsonValue) -> Result<()> {
        self.edit_spec(value).map_err(ModuleEditError::into_error)
    }

    fn edit_spec(&mut self, value: &JsonValue) -> ModuleEditResult {
        self.mut_data().spec.update(value)?;
        if value.get("configs").is_some() {
            reconfigure(self)?;
        }
        Ok(())
    }

    fn status(&self) -> &ModuleStatus {
        &self.data().status
    }

    fn def_name(&self) -> &str {
        self.data().spec.def_name.as_str()
    }

    fn configs(&self) -> Result<&ModuleConfigs> {
        self.data().spec.configs.as_ref().ok_or(Error::NoConfig)
    }

    fn config_error(&self) -> Option<&Error> {
        AsModule::config_error(self)
    }

    fn subscribe_config_errors(&mut self) -> watch::Receiver<Option<String>> {
        let initial = AsModule::config_error(self).map(ToString::to_string);
        self.mut_data()
            .config_errors
            .get_or_insert_with(|| watch::Sender::new(initial))
            .subscribe()
    }

    fn set_config(&mut self, key: String, value: Value) -> Result<()> {
        if let Some(configs) = &mut self.mut_data().spec.configs {
            configs.set(key, value);
            reconfigure(self).map_err(ModuleEditError::into_error)?;
        }
        Ok(())
    }

    fn set_configs(&mut self, configs: ModuleConfigs) -> Result<()> {
        self.edit_configs(configs)
            .map_err(ModuleEditError::into_error)
    }

    fn edit_configs(&mut self, configs: ModuleConfigs) -> ModuleEditResult {
        self.mut_data().spec.merge_configs(configs);
        reconfigure(self)
    }

    fn patch_id(&self) -> &str {
        &self.data().patch_id
    }

    fn set_patch_id(&mut self, patch_id: String) {
        self.mut_data().patch_id = patch_id;
    }

    async fn start(&mut self) -> Result<()> {
        set_status(self, ModuleStatus::Start);

        if let Err(e) = <T as AsModule>::start(self).await {
            // A failed start leaves no running module behind; report it as
            // never started so stop_module skips stop() and configs are
            // written directly.
            set_status(self, ModuleStatus::Init);
            self.ma()
                .emit_module_error(self.id().to_string(), e.to_string());
            return Err(e);
        }

        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        set_status(self, ModuleStatus::Stop);
        // The module loop is already gone. A failed cleanup must not
        // leave the module in Stop and prevent a subsequent start.
        let result = <T as AsModule>::stop(self).await;
        set_status(self, ModuleStatus::Init);
        result
    }

    async fn patch_started(&mut self) -> Result<()> {
        if let Err(e) = <T as AsModule>::patch_started(self).await {
            self.ma()
                .emit_module_error(self.id().to_string(), e.to_string());
            return Err(e);
        }
        Ok(())
    }

    async fn open_stream(&mut self, start: StreamStart) -> Result<Option<Box<dyn StreamReceiver>>> {
        <T as AsModule>::open_stream(self, start).await
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        let result = <T as AsModule>::process(self, ctx.clone(), port, value).await;
        if let Err(e) = &result {
            report_input_error(self, ctx, e).await;
        }
        result
    }

    fn get_global_configs(&self) -> Option<ModuleConfigs> {
        self.ma().get_global_configs(self.def_name())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

pub(crate) async fn report_input_error(module: &dyn Module, ctx: ModuleContext, error: &Error) {
    let id = module.id();
    module
        .ma()
        .emit_module_error(id.to_string(), error.to_string());
    if let Err(e) = module
        .ma()
        .send_module_out(
            id.to_string(),
            ctx,
            "err".into(),
            Value::Error(Arc::new(error.clone())),
        )
        .await
    {
        log::error!("Failed to send error message for {id}: {e}");
    }
}

/// Creates a boxed module instance from a concrete type.
#[doc(hidden)]
pub fn new_module_boxed<T: Module>(
    ma: ModularAgent,
    id: String,
    spec: ModuleSpec,
) -> Result<Box<dyn Module>> {
    Ok(Box::new(T::new(ma, id, spec)?))
}

/// Creates a module based on its definition.
///
/// Looks up the module definition by name and calls the appropriate constructor.
pub(crate) fn module_new(
    ma: ModularAgent,
    module_id: String,
    mut spec: ModuleSpec,
) -> Result<Box<dyn Module>> {
    let def;
    {
        let def_name = &spec.def_name;
        let defs = ma.defs.lock();
        def = defs
            .get(def_name)
            .ok_or_else(|| Error::UnknownDefName(def_name.to_string()))?
            .clone();
    }

    def.reconcile_spec(&mut spec);

    if let Some(new_boxed) = def.new_boxed {
        return new_boxed(ma, module_id, spec);
    }

    Err(Error::UnknownDefKind(def.kind.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModuleConfigs;
    use crate::value::Value;

    #[test]
    fn test_module_data_new_strips_prefixed_keys() {
        let ma = ModularAgent::init().unwrap();
        let mut configs = ModuleConfigs::new();
        configs.set("name".into(), Value::string("hello"));
        configs.set("count".into(), Value::integer(10));
        configs.set("_old_key".into(), Value::string("stale"));
        configs.set("_removed".into(), Value::integer(42));

        let spec = ModuleSpec {
            configs: Some(configs),
            ..Default::default()
        };

        let data = ModuleData::new(ma.clone(), "test_id".into(), spec);

        let c = data.spec.configs.as_ref().unwrap();
        assert_eq!(c.get_string_or_default("name"), "hello");
        assert_eq!(c.get_integer_or_default("count"), 10);
        assert!(c.get("_old_key").is_err());
        assert!(c.get("_removed").is_err());

        ma.quit();
    }
}
