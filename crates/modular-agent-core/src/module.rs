use std::any::Any;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::config::ModuleConfigs;
use crate::context::ModuleContext;
use crate::error::{Error, Result};
use crate::instance::{InstanceId, InstanceKey};
use crate::modular_agent::ModularAgent;
use crate::runtime::runtime;
use crate::saved::SavedSlot;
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

/// Control messages sent to a running module's loop. Input values do not
/// travel here: they are queued on the module's incoming connections.
pub(crate) enum ModuleMessage {
    /// Configuration value update.
    Config { key: String, value: Value },

    /// Full configuration update.
    Configs { configs: ModuleConfigs },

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

    /// Returns the module definition name.
    fn def_name(&self) -> &str;

    /// Returns the module's configuration.
    ///
    /// # Errors
    ///
    /// Returns `NoConfig` if no configuration is available.
    fn configs(&self) -> Result<&ModuleConfigs>;

    /// Sets a configuration value.
    fn set_config(&mut self, key: String, value: Value) -> Result<()>;

    /// Sets the entire configuration.
    fn set_configs(&mut self, configs: ModuleConfigs) -> Result<()>;

    /// Gets global configuration for this module.
    fn get_global_configs(&self) -> Option<ModuleConfigs> {
        self.ma().get_global_configs(self.def_name())
    }

    /// Returns the patch ID this module belongs to.
    fn patch_id(&self) -> &str;

    /// Sets the patch ID.
    fn set_patch_id(&mut self, patch_id: String);

    /// Returns the instance this module is a copy for. `None` for a module
    /// of the patch's spec, whether it is in a frame or not.
    fn instance(&self) -> Option<&InstanceId>;

    /// Returns the frame whose instance this module is a copy for. `None`
    /// where [`instance`](Self::instance) is.
    fn instance_frame(&self) -> Option<&str>;

    /// Sets the instance of the frame `frame_id` this module is a copy for.
    fn set_instance(&mut self, frame_id: String, instance: InstanceId);

    /// Returns `ctx` carrying the key `value` of the frame `frame_id` of
    /// this module's patch.
    ///
    /// Where a connection leads into that frame, a value sent with the
    /// returned context goes to the instance `value` names, which is made
    /// if the frame does not have it yet: every flow keyed with the same
    /// value runs in the same copy of the frame's modules. The key replaces
    /// the one `ctx` had, and gives way to one the value itself has at the
    /// frame's `key` path.
    ///
    /// [`ModularAgent::target_frame`] tells which frame the connections
    /// from one of the module's ports lead into.
    fn keyed(&self, ctx: &ModuleContext, frame_id: &str, value: String) -> ModuleContext {
        ctx.with_key(InstanceKey::persistent(self.patch_id(), frame_id, value))
    }

    /// Starts the module.
    ///
    /// Called when the workflow starts. Use for initialization and initial output.
    async fn start(&mut self) -> Result<()>;

    /// Stops the module.
    async fn stop(&mut self) -> Result<()>;

    /// Called once the modules started along with this one are all up.
    async fn patch_started(&mut self) -> Result<()>;

    /// Processes an input message.
    ///
    /// Called when the module receives a value on an input port.
    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()>;

    /// Typed execution input. Legacy modules must explicitly opt in.
    #[cfg(feature = "structured-execution")]
    async fn process_stream(
        &mut self,
        _ctx: ModuleContext,
        _port: String,
        _input: crate::StreamInput,
    ) -> Result<()> {
        Err(Error::ExecutionContract(
            "module does not support typed streams".into(),
        ))
    }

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
    /// Resources belonging to this module's current run. Renewed on restart.
    #[cfg(feature = "structured-execution")]
    pub scope: crate::ModuleScope,
    /// The ModularAgent instance.
    pub ma: ModularAgent,

    /// The unique identifier for this module.
    pub id: String,

    /// The specification of the module (definition, config, etc.).
    pub spec: ModuleSpec,

    /// The patch identifier for the module.
    /// Empty string when the module does not belong to any patch.
    pub patch_id: String,

    /// The instance the module is a copy for, if it is one.
    pub instance: Option<InstanceId>,

    /// The frame that instance is one of.
    pub instance_frame: Option<String>,

    /// The current lifecycle status of the module.
    pub status: ModuleStatus,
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
            #[cfg(feature = "structured-execution")]
            scope: crate::ModuleScope::default(),
            ma,
            id,
            spec,
            patch_id: String::new(),
            instance: None,
            instance_frame: None,
            status: ModuleStatus::Init,
        }
    }
}

#[cfg(feature = "structured-execution")]
impl Drop for ModuleData {
    fn drop(&mut self) {
        self.scope.cancel();
    }
}

/// Trait for types that contain `ModuleData`.
///
/// Required by `AsModule`. Usually implemented automatically via `#[modular_agent]` macro.
pub trait HasModuleData {
    fn data(&self) -> &ModuleData;

    fn mut_data(&mut self) -> &mut ModuleData;

    /// The [`Saved`](crate::Saved) and [`SavedJournal`](crate::SavedJournal)
    /// fields of the module, by field name.
    /// `#[modular_agent]` lists them; a hand-written implementation has
    /// none unless it does the same.
    #[doc(hidden)]
    fn saved_fields(&mut self) -> Vec<(&'static str, &mut dyn SavedSlot)> {
        Vec::new()
    }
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
/// What a module emits to close an aborted flow — the final message that
/// replaces a dangling partial in history, the results that answer pending
/// tool calls — has to reach the end of the graph all the same. Emit it with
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

    /// Whether the default stream adapter may call this module's Value handler.
    /// Stateful or deferred handlers must opt out even when their stream feature is off.
    fn allows_stream_adapter(&self) -> bool {
        true
    }

    /// Processes stream items using `process` and forwards endings to every
    /// output, including branches that emitted no items. Outputs must complete
    /// before `process` returns. Override for aggregation or deferred work.
    #[cfg(feature = "structured-execution")]
    async fn process_stream(
        &mut self,
        mut ctx: ModuleContext,
        port: String,
        input: crate::StreamInput,
    ) -> Result<()> {
        if !self.allows_stream_adapter() {
            return Err(Error::ExecutionContract(
                "module requires dedicated stream support".into(),
            ));
        }
        let data = self.data();
        let outputs = data.spec.outputs.clone().unwrap_or_default();
        let adapter = data
            .ma
            .stream_adapter(&ctx, &data.id, &port, input.stream_id, &outputs)
            .await?;
        match input.notification {
            crate::StreamNotification::Item(value) => {
                let callback = crate::managed_stream::StreamCallbackGuard::new(adapter);
                ctx.stream_output = Some(callback.0.clone());
                <Self as AsModule>::process(self, ctx, port, value).await
            }
            crate::StreamNotification::End(end) => {
                for (_, stream) in &adapter.outputs {
                    stream.finish(end.clone()).await?;
                }
                // stream_adapter above fails for a context without an execution.
                crate::managed_stream::adapter_key(&data.id, &port, input.stream_id)
                    .take(ctx.execution().unwrap())?;
                Ok(())
            }
        }
    }
}

/// Records a lifecycle transition and announces it, so hosts can mirror the
/// status without locking the module.
fn set_status<T: AsModule>(module: &mut T, status: ModuleStatus) {
    module.mut_data().status = status;
    module
        .ma()
        .emit_module_status_changed(module.id().to_string(), status);
}

/// Tells core what the module's spec is now. Every function that edits the
/// spec ends here, whether the edit succeeded or not (a failed one may have
/// been merged in part): instances are copied from what core has on record,
/// since the module itself is locked for as long as it processes a value.
fn record_spec<T: AsModule>(module: &T) {
    module
        .ma()
        .record_module_spec(module.id(), &module.data().spec);
}

/// Where the module's saved values go, for [`ModularAgent::load_saved`] and
/// [`ModularAgent::flush_saved`]. Owned, because the fields borrow the module.
fn saved_place<T: AsModule>(module: &T) -> (ModularAgent, String, String, Option<InstanceId>) {
    let data = module.data();
    (
        data.ma.clone(),
        data.patch_id.clone(),
        data.spec.node_id.clone(),
        data.instance.clone(),
    )
}

fn load_saved<T: AsModule>(module: &mut T) -> Result<()> {
    if module.saved_fields().is_empty() {
        return Ok(());
    }
    let (ma, patch_id, node_id, instance) = saved_place(module);
    ma.load_saved(
        &patch_id,
        &node_id,
        instance.as_ref(),
        module.saved_fields(),
    )
}

/// Writes the saved fields that changed during the call into the module that
/// just returned. A failure is reported and does not fail that call: the
/// field stays set and is written after the next one.
fn flush_saved<T: AsModule>(module: &mut T) {
    if !module
        .saved_fields()
        .iter()
        .any(|(_, slot)| slot.is_dirty())
    {
        return;
    }
    let (ma, patch_id, node_id, instance) = saved_place(module);
    if let Err(e) = ma.flush_saved(
        &patch_id,
        &node_id,
        instance.as_ref(),
        module.saved_fields(),
    ) {
        log::error!("Failed to save values of module {}: {}", module.id(), e);
        ma.emit_module_error(module.id().to_string(), e.to_string());
    }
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
        let updated = self.mut_data().spec.update(value).and_then(|()| {
            // A config patch must reach the module the same way
            // `set_configs` delivers one: modules that derive ports or
            // further configs from their config values only rebuild them in
            // `configs_changed`.
            if value
                .as_object()
                .is_some_and(|map| map.contains_key("configs"))
            {
                self.configs_changed()?;
            }
            Ok(())
        });
        flush_saved(self);
        record_spec(self);
        updated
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

    fn set_config(&mut self, key: String, value: Value) -> Result<()> {
        if let Some(configs) = &mut self.mut_data().spec.configs {
            configs.set(key, value);
            let changed = self.configs_changed();
            flush_saved(self);
            record_spec(self);
            changed?;
        }
        Ok(())
    }

    fn set_configs(&mut self, configs: ModuleConfigs) -> Result<()> {
        // Merge instead of replacing, for the same reason `ModuleSpec::update`
        // merges config patches: a partial update must not drop untouched
        // keys, or values a module only emitted (never persisted) would be
        // clobbered and dynamic configs rebuilt from defaults.
        let data = self.mut_data();
        match data.spec.configs.as_mut() {
            Some(existing) => {
                for (key, value) in configs {
                    existing.set(key, value);
                }
            }
            None => data.spec.configs = Some(configs),
        }
        let changed = self.configs_changed();
        flush_saved(self);
        record_spec(self);
        changed
    }

    fn patch_id(&self) -> &str {
        &self.data().patch_id
    }

    fn set_patch_id(&mut self, patch_id: String) {
        self.mut_data().patch_id = patch_id;
    }

    fn instance(&self) -> Option<&InstanceId> {
        self.data().instance.as_ref()
    }

    fn instance_frame(&self) -> Option<&str> {
        self.data().instance_frame.as_deref()
    }

    fn set_instance(&mut self, frame_id: String, instance: InstanceId) {
        self.mut_data().instance_frame = Some(frame_id);
        self.mut_data().instance = Some(instance);
    }

    async fn start(&mut self) -> Result<()> {
        set_status(self, ModuleStatus::Start);
        #[cfg(feature = "structured-execution")]
        if self.data().scope.is_closed() {
            self.mut_data().scope = crate::ModuleScope::default();
        }

        // A saved value that cannot be read fails the start like an error
        // from start() itself, which is then not called.
        let started = match load_saved(self) {
            Ok(()) => <T as AsModule>::start(self).await,
            Err(e) => Err(e),
        };
        if let Err(e) = started {
            #[cfg(feature = "structured-execution")]
            self.data().scope.close().await;
            // A failed start leaves no running module behind; report it as
            // never started so stop_module skips stop() and configs are
            // written directly.
            set_status(self, ModuleStatus::Init);
            self.ma()
                .emit_module_error(self.id().to_string(), e.to_string());
            return Err(e);
        }
        flush_saved(self);

        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        set_status(self, ModuleStatus::Stop);
        #[cfg(feature = "structured-execution")]
        self.data().scope.close().await;
        let stopped = <T as AsModule>::stop(self).await;
        flush_saved(self);
        stopped?;
        set_status(self, ModuleStatus::Init);
        Ok(())
    }

    async fn patch_started(&mut self) -> Result<()> {
        let started = <T as AsModule>::patch_started(self).await;
        flush_saved(self);
        if let Err(e) = started {
            self.ma()
                .emit_module_error(self.id().to_string(), e.to_string());
            return Err(e);
        }
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        let processed = <T as AsModule>::process(self, ctx.clone(), port, value).await;
        flush_saved(self);
        if let Err(e) = processed {
            self.ma()
                .emit_module_error(self.id().to_string(), e.to_string());
            self.ma()
                .send_module_out(
                    self.id().to_string(),
                    ctx,
                    "err".to_string(),
                    Value::Error(Arc::new(e.clone())),
                )
                .await
                .unwrap_or_else(|e| {
                    log::error!("Failed to send error message for {}: {}", self.id(), e);
                });
            return Err(e);
        }
        Ok(())
    }

    #[cfg(feature = "structured-execution")]
    async fn process_stream(
        &mut self,
        ctx: ModuleContext,
        port: String,
        input: crate::StreamInput,
    ) -> Result<()> {
        let result = <T as AsModule>::process_stream(self, ctx, port, input).await;
        flush_saved(self);
        if let Err(error) = &result {
            self.ma()
                .emit_module_error(self.id().to_string(), error.to_string());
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
