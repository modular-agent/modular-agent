use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde_json::Value as JsonValue;
use tokio::sync::{Mutex as AsyncMutex, broadcast, broadcast::error::RecvError, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument;

use crate::FnvIndexMap;
use crate::channel::{ChannelCell, ChannelKey};
use crate::config::{ModuleConfigs, ModuleConfigsMap};
use crate::context::ModuleContext;
use crate::definition::{ModuleConfigSpecs, ModuleDefinition, ModuleDefinitions};
use crate::edge::{DEFAULT_EDGE_CAPACITY, EdgePolicy, EdgeQueue, Inlet};
use crate::error::{Error, Result};
use crate::id::{assign_node_id, new_id, new_node_id, update_ids};
use crate::instance::{InstanceKey, Instances};
use crate::message;
use crate::module::{Module, ModuleLogLevel, ModuleMessage, ModuleStatus, module_new};
use crate::patch::{Patch, PatchInfo};
use crate::registry;
use crate::resource::Resources;
use crate::saved::{InMemorySavedStore, SavedStore};
use crate::spec::{
    ConnectionSpec, FrameSpec, ModuleSpec, PatchSpec, check_frame_tree, check_membership,
};
use crate::trace::{TARGET, ValuePreview, process_span};
use crate::value::Value;

/// How long a producer waits for room on a connection before the wait is
/// reported as [`ModularAgentEvent::DeliveryStalled`].
const DEFAULT_STALL_THRESHOLD: Duration = Duration::from_secs(5);
const QUEUE_DEPTH_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const EVENT_CHANNEL_CAPACITY: usize = 256;

/// How long `shutdown` waits for the resources it closes, on top of its own
/// timeout: a server process that does not exit must not keep the host from
/// exiting.
const RESOURCE_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Registry size at which dead context-token entries are pruned. Entries are
/// `Weak` and die with their flow (contexts hold the only strong references).
/// The registry may exceed this threshold when more flows are genuinely live:
/// live entries must remain tracked so every flow stays abortable.
const CONTEXT_TOKEN_PRUNE_THRESHOLD: usize = 1024;

/// Distinguishes which module-loop incarnation owns the `module_tokens` slot,
/// so a draining old loop cannot clobber the token installed for a restarted
/// module's new loop (tokens themselves have no identity to compare).
static MODULE_TOKEN_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Shared, lockable handle to a running module instance.
pub type SharedModule = Arc<AsyncMutex<Box<dyn Module>>>;

#[derive(Clone)]
pub(crate) struct ConnectionTarget {
    pub(crate) target: String,
    pub(crate) source_handle: String,
    pub(crate) target_handle: String,
    /// `None` for a `config:<key>` target: config values travel through the
    /// module's control channel instead of a queue.
    pub(crate) edge: Option<Arc<EdgeQueue>>,
}

impl ConnectionTarget {
    fn is(&self, connection: &ConnectionSpec) -> bool {
        self.target == connection.target
            && self.source_handle == connection.source_handle
            && self.target_handle == connection.target_handle
    }
}

/// The central orchestrator for the modular agent system.
///
/// `ModularAgent` manages module lifecycle, connections, and message routing.
/// It maintains module instances, connection maps, and handles [`ModularAgentEvent`]s.
///
/// # Lifecycle
///
/// 1. [`init()`](Self::init) - Create instance and register module definitions
/// 2. [`ready()`](Self::ready) - Start reporting queue depths
/// 3. Load patches with [`open_patch_from_file()`](Self::open_patch_from_file) or [`add_patch()`](Self::add_patch)
/// 4. [`start_patch()`](Self::start_patch) - Start modules in a patch
/// 5. Interact via [`write_channel()`](Self::write_channel) and [`subscribe()`](Self::subscribe)
/// 6. [`stop_patch()`](Self::stop_patch) - Stop modules
/// 7. [`shutdown()`](Self::shutdown) - Stop remaining patches, wait for the
///    spawned tasks to finish, and release external resources ([`quit()`](Self::quit)
///    is the lightweight variant for tests and simple programs)
///
/// Restarting with [`ready()`](Self::ready) after `shutdown()` is not supported;
/// create a new instance instead.
///
/// # Example
///
#[cfg_attr(feature = "file", doc = "```rust,no_run")]
#[cfg_attr(not(feature = "file"), doc = "```rust,no_run,ignore")]
/// use modular_agent_core::{ChannelKey, ModularAgent, ModuleContext, Value};
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     // Initialize and start
///     let ma = ModularAgent::init()?;
///     ma.ready().await?;
///
///     // Load a patch
///     let patch_id = ma.open_patch_from_file("my_patch.json", None).await?;
///     ma.start_patch(&patch_id).await?;
///
///     // Write to the channel an External In module listens to
///     ma.write_channel(&ChannelKey::global("input"), ModuleContext::new(), Value::string("hello"))
///         .await;
///
///     // Cleanup
///     ma.shutdown(std::time::Duration::from_secs(5)).await?;
///     Ok(())
/// }
/// ```
#[derive(Clone)]
pub struct ModularAgent {
    #[cfg(feature = "structured-execution")]
    pub(crate) executions: Arc<crate::execution::Executions>,
    #[cfg(feature = "structured-execution")]
    pub(crate) stream_outputs: Arc<crate::managed_stream::StreamOutputs>,
    // module id -> module
    pub(crate) modules: Arc<Mutex<FnvIndexMap<String, SharedModule>>>,

    // module id -> control channel of its running loop (configs and stop)
    pub(crate) module_txs: Arc<Mutex<FnvIndexMap<String, mpsc::UnboundedSender<ModuleMessage>>>>,

    /// module id -> the queues of its incoming connections.
    ///
    /// Lock order: `connections` and `module_txs` may be held while taking
    /// this lock, never the reverse.
    pub(crate) inlets: Arc<Mutex<FnvIndexMap<String, Arc<Inlet>>>>,

    /// channel -> its current value and subscribers.
    ///
    /// Never held together with `inlets`.
    pub(crate) channels: Arc<Mutex<FnvIndexMap<ChannelKey, ChannelCell>>>,

    // source module id -> [connection targets]
    pub(crate) connections: Arc<Mutex<FnvIndexMap<String, Vec<ConnectionTarget>>>>,

    // module def name -> module definition
    pub(crate) defs: Arc<Mutex<ModuleDefinitions>>,

    // patches (patch id -> patch)
    pub(crate) patches: Arc<Mutex<FnvIndexMap<String, Arc<AsyncMutex<Patch>>>>>,

    /// name -> patch id: the single source of truth for patch name lookup
    /// and uniqueness. Mutated only by `add_patch_raw`, `rename_patch`,
    /// and `remove_patch`.
    ///
    /// Lock order: never acquire `patches` or a patch's async mutex while
    /// holding this lock.
    pub(crate) patch_names: Arc<Mutex<FnvIndexMap<String, String>>>,

    // module def name -> config
    pub(crate) global_configs_map: Arc<Mutex<FnvIndexMap<String, ModuleConfigs>>>,

    // patch id -> parent cancellation token for the patch's modules
    pub(crate) patch_tokens: Arc<Mutex<FnvIndexMap<String, CancellationToken>>>,

    // module id -> (loop generation, current cancellation token of that loop)
    pub(crate) module_tokens: Arc<Mutex<FnvIndexMap<String, (u64, CancellationToken)>>>,

    /// module id -> last status assigned by the module lifecycle wrappers.
    ///
    /// A mirror for hosts: the authoritative status lives in `ModuleData`
    /// behind the module's async mutex, which `process()` holds for its
    /// whole duration, so a UI cannot poll it without stalling on a busy
    /// module.
    pub(crate) module_statuses: Arc<Mutex<FnvIndexMap<String, ModuleStatus>>>,

    // context id -> cancellation token (weak: dies with the flow's contexts)
    pub(crate) context_tokens: Arc<Mutex<FnvIndexMap<usize, Weak<CancellationToken>>>>,

    /// The instances of the patches, and what delivery needs to know about
    /// every module without locking it.
    pub(crate) instances: Arc<Instances>,

    /// Where the `Saved` fields of modules are kept.
    ///
    /// The lock also orders writes against renames: reading or writing a
    /// value holds it shared from the lookup of the patch's name until the
    /// store returns, and a rename holds it exclusively while it changes the
    /// name and moves the values. Take it before `patch_names`.
    pub(crate) saved_store: Arc<RwLock<Arc<dyn SavedStore>>>,

    /// The clients, connections and devices modules share by key.
    pub(crate) resources: Arc<Resources>,

    // capacity of a connection that sets none and whose target port declares none
    pub(crate) edge_capacity: Arc<AtomicUsize>,

    // DeliveryStalled threshold, in milliseconds
    pub(crate) stall_threshold: Arc<AtomicU64>,

    // stops the queue depth sampler started by `ready`
    pub(crate) depth_sampler: Arc<Mutex<Option<CancellationToken>>>,

    // observers
    pub(crate) observers: broadcast::Sender<EventEnvelope>,

    /// Tracks the module loops, the depth sampler and event forwarders so
    /// `shutdown` can wait for them.
    pub(crate) tasks: TaskTracker,

    /// Cancelled by `shutdown`; event forwarders watch a child of it.
    pub(crate) shutdown_token: CancellationToken,

    /// Origin tag stamped onto the [`EventEnvelope`] of every event emitted
    /// through this handle. Carried per clone (not shared) so tagged entry
    /// points can coexist with the untagged handles produced by `base()`.
    pub(crate) origin: Option<Arc<str>>,
}

impl Default for ModularAgent {
    fn default() -> Self {
        Self::new()
    }
}

impl ModularAgent {
    /// Create a new `ModularAgent` instance without registering modules.
    ///
    /// For most use cases, prefer [`init()`](Self::init) which also registers
    /// all module definitions from the inventory.
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            modules: Default::default(),
            module_txs: Default::default(),
            inlets: Default::default(),
            channels: Default::default(),
            connections: Default::default(),
            defs: Default::default(),
            patches: Default::default(),
            patch_names: Default::default(),
            global_configs_map: Default::default(),
            patch_tokens: Default::default(),
            module_tokens: Default::default(),
            module_statuses: Default::default(),
            context_tokens: Default::default(),
            #[cfg(feature = "structured-execution")]
            executions: Default::default(),
            #[cfg(feature = "structured-execution")]
            stream_outputs: Default::default(),
            instances: Default::default(),
            saved_store: Arc::new(RwLock::new(Arc::new(InMemorySavedStore::new()))),
            resources: Default::default(),
            edge_capacity: Arc::new(AtomicUsize::new(DEFAULT_EDGE_CAPACITY)),
            stall_threshold: Arc::new(AtomicU64::new(DEFAULT_STALL_THRESHOLD.as_millis() as u64)),
            depth_sampler: Default::default(),
            observers: tx,
            tasks: TaskTracker::new(),
            shutdown_token: CancellationToken::new(),
            origin: None,
        }
    }

    /// Returns a clone of this handle that stamps `origin` onto the
    /// [`EventEnvelope`] of every event emitted through it.
    ///
    /// Use this to attribute changes made through a specific entry point
    /// (e.g. a host UI or an external editing server) so subscribers can
    /// distinguish them from runtime-originated events, which carry `None`.
    pub fn with_origin(&self, origin: impl Into<Arc<str>>) -> Self {
        Self {
            origin: Some(origin.into()),
            ..self.clone()
        }
    }

    /// Returns a clone of this handle with no origin tag.
    ///
    /// Invariant: every handle stored beyond the current call (module data,
    /// spawned loops) must be created through this method. Otherwise runtime
    /// events emitted later would be attributed to whichever tagged entry
    /// point happened to create the module or loop.
    pub(crate) fn base(&self) -> Self {
        Self {
            origin: None,
            ..self.clone()
        }
    }

    /// Sets the queue capacity of connections that set none and whose target
    /// port declares none (default: [`DEFAULT_EDGE_CAPACITY`]). Applies to
    /// connections added afterwards.
    pub fn set_edge_capacity(&self, capacity: usize) {
        self.edge_capacity.store(capacity, Ordering::Relaxed);
    }

    /// Sets how long a producer waits for room on a connection before
    /// [`ModularAgentEvent::DeliveryStalled`] is emitted (default: 5 seconds).
    pub fn set_stall_threshold(&self, threshold: Duration) {
        self.stall_threshold
            .store(threshold.as_millis() as u64, Ordering::Relaxed);
    }

    pub(crate) fn stall_threshold(&self) -> Duration {
        Duration::from_millis(self.stall_threshold.load(Ordering::Relaxed))
    }

    /// Initialize a new `ModularAgent` instance.
    ///
    /// This creates a new `ModularAgent` and registers all available module definitions
    /// from the inventory. Call [`ready`](Self::ready) after this.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use modular_agent_core::ModularAgent;
    ///
    /// let ma = ModularAgent::init().unwrap();
    /// ```
    pub fn init() -> Result<Self> {
        let ma = Self::new();
        ma.register_modules();
        Ok(ma)
    }

    fn register_modules(&self) {
        registry::register_inventory_modules(self);
    }

    /// Start the background task that reports queue depths.
    ///
    /// Call this after [`init`](Self::init), before loading patches. Values
    /// are delivered by the modules that emit them, so there is no central
    /// loop to start; without this call only
    /// [`ModularAgentEvent::QueueDepths`] is missing.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use modular_agent_core::ModularAgent;
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let ma = ModularAgent::init().unwrap();
    ///     ma.ready().await.unwrap();
    /// }
    /// ```
    pub async fn ready(&self) -> Result<()> {
        let token = self.shutdown_token.child_token();
        {
            let mut sampler = self.depth_sampler.lock();
            if sampler.is_some() {
                return Ok(());
            }
            *sampler = Some(token.clone());
        }

        // base(): the sampler outlives this call, so its events must not be
        // attributed to the caller of ready().
        let ma = self.base();
        self.tasks.spawn(async move {
            let mut interval = tokio::time::interval(QUEUE_DEPTH_SAMPLE_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = interval.tick() => ma.report_queue_depths(),
                }
            }
        });
        Ok(())
    }

    /// Stop the queue depth sampler without waiting for anything.
    ///
    /// Intended for tests and simple programs. Call [`stop_patch`](Self::stop_patch)
    /// for each running patch before calling this method.
    ///
    /// This neither waits for spawned tasks to finish nor closes the resources modules
    /// share, such as MCP server child processes. Production code should call
    /// [`shutdown`](Self::shutdown) instead.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use modular_agent_core::ModularAgent;
    /// # async fn example(ma: ModularAgent, patch_id: &str) {
    /// // Stop all patches first
    /// ma.stop_patch(patch_id).await.unwrap();
    /// // Then quit
    /// ma.quit();
    /// # }
    /// ```
    pub fn quit(&self) {
        if let Some(token) = self.depth_sampler.lock().take() {
            token.cancel();
        }
    }

    /// Gracefully shut down the `ModularAgent` and release external resources.
    ///
    /// Within `timeout`, this stops every running patch (calling each module's
    /// [`stop()`](crate::AsModule::stop)), stops the queue depth sampler, cancels
    /// event forwarders created by [`subscribe_to_event`](Self::subscribe_to_event),
    /// and waits for all of those tasks to finish. Afterwards, whether or not the
    /// timeout elapsed, the resources of [`resource`](Self::resource) that nobody
    /// uses are closed, so that MCP server child processes do not leak; one still
    /// in use closes when its users let go.
    ///
    /// Returns [`Error::ShutdownTimeout`] when the tasks did not finish in time.
    /// Events already forwarded to a `subscribe_to_event` receiver remain readable
    /// with `try_recv` after shutdown.
    ///
    /// Works even if [`ready`](Self::ready) was never called. Restarting with
    /// `ready()` afterwards is not supported; create a new instance instead.
    /// Do not start patches concurrently with shutdown: tasks spawned after the
    /// wait completes are not waited for.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use modular_agent_core::ModularAgent;
    /// # use std::time::Duration;
    /// # async fn example(ma: ModularAgent) {
    /// ma.shutdown(Duration::from_secs(5)).await.unwrap();
    /// # }
    /// ```
    pub async fn shutdown(&self, timeout: Duration) -> Result<()> {
        let result = tokio::time::timeout(timeout, async {
            let patch_ids: Vec<String> = self.patches.lock().keys().cloned().collect();
            for id in patch_ids {
                let running = match self.get_patch(&id) {
                    Some(patch) => patch.lock().await.running(),
                    None => false,
                };
                if running && let Err(e) = self.stop_patch(&id).await {
                    log::error!("Failed to stop patch {} during shutdown: {}", id, e);
                }
            }
            self.quit();
            self.shutdown_token.cancel();
            self.tasks.close();
            self.tasks.wait().await;
        })
        .await;

        // Runs even after a timeout: leaked MCP child processes are worse than
        // a late return.
        self.resources.close_all(RESOURCE_CLOSE_TIMEOUT).await;

        result.map_err(|_| Error::ShutdownTimeout(timeout))
    }

    // Patch management

    /// Create a new empty patch.
    ///
    /// Returns the id of the new patch. The patch is created with default settings
    /// and contains no modules or connections initially.
    pub fn new_patch(&self) -> Result<String> {
        let spec = PatchSpec::default();
        let id = self.add_patch(spec)?;
        Ok(id)
    }

    /// Create a new empty patch with the given name.
    ///
    /// Returns the id of the new patch.
    pub fn new_patch_with_name(&self, name: String) -> Result<String> {
        let spec = PatchSpec::default();
        let id = self.add_patch_with_name(spec, name)?;
        Ok(id)
    }

    /// Get a patch by id.
    ///
    /// Returns `None` if no patch exists with the given id.
    pub fn get_patch(&self, id: &str) -> Option<Arc<AsyncMutex<Patch>>> {
        let patches = self.patches.lock();
        patches.get(id).cloned()
    }

    /// Find the id of a live patch by its name.
    ///
    /// Returns `None` when no patch with the given name is loaded.
    pub fn find_patch_id_by_name(&self, name: &str) -> Option<String> {
        let names = self.patch_names.lock();
        names.get(name).cloned()
    }

    /// Add a new patch with the given spec, and returns the id of the new patch.
    ///
    /// The ids of the given spec, including modules and connections, are changed to new unique ids.
    /// This allows the same spec to be added multiple times without id conflicts.
    pub fn add_patch(&self, spec: PatchSpec) -> Result<String> {
        self.add_patch_raw(spec, None)
    }

    /// Add a new patch with the given name and spec, and returns the id of the new patch.
    ///
    /// The ids of the given spec, including modules and connections, are changed to new unique ids.
    pub fn add_patch_with_name(&self, spec: PatchSpec, name: String) -> Result<String> {
        self.add_patch_raw(spec, Some(name))
    }

    fn add_patch_raw(&self, spec: PatchSpec, name: Option<String>) -> Result<String> {
        // Unlike a connection to a missing module, which is dropped, a frame
        // that cannot be kept fails the patch: without it the modules would
        // run as one where the patch says one per instance.
        spec.check_frames(|def_name| self.is_shared_type(def_name))?;

        let (mut patch, dropped) = Patch::from_spec(spec);
        if let Some(name) = &name {
            patch.set_name(name.clone());
        }
        let id = patch.id().to_string();

        for (connection, missing) in &dropped {
            log::warn!(
                "Patch {}: dropped connection {}.{} -> {}.{}: no module \"{}\"",
                name.as_deref().unwrap_or(&id),
                connection.source,
                connection.source_handle,
                connection.target,
                connection.target_handle,
                missing
            );
        }

        // Reserve the name first so a duplicate fails before any modules are
        // created; the reservation is rolled back if a later step fails.
        if let Some(name) = &name {
            let mut names = self.patch_names.lock();
            if names.contains_key(name) {
                return Err(Error::PatchNameExists(name.clone()));
            }
            names.insert(name.clone(), id.clone());
        }

        for frame in &patch.spec().frames {
            self.record_frame(&id, frame);
        }

        // add modules
        for module in &patch.spec().modules {
            if let Err(e) = self.add_module_internal(id.clone(), module.clone(), None) {
                log::error!("Failed to add_module {}: {}", module.id, e);
            }
        }

        // add connections
        for connection in &patch.spec().connections {
            self.add_connection_internal(connection.clone(), patch.spec())
                .unwrap_or_else(|e| {
                    log::error!("Failed to add_connection {}: {}", connection.source, e);
                });
        }

        // add the given patch into patches
        let inserted = {
            let mut patches = self.patches.lock();
            if patches.contains_key(&id) {
                false
            } else {
                patches.insert(id.clone(), Arc::new(AsyncMutex::new(patch)));
                true
            }
        };
        if !inserted {
            if let Some(name) = &name {
                self.patch_names.lock().swap_remove(name);
            }
            return Err(Error::DuplicateId(id));
        }

        self.emit_patch_added(id.clone(), name);

        Ok(id)
    }

    /// Rename a patch by id.
    ///
    /// Fails with [`Error::PatchNameExists`] when another patch
    /// already uses `new_name`. Renaming a patch to its current name is a
    /// no-op and succeeds. The values the patch's modules have saved move
    /// to the new name. Emits [`ModularAgentEvent::PatchRenamed`].
    pub async fn rename_patch(&self, id: &str, new_name: String) -> Result<()> {
        let patch = self
            .get_patch(id)
            .ok_or_else(|| Error::PatchNotFound(id.to_string()))?;

        {
            // Held until the saved values have moved: a module writing one
            // meanwhile would look up either name and miss the move. In a
            // block, because the guard cannot be held across the await below.
            let saved_store = self.saved_store.write();

            let previous = {
                let mut names = self.patch_names.lock();
                if let Some(owner) = names.get(&new_name)
                    && owner != id
                {
                    return Err(Error::PatchNameExists(new_name));
                }
                let previous = names
                    .iter()
                    .find(|(_, owner)| owner.as_str() == id)
                    .map(|(name, _)| name.clone());
                // Remove by id so a previously unnamed patch gaining its first
                // name is handled too.
                names.retain(|_, v| v != id);
                names.insert(new_name.clone(), id.to_string());
                previous
            };

            // Re-check liveness after reserving the name: a concurrent
            // remove_patch may have completed (including its name-index
            // cleanup) between get_patch above and the insert, which would
            // leave the new entry pointing at a dead id forever. The lock-order
            // rule (never take `patches` while holding `patch_names`) forces
            // this check to come after the insert; either remove_patch's
            // cleanup runs after our insert and clears it, or we observe the id
            // gone here and roll the reservation back.
            if !self.patches.lock().contains_key(id) {
                let mut names = self.patch_names.lock();
                if names.get(&new_name).is_some_and(|owner| owner == id) {
                    names.swap_remove(&new_name);
                }
                return Err(Error::PatchNotFound(id.to_string()));
            }

            if let Some(previous) = previous
                && let Err(e) = saved_store.rename_patch(&previous, &new_name)
            {
                let mut names = self.patch_names.lock();
                names.swap_remove(&new_name);
                names.insert(previous, id.to_string());
                return Err(e);
            }
        }

        let old_name = {
            let mut patch = patch.lock().await;
            let old_name = patch.name().map(str::to_string);
            patch.set_name(new_name.clone());
            old_name
        };
        self.emit_patch_renamed(id.to_string(), old_name, new_name);
        Ok(())
    }

    /// Remove a patch by id.
    ///
    /// Stops the patch if running, then removes all associated modules and connections.
    /// Emits [`ModularAgentEvent::PatchRemoved`] after teardown.
    pub async fn remove_patch(&self, id: &str) -> Result<()> {
        let patch = self
            .get_patch(id)
            .ok_or_else(|| Error::PatchNotFound(id.to_string()))?;

        let mut patch = patch.lock().await;
        let name = patch.name().map(str::to_string);
        patch.stop(self).await.unwrap_or_else(|e| {
            log::error!("Failed to stop patch {}: {}", id, e);
        });

        // Remove all modules and connections associated with the patch
        for module in &patch.spec().modules {
            self.remove_module_internal(&module.id)
                .await
                .unwrap_or_else(|e| {
                    log::error!("Failed to remove_module {}: {}", module.id, e);
                });
        }
        for connection in &patch.spec().connections {
            self.remove_connection_internal(connection);
        }

        // Drop the patch lock before modifying the patches map
        drop(patch);

        // Remove the patch entry from the map
        {
            let mut patches = self.patches.lock();
            patches.swap_remove(id);
        }
        self.patch_names.lock().retain(|_, v| v != id);
        self.remove_patch_token(id);
        self.remove_patch_channels(id);
        self.forget_patch_instances(id);
        if let Some(name) = &name {
            self.saved_store.read().patch_closed(name);
        }

        self.emit_patch_removed(id.to_string(), name);

        Ok(())
    }

    /// Start a patch by id.
    ///
    /// This starts all modules in the patch, enabling message flow between them.
    /// Each module's [`start()`](crate::AsModule::start) method is called.
    ///
    /// Emits [`ModularAgentEvent::PatchStarted`] when the patch was not
    /// already running.
    pub async fn start_patch(&self, id: &str) -> Result<()> {
        let patch = self
            .get_patch(id)
            .ok_or_else(|| Error::PatchNotFound(id.to_string()))?;
        // Emit outside the patch lock so observers cannot deadlock against it.
        let started = {
            let mut patch = patch.lock().await;
            let was_running = patch.running();
            patch.start(self).await?;
            !was_running && patch.running()
        };
        if started {
            self.emit_patch_started(id.to_string());
        }

        Ok(())
    }

    /// Stop a patch by id.
    ///
    /// This stops all modules in the patch, terminating message processing.
    /// Each module's [`stop()`](crate::AsModule::stop) method is called.
    ///
    /// Emits [`ModularAgentEvent::PatchStopped`] when the patch was running.
    pub async fn stop_patch(&self, id: &str) -> Result<()> {
        let patch = self
            .get_patch(id)
            .ok_or_else(|| Error::PatchNotFound(id.to_string()))?;
        let stopped = {
            let mut patch = patch.lock().await;
            let was_running = patch.running();
            patch.stop(self).await?;
            was_running && !patch.running()
        };
        if stopped {
            self.emit_patch_stopped(id.to_string());
        }

        Ok(())
    }

    /// Open a patch from a JSON file.
    ///
    /// Reads the file, parses the JSON as a [`PatchSpec`], and adds it to the system.
    /// Optionally provide a custom name for the patch.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the JSON patch file
    /// * `name` - Optional custom name for the patch
    #[cfg(feature = "file")]
    pub async fn open_patch_from_file(&self, path: &str, name: Option<String>) -> Result<String> {
        let json_str = std::fs::read_to_string(path).map_err(|e| Error::IoError(e.to_string()))?;
        let spec = PatchSpec::from_json(&json_str)?;
        let id = self.add_patch_raw(spec, name)?;
        Ok(id)
    }

    /// Save a patch to a JSON file.
    ///
    /// Serializes the current patch state (including module configs) to JSON
    /// and writes it to the specified path. Emits
    /// [`ModularAgentEvent::PatchSaved`] when the patch has a name; unnamed
    /// patches have no list entry to refresh, so no event is emitted for them.
    #[cfg(feature = "file")]
    pub async fn save_patch(&self, id: &str, path: &str) -> Result<()> {
        let Some(patch_spec) = self.get_patch_spec(id).await else {
            return Err(Error::PatchNotFound(id.to_string()));
        };
        let json_str = patch_spec.to_json()?;
        std::fs::write(path, json_str).map_err(|e| Error::IoError(e.to_string()))?;
        if let Some(name) = self.get_patch_info(id).await.and_then(|info| info.name) {
            self.emit_patch_saved(id.to_string(), name);
        }
        Ok(())
    }

    // PatchSpec

    /// Get the current patch spec by id.
    pub async fn get_patch_spec(&self, id: &str) -> Option<PatchSpec> {
        let patch = self.get_patch(id)?;
        let mut patch_spec = {
            let patch = patch.lock().await;
            patch.spec().clone()
        };

        // Overlay live module specs onto the stored entries. A module whose
        // definition is not registered in this build has no live instance;
        // keep its stored spec so it survives the editor round-trip and the
        // save that follows (save_patch writes exactly what this returns).
        for module in &mut patch_spec.modules {
            if let Some(spec) = self.live_module_spec(&module.id).await {
                let frame = module.frame.take();
                *module = ModuleSpec { frame, ..spec };
            }
        }

        // No need to change connections

        Some(patch_spec)
    }

    /// Update the patch spec
    pub async fn update_patch_spec(&self, id: &str, value: &JsonValue) -> Result<()> {
        let patch = self
            .get_patch(id)
            .ok_or_else(|| Error::PatchNotFound(id.to_string()))?;
        let mut patch = patch.lock().await;
        patch.update_spec(value)?;
        drop(patch);
        self.emit_patch_structure_changed(id.to_string());
        Ok(())
    }

    // Frames

    fn is_shared_type(&self, def_name: &str) -> bool {
        self.defs.lock().get(def_name).is_some_and(|def| def.shared)
    }

    /// Add a frame to the specified patch, and returns its id.
    ///
    /// A frame without an id gets a new one. Fails with
    /// [`Error::FrameAlreadyExists`] when the patch has a frame with the id,
    /// [`Error::FrameNotFound`] when it has no frame with the parent's, and
    /// [`Error::NestedFrame`] when the frame has a parent at all.
    /// Emits [`ModularAgentEvent::PatchStructureChanged`].
    pub async fn add_frame(&self, patch_id: &str, mut frame: FrameSpec) -> Result<String> {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let mut patch = patch.lock().await;

        let mut frames = patch.spec().frames.clone();
        if frame.id.is_empty() {
            frame.id = new_node_id(&frames.iter().map(|frame| frame.id.clone()).collect());
        }
        let id = frame.id.clone();
        frames.push(frame);
        check_frame_tree(&frames)?;
        if let Some(frame) = frames.last() {
            self.record_frame(patch_id, frame);
        }
        patch.spec_mut().frames = frames;
        drop(patch);

        self.emit_patch_structure_changed(patch_id.to_string());
        Ok(id)
    }

    /// Update the spec of a frame, as [`FrameSpec::update`] does.
    ///
    /// A new `parent` is checked like the one of an added frame
    /// ([`add_frame`](Self::add_frame)), and fails with
    /// [`Error::FrameCycle`] when it would put the frame inside itself.
    /// Nothing is changed when the update fails.
    /// Emits [`ModularAgentEvent::PatchStructureChanged`].
    pub async fn update_frame_spec(
        &self,
        patch_id: &str,
        frame_id: &str,
        value: &JsonValue,
    ) -> Result<()> {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let mut patch = patch.lock().await;

        let mut frames = patch.spec().frames.clone();
        let index = frames
            .iter()
            .position(|frame| frame.id == frame_id)
            .ok_or_else(|| Error::FrameNotFound(frame_id.to_string()))?;
        frames[index].update(value)?;
        check_frame_tree(&frames)?;
        self.record_frame(patch_id, &frames[index]);
        patch.spec_mut().frames = frames;
        drop(patch);

        self.emit_patch_structure_changed(patch_id.to_string());
        Ok(())
    }

    /// Remove a frame from the specified patch.
    ///
    /// The modules and frames directly in it stay in the patch, in the frame
    /// the removed one was in, or in none. Emits
    /// [`ModularAgentEvent::ModuleSpecUpdated`] for each of those modules and
    /// [`ModularAgentEvent::PatchStructureChanged`].
    pub async fn remove_frame(&self, patch_id: &str, frame_id: &str) -> Result<()> {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let mut patch = patch.lock().await;

        let spec = patch.spec_mut();
        let index = spec
            .frames
            .iter()
            .position(|frame| frame.id == frame_id)
            .ok_or_else(|| Error::FrameNotFound(frame_id.to_string()))?;
        let parent = spec.frames.remove(index).parent;
        for frame in &mut spec.frames {
            if frame.parent.as_deref() == Some(frame_id) {
                frame.parent = parent.clone();
            }
        }
        let mut moved = Vec::new();
        for module in &mut spec.modules {
            if module.frame.as_deref() == Some(frame_id) {
                module.frame = parent.clone();
                self.record_module_frame(&module.id, parent.as_deref());
                moved.push(module.id.clone());
            }
        }
        drop(patch);
        self.release_frame(patch_id, frame_id).await;

        let emptied = !moved.is_empty();
        for module_id in moved {
            self.emit_module_spec_updated(module_id);
        }
        if emptied {
            self.emit_patch_graph_changed(patch_id.to_string());
        } else {
            self.emit_patch_structure_changed(patch_id.to_string());
        }
        Ok(())
    }

    /// Put a module of the specified patch into a frame, or with `None`
    /// into no frame.
    ///
    /// Fails with [`Error::FrameNotFound`] when the patch has no such frame,
    /// [`Error::SharedModuleInFrame`] when the module's type is shared, and
    /// [`Error::ModuleNotInPatch`] when the module is not one of the patch's
    /// spec, which a copy made for an instance is not.
    /// Emits [`ModularAgentEvent::ModuleSpecUpdated`] and
    /// [`ModularAgentEvent::PatchStructureChanged`].
    pub async fn set_module_frame(
        &self,
        patch_id: &str,
        module_id: &str,
        frame: Option<String>,
    ) -> Result<()> {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let mut patch = patch.lock().await;

        let spec = patch.spec_mut();
        let module = spec
            .modules
            .iter_mut()
            .find(|module| module.id == module_id)
            .ok_or_else(|| Error::ModuleNotInPatch(module_id.to_string()))?;
        check_membership(
            &spec.frames,
            frame.as_deref(),
            &module.def_name,
            |def_name| self.is_shared_type(def_name),
        )?;
        self.record_module_frame(module_id, frame.as_deref());
        module.frame = frame;
        drop(patch);

        self.emit_module_spec_updated(module_id.to_string());
        self.emit_patch_graph_changed(patch_id.to_string());
        Ok(())
    }

    // PatchInfo

    /// Get info of the patch by id.
    pub async fn get_patch_info(&self, id: &str) -> Option<PatchInfo> {
        let patch = self.get_patch(id)?;
        Some(PatchInfo::from(&*patch.lock().await))
    }

    /// Get infos of all patches.
    pub async fn get_patch_infos(&self) -> Vec<PatchInfo> {
        let patches = {
            let patches = self.patches.lock();
            patches.values().cloned().collect::<Vec<_>>()
        };
        let mut patch_infos = Vec::new();
        for patch in patches {
            let patch_guard = patch.lock().await;
            patch_infos.push(PatchInfo::from(&*patch_guard));
        }
        patch_infos
    }

    /// Returns the lifecycle status of every module in a patch's spec.
    ///
    /// A module with no recorded status (never started, or its definition
    /// is not registered) reports `Init`. Reads the status mirror, so a
    /// module busy in `process()` does not block the call.
    pub async fn get_module_statuses(
        &self,
        patch_id: &str,
    ) -> Result<HashMap<String, ModuleStatus>> {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let module_ids: Vec<String> = {
            let patch = patch.lock().await;
            patch.spec().modules.iter().map(|m| m.id.clone()).collect()
        };
        let statuses = self.module_statuses.lock();
        Ok(module_ids
            .into_iter()
            .map(|id| {
                let status = statuses.get(&id).copied().unwrap_or_default();
                (id, status)
            })
            .collect())
    }

    // Modules

    /// Register a module definition.
    ///
    /// This makes the module type available for use in patches. The definition
    /// includes metadata (title, category), input/output ports, and config specs.
    ///
    /// Note: Modules using `#[modular_agent]` macro are registered automatically via inventory.
    pub fn register_module_definition(&self, def: ModuleDefinition) {
        let def_name = def.name.clone();
        let def_global_configs = def.global_configs.clone();

        let mut defs = self.defs.lock();
        defs.insert(def.name.clone(), def);

        // if there is a global config, set it
        if let Some(def_global_configs) = def_global_configs {
            let mut new_configs = ModuleConfigs::default();
            for (key, config_entry) in def_global_configs.iter() {
                new_configs.set(key.clone(), config_entry.value.clone());
            }
            self.set_global_configs(def_name, new_configs);
        }
    }

    /// Get all registered module definitions.
    ///
    /// Returns a map of definition name to [`ModuleDefinition`].
    pub fn get_module_definitions(&self) -> ModuleDefinitions {
        let defs = self.defs.lock();
        defs.clone()
    }

    /// Get a module definition by name.
    ///
    /// The name is typically in the format `module::path::StructName`.
    pub fn get_module_definition(&self, def_name: &str) -> Option<ModuleDefinition> {
        let defs = self.defs.lock();
        defs.get(def_name).cloned()
    }

    /// Get the config specs of a module definition by name.
    pub fn get_module_config_specs(&self, def_name: &str) -> Option<ModuleConfigSpecs> {
        let defs = self.defs.lock();
        let def = defs.get(def_name)?;
        def.configs.clone()
    }

    /// Get the module spec by id.
    pub async fn get_module_spec(&self, module_id: &str) -> Option<ModuleSpec> {
        let module = {
            let modules = self.modules.lock();
            modules.get(module_id)?.clone()
        };
        let (mut spec, patch_id) = {
            let module = module.lock().await;
            (module.spec().clone(), module.patch_id().to_string())
        };
        if let Some(patch) = self.get_patch(&patch_id) {
            let patch = patch.lock().await;
            let stored = patch.spec().modules.iter().find(|m| m.id == module_id);
            spec.frame = stored.and_then(|stored| stored.frame.clone());
        }
        Some(spec)
    }

    /// The spec the module itself holds, which lacks the frame it is in
    /// ([`add_module_internal`](Self::add_module_internal)).
    async fn live_module_spec(&self, module_id: &str) -> Option<ModuleSpec> {
        let module = {
            let modules = self.modules.lock();
            modules.get(module_id)?.clone()
        };
        let module = module.lock().await;
        Some(module.spec().clone())
    }

    /// Look up the stored patch spec entry of a module by id.
    ///
    /// Unlike [`Self::get_module_spec`] this also finds spec-only modules
    /// (whose definition is not registered in this build), which have no
    /// live instance. For a live module it returns the stored entry, not the
    /// instance spec.
    #[cfg(feature = "mcp-server")]
    pub(crate) async fn find_stored_module_spec(&self, module_id: &str) -> Option<ModuleSpec> {
        let patches = {
            let patches = self.patches.lock();
            patches.values().cloned().collect::<Vec<_>>()
        };
        for patch in patches {
            let patch = patch.lock().await;
            if let Some(module) = patch.spec().modules.iter().find(|a| a.id == module_id) {
                return Some(module.clone());
            }
        }
        None
    }

    /// Update the module spec by id.
    ///
    /// A patch containing `configs` calls the module's
    /// [`AsModule::configs_changed`], so modules that derive ports or further
    /// configs from their config values rebuild them; an error it reports is
    /// propagated, as with [`ModularAgent::set_module_configs`].
    ///
    /// Emits [`ModularAgentEvent::ModuleSpecUpdated`], and additionally
    /// [`ModularAgentEvent::PatchStructureChanged`] when the patch contains
    /// keys other than `configs`. The events are emitted even when an error
    /// is returned: the module may have committed the patch before failing
    /// (`configs_changed` runs after the merge), and a spec change must never
    /// go unannounced to hosts.
    ///
    /// A module with no live instance (its definition is not registered in
    /// this build) is patched in the patch spec that holds it, with the same
    /// events; [`Error::ModuleNotFound`] is returned only when no patch
    /// holds the id either.
    pub async fn update_module_spec(&self, module_id: &str, value: &JsonValue) -> Result<()> {
        let module = {
            let modules = self.modules.lock();
            modules.get(module_id).cloned()
        };
        let Some(module) = module else {
            // No live instance: the module may still exist as a spec-only
            // entry, whose stored spec is the only place a patch can land.
            return self.update_spec_only_module(module_id, value).await;
        };
        let (patch_id, updated) = {
            let mut module = module.lock().await;
            let updated = module.update_spec(value);
            (module.patch_id().to_string(), updated)
        };

        // A failure may have left the patch committed (a module can reject a
        // value in configs_changed after storing it, as Switch does with an
        // unparsable condition), so announce first and propagate after: a
        // spurious refresh is harmless, an unannounced spec change is not.
        self.emit_module_spec_updated(module_id.to_string());

        if changes_what_runs(value) {
            self.emit_patch_graph_changed(patch_id);
        } else if is_structural_spec_patch(value) {
            self.emit_patch_structure_changed(patch_id);
        }
        updated
    }

    /// Patch the stored spec entry of a module that has no live instance.
    ///
    /// A spec-only module (its definition is not registered in this build)
    /// never got instantiated, so the patch spec is the only place its
    /// layout, ports or configs can be recorded. The event contract matches
    /// the live path so hosts cannot tell the two apart.
    async fn update_spec_only_module(&self, module_id: &str, value: &JsonValue) -> Result<()> {
        let Some((patch_id, updated)) = self.patch_stored_module_spec(module_id, value).await
        else {
            return Err(Error::ModuleNotFound(module_id.to_string()));
        };

        // A rejected key can follow keys that were already merged, so a
        // failed patch still has to announce the change.
        self.emit_module_spec_updated(module_id.to_string());
        if changes_what_runs(value) {
            self.emit_patch_graph_changed(patch_id);
        } else if is_structural_spec_patch(value) {
            self.emit_patch_structure_changed(patch_id);
        }
        updated
    }

    /// Applies a patch to a module's stored spec entry, emitting no events.
    ///
    /// Returns the id of the patch that holds the module together with the
    /// patch result, or `None` when no patch spec contains the id. The
    /// patch id is returned even when the patch failed, so callers can
    /// still announce a partially merged change.
    async fn patch_stored_module_spec(
        &self,
        module_id: &str,
        value: &JsonValue,
    ) -> Option<(String, Result<()>)> {
        // Take a snapshot and release the patches lock: a patch's async
        // mutex must never be awaited while the sync map lock is held.
        let patches = {
            let patches = self.patches.lock();
            patches.values().cloned().collect::<Vec<_>>()
        };

        for patch in patches {
            // One patch at a time, so no two patch locks are ever held.
            let mut patch = patch.lock().await;
            match patch.update_module_spec(module_id, value) {
                Ok(false) => continue,
                result => return Some((patch.id().to_string(), result.map(|_| ()))),
            }
        }
        None
    }

    /// Create a new module spec from the given module definition name.
    pub fn new_module_spec(&self, def_name: &str) -> Result<ModuleSpec> {
        let def = self
            .get_module_definition(def_name)
            .ok_or_else(|| Error::ModuleDefinitionNotFound(def_name.to_string()))?;
        Ok(def.to_spec())
    }

    /// Returns the spec a module built from `spec` ends up with, without adding
    /// the module anywhere.
    ///
    /// The definition replaces the ports and drops the configs it does not
    /// declare, and a module with numbered ports or configs then generates its
    /// own, so this is the only way to know what a stored spec amounts to.
    pub fn resolve_module_spec(&self, spec: ModuleSpec) -> Result<ModuleSpec> {
        let id = spec.id.clone();
        let module = module_new(self.base(), id, spec)?;
        Ok(module.spec().clone())
    }

    /// Add a module to the specified patch.
    ///
    /// Creates a new module instance from the given spec and adds it to the patch.
    /// Returns the id of the newly created module. The module is not started automatically;
    /// call [`start_patch`](Self::start_patch) or [`start_module`](Self::start_module) to start it.
    /// A spec with a `frame` is checked as [`set_module_frame`](Self::set_module_frame) checks it.
    pub async fn add_module(&self, patch_id: String, mut spec: ModuleSpec) -> Result<String> {
        let patch = self
            .get_patch(&patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;

        let id = new_id();
        spec.id = id.clone();

        // Held from choosing the node id until the module is in the patch,
        // so two concurrent adds cannot pick the same one.
        let mut patch = patch.lock().await;
        check_membership(
            &patch.spec().frames,
            spec.frame.as_deref(),
            &spec.def_name,
            |def_name| self.is_shared_type(def_name),
        )?;
        assign_node_id(&mut spec, &mut patch.node_ids());
        // Register the constructed spec: new() may have generated dynamic
        // configs/ports via update_spec, and the patch must reflect them.
        let constructed = self.add_module_internal(patch_id.clone(), spec, None)?;
        patch.add_module(constructed);
        drop(patch);

        self.emit_patch_graph_changed(patch_id);

        Ok(id)
    }

    /// Builds a module of `patch_id` from `spec` and registers it: as a
    /// module of the patch's spec, or as a copy made for the instance
    /// `instance` selects.
    ///
    /// The module is built without the frame of `spec`, which the returned
    /// spec has again. Which frame a module is in is kept in the patch's
    /// spec alone: the module is locked for as long as it processes a value,
    /// and changing the frames of a patch must not wait for that.
    pub(crate) fn add_module_internal(
        &self,
        patch_id: String,
        mut spec: ModuleSpec,
        instance: Option<&InstanceKey>,
    ) -> Result<ModuleSpec> {
        let mut modules = self.modules.lock();
        if modules.contains_key(&spec.id) {
            return Err(Error::ModuleAlreadyExists(spec.id.to_string()));
        }
        let spec_id = spec.id.clone();
        let frame = spec.frame.take();
        // base(): the module keeps this handle for its lifetime, so runtime
        // events it emits later must not inherit the creator's origin tag.
        let mut module = module_new(self.base(), spec_id.clone(), spec)?;
        if let Some(key) = instance {
            module.set_instance(key.frame_id().to_string(), key.id().clone());
        }
        let mut constructed = module.spec().clone();
        self.record_module(&patch_id, &constructed, frame.as_deref(), instance);
        constructed.frame = frame;
        module.set_patch_id(patch_id);
        modules.insert(spec_id, Arc::new(AsyncMutex::new(module)));
        Ok(constructed)
    }

    /// Get the module by id.
    pub fn get_module(&self, module_id: &str) -> Option<SharedModule> {
        let modules = self.modules.lock();
        modules.get(module_id).cloned()
    }

    /// Add a connection between two modules in the specified patch.
    ///
    /// When the source module outputs a value on the source handle (port),
    /// it will be delivered to the target module's target handle (port).
    pub async fn add_connection(&self, patch_id: &str, connection: ConnectionSpec) -> Result<()> {
        // check if the source and target modules exist
        {
            let modules = self.modules.lock();
            if !modules.contains_key(&connection.source) {
                return Err(Error::ModuleNotFound(connection.source.to_string()));
            }
            if !modules.contains_key(&connection.target) {
                return Err(Error::ModuleNotFound(connection.target.to_string()));
            }
        }

        // check if handles are valid
        if connection.source_handle.is_empty() {
            return Err(Error::EmptySourceHandle);
        }
        if connection.target_handle.is_empty() {
            return Err(Error::EmptyTargetHandle);
        }

        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let mut patch = patch.lock().await;
        // Register the routing entry first: it is the fallible step
        // (duplicate detection), and a failure must leave the patch spec
        // untouched so no spec change ever goes unannounced.
        self.add_connection_internal(connection.clone(), patch.spec())?;
        patch.add_connection(connection);
        drop(patch);
        self.emit_patch_graph_changed(patch_id.to_string());
        Ok(())
    }

    /// Registers a connection of `patch` for delivery.
    ///
    /// Every connection is registered here, so this is where a connection is
    /// held to its own patch: both ends must be modules of `patch`. Module
    /// ids are unique in the process, not per patch, and without the check a
    /// caller holding a `ModularAgent` (a module, an MCP client) could read
    /// from or feed a module of another patch.
    fn add_connection_internal(&self, connection: ConnectionSpec, patch: &PatchSpec) -> Result<()> {
        for end in [&connection.source, &connection.target] {
            if !patch.modules.iter().any(|module| &module.id == end) {
                return Err(Error::ModuleNotInPatch(end.clone()));
            }
        }

        let (policy, capacity) = self.edge_settings(&connection, patch);

        let mut connections = self.connections.lock();
        let targets = connections.entry(connection.source.clone()).or_default();
        if targets.iter().any(|target| target.is(&connection)) {
            return Err(Error::ConnectionAlreadyExists);
        }
        let edge = (!connection.target_handle.starts_with("config:")).then(|| {
            // Looked up and attached under the map lock, so a concurrent
            // removal of the last queue cannot discard the inlet in between.
            let mut inlets = self.inlets.lock();
            inlets
                .entry(connection.target.clone())
                .or_insert_with(|| Arc::new(Inlet::new()))
                .attach(connection.target_handle.clone(), policy, capacity)
        });
        targets.push(ConnectionTarget {
            target: connection.target,
            source_handle: connection.source_handle,
            target_handle: connection.target_handle,
            edge,
        });
        Ok(())
    }

    /// Resolves a connection's queue settings: its own, then the target
    /// port's default from the module definition, then the global default.
    fn edge_settings(&self, connection: &ConnectionSpec, patch: &PatchSpec) -> (EdgePolicy, usize) {
        let port_default = patch
            .modules
            .iter()
            .find(|module| module.id == connection.target)
            .and_then(|module| {
                self.defs
                    .lock()
                    .get(&module.def_name)
                    .and_then(|def| def.input_policies.get(&connection.target_handle).copied())
            });
        let policy = connection
            .policy
            .or(port_default.map(|default| default.policy))
            .unwrap_or_default();
        let capacity = connection
            .capacity
            .or(port_default.and_then(|default| default.capacity))
            .unwrap_or_else(|| self.edge_capacity.load(Ordering::Relaxed));
        (policy, capacity)
    }

    /// Removes a connection's queue from its target's inlet. An inlet left
    /// with no queue and no running module (a target whose definition is not
    /// registered never starts) is dropped with it.
    ///
    /// A queue into a shared module is fed by the copies instances have of
    /// the connection too, and stays until the last of them is removed: an
    /// instance keeps the connections it was made with.
    pub(crate) fn detach_edge(&self, target: &ConnectionTarget) {
        let Some(edge) = &target.edge else {
            return;
        };
        if !edge.remove_feeder() {
            return;
        }
        let mut inlets = self.inlets.lock();
        if let Some(inlet) = inlets.get(&target.target) {
            inlet.detach(edge);
            if inlet.is_idle() {
                inlets.swap_remove(&target.target);
            }
        }
    }

    /// The connections leaving `source`, limited to one output port unless
    /// `port` is `None`.
    pub(crate) fn connection_targets(
        &self,
        source: &str,
        port: Option<&str>,
    ) -> Vec<ConnectionTarget> {
        let connections = self.connections.lock();
        let Some(targets) = connections.get(source) else {
            return Vec::new();
        };
        targets
            .iter()
            .filter(|target| port.is_none_or(|port| target.source_handle == port))
            .cloned()
            .collect()
    }

    /// Returns true if any connection originates from `source_module`'s `port`.
    ///
    /// Producers can use this to skip building expensive values for ports
    /// nobody listens to; `module_out` would only drop them after the
    /// conversion cost has already been paid.
    pub fn has_connections(&self, source_module: &str, port: &str) -> bool {
        let connections = self.connections.lock();
        connections
            .get(source_module)
            .is_some_and(|targets| targets.iter().any(|target| target.source_handle == port))
    }

    /// Add modules and connections to the specified patch.
    ///
    /// The ids of the given modules and connections are changed to new unique ids.
    /// A module keeps its node id when the patch has no module with that id
    /// (re-adding a removed module) and gets a new one otherwise (pasting a copy).
    /// A connection may also end at a module already in the patch, named by its
    /// current id; any other id fails with [`Error::ModuleNotInPatch`] before
    /// anything is added, and so does a module whose `frame` fails the checks
    /// of [`set_module_frame`](Self::set_module_frame).
    /// The modules are not started automatically, even if the patch is running.
    pub async fn add_modules_and_connections(
        &self,
        patch_id: &str,
        modules: &Vec<ModuleSpec>,
        connections: &Vec<ConnectionSpec>,
    ) -> Result<(Vec<ModuleSpec>, Vec<ConnectionSpec>)> {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let mut patch = patch.lock().await;

        let existing = patch
            .spec()
            .modules
            .iter()
            .map(|module| module.id.clone())
            .collect();
        let (modules, connections, unresolved) =
            update_ids(modules, connections, &mut patch.node_ids(), &existing);
        if let Some((_, missing)) = unresolved.into_iter().next() {
            return Err(Error::ModuleNotInPatch(missing));
        }
        for module in &modules {
            check_membership(
                &patch.spec().frames,
                module.frame.as_deref(),
                &module.def_name,
                |def_name| self.is_shared_type(def_name),
            )?;
        }

        // Track progress so a mid-batch failure can be rolled back: a
        // partial batch must not leave modules in the spec (or the runtime
        // maps) while returning an error without any event.
        let mut added_modules = 0;
        let mut added_connections = 0;
        let mut result = Ok(());

        // Collect the constructed specs (with dynamic configs/ports from
        // new()) so the patch and the caller both see the real state.
        let mut constructed_modules = Vec::with_capacity(modules.len());
        for module in &modules {
            match self.add_module_internal(patch_id.to_string(), module.clone(), None) {
                Ok(constructed) => {
                    patch.add_module(constructed.clone());
                    constructed_modules.push(constructed);
                    added_modules += 1;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }

        if result.is_ok() {
            for connection in &connections {
                if let Err(e) = self.add_connection_internal(connection.clone(), patch.spec()) {
                    result = Err(e);
                    break;
                }
                patch.add_connection(connection.clone());
                added_connections += 1;
            }
        }

        if let Err(e) = result {
            for connection in connections.iter().take(added_connections) {
                patch.remove_connection(connection);
                self.remove_connection_internal(connection);
            }
            // The rolled-back modules were never started, so no stop or
            // channel teardown is needed; dropping the map entries undoes
            // add_module_internal completely.
            let mut modules_map = self.modules.lock();
            for module in modules.iter().take(added_modules) {
                patch.remove_module(&module.id);
                modules_map.swap_remove(&module.id);
                self.forget_module(&module.id);
            }
            return Err(e);
        }
        drop(patch);

        self.emit_patch_graph_changed(patch_id.to_string());

        Ok((constructed_modules, connections))
    }

    /// Remove a module from the specified patch, along with its connections.
    ///
    /// If the module is running, it will be stopped first.
    ///
    /// A copy made for an instance is not a module of the patch and cannot
    /// be removed: it goes when its instance is released.
    pub async fn remove_module(&self, patch_id: &str, module_id: &str) -> Result<()> {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        if self.is_instance_copy(module_id) {
            return Err(Error::ModuleNotInPatch(module_id.to_string()));
        }

        // Tear down the runtime instance before touching the spec so a
        // failure leaves the spec unchanged and no spec change ever goes
        // unannounced. A module can exist in the spec without a runtime
        // instance (its definition was unknown when the patch was added);
        // such a module is still removable from the spec.
        let runtime_removed = match self.remove_module_internal(module_id).await {
            Ok(()) => true,
            Err(Error::ModuleNotFound(_)) => false,
            Err(e) => return Err(e),
        };

        let spec_removed = {
            let mut patch = patch.lock().await;
            let count_before = patch.spec().modules.len();
            // A module without a runtime instance never reached the
            // connection cleanup above, yet its connections were registered
            // when the patch was added.
            for connection in &patch.remove_module(module_id) {
                self.remove_connection_internal(connection);
            }
            patch.spec().modules.len() != count_before
        };

        if !runtime_removed && !spec_removed {
            return Err(Error::ModuleNotFound(module_id.to_string()));
        }
        self.emit_patch_graph_changed(patch_id.to_string());
        Ok(())
    }

    pub(crate) async fn remove_module_internal(&self, module_id: &str) -> Result<()> {
        self.stop_module(module_id).await?;

        // remove from connections
        let outgoing = {
            let mut connections = self.connections.lock();
            let mut sources_to_remove = Vec::new();
            for (source, targets) in connections.iter_mut() {
                targets.retain(|target| target.target != module_id);
                if targets.is_empty() {
                    sources_to_remove.push(source.clone());
                }
            }
            for source in sources_to_remove {
                connections.swap_remove(&source);
            }
            connections.swap_remove(module_id).unwrap_or_default()
        };
        for target in &outgoing {
            self.detach_edge(target);
        }
        if let Some(inlet) = self.inlets.lock().swap_remove(module_id) {
            inlet.close();
        }

        // remove from modules
        {
            let mut modules = self.modules.lock();
            modules.swap_remove(module_id);
        }
        self.module_statuses.lock().swap_remove(module_id);
        self.forget_module(module_id);

        Ok(())
    }

    /// Remove a connection from the specified patch.
    pub async fn remove_connection(
        &self,
        patch_id: &str,
        connection: &ConnectionSpec,
    ) -> Result<()> {
        let patch = self
            .get_patch(patch_id)
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let mut patch = patch.lock().await;
        let Some(connection) = patch.remove_connection(connection) else {
            return Err(Error::ConnectionNotFound(format!(
                "{}:{}->{}:{}",
                connection.source,
                connection.source_handle,
                connection.target,
                connection.target_handle
            )));
        };
        self.remove_connection_internal(&connection);
        drop(patch);
        self.emit_patch_graph_changed(patch_id.to_string());
        Ok(())
    }

    fn remove_connection_internal(&self, connection: &ConnectionSpec) {
        let mut removed = Vec::new();
        {
            let mut connections = self.connections.lock();
            if let Some(targets) = connections.get_mut(&connection.source) {
                targets.retain(|target| {
                    if target.is(connection) {
                        removed.push(target.clone());
                        false
                    } else {
                        true
                    }
                });
                if targets.is_empty() {
                    connections.swap_remove(&connection.source);
                }
            }
        }
        for target in &removed {
            self.detach_edge(target);
        }
    }

    // Cancellation tokens

    /// Returns the parent cancellation token for a patch, creating it if needed.
    fn patch_token(&self, patch_id: &str) -> CancellationToken {
        let mut tokens = self.patch_tokens.lock();
        tokens.entry(patch_id.to_string()).or_default().clone()
    }

    /// Installs a fresh (uncancelled) parent token for a patch.
    ///
    /// A fired `CancellationToken` cannot be reset, so this is called when a
    /// patch starts to replace the token cancelled by a previous stop.
    pub(crate) fn reset_patch_token(&self, patch_id: &str) {
        let mut tokens = self.patch_tokens.lock();
        tokens.insert(patch_id.to_string(), CancellationToken::new());
    }

    /// Cancels the patch's parent token, aborting the in-flight `process()`
    /// of every module in the patch at once.
    ///
    /// The entry is kept (in its cancelled state) for the duration of the
    /// stop sequence so module tokens renewed while modules are still being
    /// stopped are born cancelled and queued inputs are skipped instead of
    /// processed. [`Patch::stop`](crate::patch::Patch::stop) removes the
    /// entry once every module has stopped, so a later `start_module` derives
    /// a live token instead of a child of the fired one.
    pub(crate) fn cancel_patch_token(&self, patch_id: &str) {
        let token = self.patch_tokens.lock().get(patch_id).cloned();
        if let Some(token) = token {
            token.cancel();
        }
    }

    pub(crate) fn remove_patch_token(&self, patch_id: &str) {
        self.patch_tokens.lock().swap_remove(patch_id);
    }

    /// Installs a module loop's control channel and a fresh cancellation
    /// token (a child of its patch's parent token), and opens the module's
    /// inlet. The returned generation identifies the module-loop incarnation
    /// that owns the slot.
    ///
    /// Everything happens under one critical section so that
    /// [`release_module_slot`](Self::release_module_slot) never sees a
    /// channel from one incarnation next to a token from another, and a
    /// stop cannot close an inlet a restart has just opened. Lock order is
    /// module_txs -> module_tokens -> inlets.
    fn create_module_slot(
        &self,
        patch_id: &str,
        module_id: &str,
        control: mpsc::UnboundedSender<ModuleMessage>,
    ) -> (u64, CancellationToken, Arc<Inlet>) {
        let generation = MODULE_TOKEN_GENERATION.fetch_add(1, Ordering::Relaxed);
        let token = self.patch_token(patch_id).child_token();
        let mut module_txs = self.module_txs.lock();
        let mut tokens = self.module_tokens.lock();
        module_txs.insert(module_id.to_string(), control);
        tokens.insert(module_id.to_string(), (generation, token.clone()));
        // Opened under the map lock: until then the inlet may look idle to
        // a connection being removed, which would drop it from the map.
        let mut inlets = self.inlets.lock();
        let inlet = inlets
            .entry(module_id.to_string())
            .or_insert_with(|| Arc::new(Inlet::new()))
            .clone();
        inlet.open(generation);
        (generation, token, inlet)
    }

    /// Releases the slot of a module loop whose start() failed and closes
    /// its inlet. Returns the number of queued inputs discarded.
    ///
    /// Nothing is touched unless the token slot still belongs to
    /// `generation`: stop_module may already have removed the entries, and a
    /// restarted module's new loop must keep its own. Lock order as in
    /// [`create_module_slot`](Self::create_module_slot).
    fn release_module_slot(&self, module_id: &str, generation: u64) -> usize {
        let mut module_txs = self.module_txs.lock();
        let mut tokens = self.module_tokens.lock();
        if matches!(tokens.get(module_id), Some((g, _)) if *g == generation) {
            tokens.swap_remove(module_id);
            module_txs.swap_remove(module_id);
            return self
                .inlets
                .lock()
                .get(module_id)
                .map_or(0, |inlet| inlet.close());
        }
        0
    }

    /// Replaces a fired module token with a fresh child of the patch token.
    ///
    /// Called by the module loop after its token fired. Returns `None` when
    /// the slot no longer belongs to the calling loop — either
    /// [`stop_module`](Self::stop_module) removed the entry, a restarted
    /// module's new loop installed its own token (different generation), or
    /// the whole patch was removed. The caller then keeps its fired token,
    /// so it processes nothing more before the `Stop` message ends it.
    fn renew_module_token(
        &self,
        patch_id: &str,
        module_id: &str,
        generation: u64,
    ) -> Option<CancellationToken> {
        // Look up (never create) the parent: a lagging loop must not
        // resurrect the token entry of a removed patch.
        let parent = self.patch_tokens.lock().get(patch_id).cloned()?;
        let fresh = parent.child_token();
        let mut tokens = self.module_tokens.lock();
        let slot = tokens.get_mut(module_id)?;
        if slot.0 != generation {
            return None;
        }
        slot.1 = fresh.clone();
        Some(fresh)
    }

    /// Returns the cancellation token for a context, creating it if needed.
    ///
    /// The registry holds `Weak` references: an entry dies when the flow's
    /// last context clone is dropped, so lookups for finished flows fail and
    /// dead entries can be pruned. Pruning starts once the registry reaches
    /// [`CONTEXT_TOKEN_PRUNE_THRESHOLD`], but live entries are never evicted.
    pub(crate) fn context_token(&self, ctx_id: usize) -> Arc<CancellationToken> {
        let mut tokens = self.context_tokens.lock();
        if let Some(token) = tokens.get(&ctx_id).and_then(Weak::upgrade) {
            return token;
        }
        if tokens.len() >= CONTEXT_TOKEN_PRUNE_THRESHOLD {
            tokens.retain(|_, weak| weak.strong_count() > 0);
        }
        let token = Arc::new(CancellationToken::new());
        tokens.insert(ctx_id, Arc::downgrade(&token));
        token
    }

    /// Aborts the flow identified by `ctx_id`.
    ///
    /// Cancels the context's cancellation token, which every module handling
    /// the flow received via [`ModuleContext::cancel_token`]. Cancellation is
    /// cooperative for work already in flight: modules that `select!` on the
    /// token (LLM streaming loops, [`CustomToolModule`](crate::tool::CustomToolModule)
    /// result waits) abort promptly with [`Error::Cancelled`], while
    /// modules that ignore it run to completion. Inputs of the flow are
    /// discarded when a module takes them from its queue, so what was queued
    /// or is still circulating in a cycle is never processed. The exception
    /// is a value emitted with
    /// [`ModuleContext::with_wind_down`], which closes the flow and is
    /// processed to the end of the graph.
    ///
    /// Returns `false` when no live flow is tracked under `ctx_id` (the flow
    /// already finished, or never reached a module): nothing is cancelled.
    pub fn abort_context(&self, ctx_id: usize) -> bool {
        let token = self
            .context_tokens
            .lock()
            .get(&ctx_id)
            .and_then(Weak::upgrade);
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => {
                log::warn!("abort_context: no live flow for context {}", ctx_id);
                false
            }
        }
    }

    /// Start a module by id.
    ///
    /// Spawns the module's loop. The module's
    /// [`start()`](crate::AsModule::start) method is called, then the loop
    /// takes one value at a time from the module's incoming connections in
    /// turn. Config writes and the stop request arrive on a separate control
    /// channel that is emptied before each value is processed, so a config a
    /// producer sent before a value is applied before that value. A module
    /// whose `start()` fails goes back to `Init` and its control channel is
    /// removed, so later config edits are written to it directly.
    ///
    /// The module then gets [`patch_started()`](crate::AsModule::patch_started);
    /// starting a whole patch sends it once every module has been started.
    pub async fn start_module(&self, module_id: &str) -> Result<()> {
        if self.start_module_loop(module_id).await? {
            self.send_patch_started([module_id]);
        }
        Ok(())
    }

    /// Starts a module without telling it that its patch has started.
    /// Returns whether the module was started by this call.
    pub(crate) async fn start_module_loop(&self, module_id: &str) -> Result<bool> {
        let module = {
            let modules = self.modules.lock();
            let Some(a) = modules.get(module_id) else {
                return Err(Error::ModuleNotFound(module_id.to_string()));
            };
            a.clone()
        };
        let (def_name, patch_id) = {
            let module = module.lock().await;
            (module.def_name().to_string(), module.patch_id().to_string())
        };
        if !self.defs.lock().contains_key(&def_name) {
            return Err(Error::ModuleDefinitionNotFound(def_name));
        }
        let module_status = {
            // This will not block since the module is not started yet.
            let module = module.lock().await;
            *module.status()
        };
        let starting = module_status == ModuleStatus::Init;
        if starting {
            log::info!("Starting module {}", module_id);

            let (control_tx, mut control_rx) = mpsc::unbounded_channel();

            let module_clone = module.clone();
            let module_id_clone = module_id.to_string();
            let at = self.trace_node(module_id);
            let activity = self.instance_activity(module_id);
            // base(): the module loop outlives this call, so it must not
            // stamp runtime events with the caller's origin.
            let ma = self.base();
            // Installed before spawning so stop_module can cancel it immediately.
            let (generation, mut token, inlet) =
                self.create_module_slot(&patch_id, module_id, control_tx);

            // Run start() as far as it goes without waiting. A start() that
            // never suspends (registering a channel name, say) is then done
            // when this call returns, so a value written right after the
            // patch starts finds the module ready. Anything slower finishes
            // in the module's loop.
            let mut start: Pin<Box<dyn Future<Output = Result<()>> + Send>> = {
                let module = module.clone();
                Box::pin(async move { module.lock_owned().await.start().await })
            };
            let started = tokio::select! {
                biased;
                r = &mut start => Some(r),
                _ = std::future::ready(()) => None,
            };

            let module_loop = async move {
                // Race the rest of start() against the token: a start()
                // stuck on slow I/O holds the module lock, and without the
                // race stop_module would block on that lock until start()
                // returns on its own.
                let started = match started {
                    Some(r) => r,
                    None => tokio::select! {
                        biased;
                        _ = token.cancelled() => {
                            log::info!("Start cancelled: {}", module_id_clone);
                            return;
                        }
                        r = start => r,
                    },
                };
                if let Err(e) = started {
                    tracing::error!(
                        target: TARGET,
                        patch = at.patch,
                        patch_name = at.patch_name,
                        node = at.node,
                        instance = at.instance,
                        module = module_id_clone,
                        def = def_name,
                        error = %e,
                        "start failed"
                    );
                    // Status is already back to Init (Module::start
                    // resets it), so configs drained below cannot
                    // re-register runtime resources in
                    // configs_changed. Keep that ordering.
                    let dropped = ma.release_module_slot(&module_id_clone, generation);
                    if dropped > 0 {
                        log::warn!(
                            "Dropped {} inputs queued before failed start: {}",
                            dropped,
                            module_id_clone
                        );
                    }
                    // Close first so later sends fail loudly; recv()
                    // still yields everything queued before the
                    // close, then returns None.
                    control_rx.close();
                    while let Some(message) = control_rx.recv().await {
                        // The module did not start, so it has no start to
                        // be told about.
                        if matches!(message, ModuleMessage::PatchStarted) {
                            continue;
                        }
                        if apply_control(&module_clone, &module_id_clone, &token, message).await {
                            break;
                        }
                    }
                    return;
                }

                loop {
                    if drain_control(&mut control_rx, &module_clone, &module_id_clone, &token).await
                    {
                        break;
                    }
                    let Some((port, ctx, delivery)) = inlet.pop_delivery(generation) else {
                        tokio::select! {
                            // Control first: a loop that has been stopped
                            // must leave without taking the wake-up, which
                            // by then may be meant for the loop of a restart.
                            biased;
                            message = control_rx.recv() => {
                                let Some(message) = message else {
                                    break;
                                };
                                if apply_control(&module_clone, &module_id_clone, &token, message).await {
                                    break;
                                }
                            }
                            _ = inlet.ready() => {}
                        }
                        continue;
                    };
                    // Held to the end of this turn, however it ends.
                    let _active = activity.as_ref().map(|activity| activity.enter());
                    // And again once the value is taken: a config its
                    // producer sent just before it is in the channel by now
                    // and has to be applied before the value is processed.
                    if drain_control(&mut control_rx, &module_clone, &module_id_clone, &token).await
                    {
                        break;
                    }

                    // Attach the flow's cancellation token so
                    // downstream awaits (tool result waits, LLM
                    // streams) can observe per-context aborts.
                    let ctx = if ctx.cancel_token().is_none() {
                        ctx.with_cancel_token(ma.context_token(ctx.id()))
                    } else {
                        ctx
                    };
                    // An aborted flow's inputs end here, except the ones
                    // their emitter marked to outlive the abort.
                    if ctx.is_cancelled() && !ctx.is_wind_down() {
                        continue;
                    }
                    ma.emit_module_input(module_id_clone.clone(), port.clone());
                    #[cfg(feature = "structured-execution")]
                    if let crate::delivery::Delivery::Stream(delivery) = delivery {
                        let scope = delivery.stream.scope.for_delivery(ctx.clone());
                        let ctx = ctx.with_execution(scope.clone());
                        tracing::debug!(target: TARGET, execution = scope.id().0,
                            stream = delivery.input.stream_id.0, module = module_id_clone, port,
                            terminal = matches!(delivery.input.notification, crate::StreamNotification::End(_)), "stream input");
                        let result = tokio::select! {
                            biased;
                            _ = token.cancelled() => Err(Error::Cancelled),
                            _ = scope.cancel_token().cancelled() => Err(Error::Cancelled),
                            result = async {
                                module_clone.lock().await.process_stream(ctx, port, delivery.input.clone()).await
                            } => result,
                        };
                        if let Err(error) = result {
                            scope.fail(error);
                        }
                        drop(delivery);
                        continue;
                    }
                    let value = delivery.into_value();
                    let flow = ctx.id();
                    let span = process_span(&at, &module_id_clone, &def_name, flow, &port);
                    let fut = async {
                        let mut module = module_clone.lock().await;
                        // A Value may be superseded while waiting for the module
                        // mutex (for example a completed Latest result waiting
                        // for a busy viewer). Recheck at the delivery boundary.
                        if ctx.is_cancelled() && !ctx.is_wind_down() {
                            return;
                        }
                        tracing::debug!(target: TARGET, value = %ValuePreview(&value), "in");
                        if let Err(e) = module.process(ctx, port, value).await {
                            tracing::error!(
                                target: TARGET,
                                patch = at.patch,
                                patch_name = at.patch_name,
                                node = at.node,
                                instance = at.instance,
                                module = module_id_clone,
                                def = def_name,
                                flow,
                                error = %e,
                                "process failed"
                            );
                        }
                    }
                    .instrument(span);
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => {
                            log::info!("Process cancelled: {}", module_id_clone);
                            // Dropping the future aborts any in-flight
                            // I/O and releases the module lock. A fired
                            // token cannot be reset, so install a fresh
                            // one unless this loop no longer owns the
                            // token slot (module stopping or restarted).
                            if let Some(fresh) = ma.renew_module_token(
                                &patch_id,
                                &module_id_clone,
                                generation,
                            ) {
                                token = fresh;
                            }
                        }
                        _ = fut => {}
                    }
                }
            };

            self.tasks.spawn(module_loop);
        }
        Ok(starting)
    }

    /// Tells running modules that the modules started along with them are
    /// all up. A module that is not running is skipped.
    pub(crate) fn send_patch_started<'a>(&self, module_ids: impl IntoIterator<Item = &'a str>) {
        let module_txs = self.module_txs.lock();
        for module_id in module_ids {
            if let Some(control) = module_txs.get(module_id) {
                // A send fails only once the loop is gone.
                let _ = control.send(ModuleMessage::PatchStarted);
            }
        }
    }

    /// Stop a module by id.
    ///
    /// Sends a stop message to the module, discards the inputs still queued
    /// on its incoming connections (producers waiting for room on them give
    /// up), and calls the module's [`stop()`](crate::AsModule::stop) method.
    pub async fn stop_module(&self, module_id: &str) -> Result<()> {
        let token = {
            // remove the sender first to prevent new messages being sent
            let mut module_txs = self.module_txs.lock();
            if let Some(control) = module_txs.swap_remove(module_id)
                && control.send(ModuleMessage::Stop).is_err()
            {
                log::warn!("Failed to send stop message to module {}", module_id);
            }
            // The token and the inlet go under the same lock as the channel:
            // a restart installs all three together, and a stop that took
            // them one at a time could take the token of the new loop.
            let token = self.module_tokens.lock().swap_remove(module_id);
            let dropped = self
                .inlets
                .lock()
                .get(module_id)
                .map_or(0, |inlet| inlet.close());
            if dropped > 0 {
                log::info!(
                    "Discarded {} queued inputs of stopped module {}",
                    dropped,
                    module_id
                );
            }
            token
        };

        // Cancel BEFORE awaiting the module lock: a long-running process()
        // holds the lock, and cancelling makes the module loop drop that
        // future (releasing the lock) instead of blocking stop until it
        // completes. The entry is already removed, which keeps the fired
        // token in the loop, so it cannot go on with a renewed token before
        // it sees Stop.
        if let Some((_, token)) = token {
            token.cancel();
        }

        let module = {
            let modules = self.modules.lock();
            let Some(a) = modules.get(module_id) else {
                return Err(Error::ModuleNotFound(module_id.to_string()));
            };
            a.clone()
        };
        let mut module_guard = module.lock().await;
        if *module_guard.status() == ModuleStatus::Start {
            log::info!("Stopping module {}", module_id);
            module_guard.stop().await?;
        }

        Ok(())
    }

    /// Set configs for a module by id.
    ///
    /// Emits [`ModularAgentEvent::ModuleConfigUpdated`] for each key once the
    /// configs have been handed to the module. When the module is running, the
    /// configs travel through its message channel and are applied
    /// asynchronously: the events report successful delivery, not completed
    /// application. Events are emitted regardless of whether a key's value
    /// actually changed.
    ///
    /// A module with no live instance (its definition is not registered in
    /// this build) has the configs merged into its stored patch spec entry,
    /// so the edit survives a save.
    pub async fn set_module_configs(
        &self,
        module_id: String,
        configs: ModuleConfigs,
    ) -> Result<()> {
        let inbox = {
            let module_txs = self.module_txs.lock();
            module_txs.get(&module_id).cloned()
        };

        let Some(inbox) = inbox else {
            // The module is not running. We can set the configs directly.
            let module = {
                let modules = self.modules.lock();
                modules.get(&module_id).cloned()
            };
            let Some(module) = module else {
                // A spec-only module has no instance to configure, so write
                // through to its stored spec entry instead; otherwise the
                // edit would be lost on the next save. Same event contract
                // as the live branch below - per-key ModuleConfigUpdated, no
                // ModuleSpecUpdated - so hosts cannot tell the two apart.
                let configs_value = serde_json::to_value(&configs)
                    .map_err(|e| Error::SerializationError(e.to_string()))?;
                let patch = serde_json::json!({ "configs": configs_value });
                let Some((_, updated)) = self.patch_stored_module_spec(&module_id, &patch).await
                else {
                    return Err(Error::ModuleNotFound(module_id.to_string()));
                };
                updated?;
                for (key, value) in configs {
                    self.emit_module_config_updated(module_id.clone(), key, value);
                }
                return Ok(());
            };
            module.lock().await.set_configs(configs.clone())?;
            for (key, value) in configs {
                self.emit_module_config_updated(module_id.clone(), key, value);
            }
            return Ok(());
        };
        let message = ModuleMessage::Configs {
            configs: configs.clone(),
        };
        inbox
            .send(message)
            .map_err(|_| Error::SendMessageFailed("Failed to send configs message".to_string()))?;
        for (key, value) in configs {
            self.emit_module_config_updated(module_id.clone(), key, value);
        }
        Ok(())
    }

    /// Get global configs for the module definition by name.
    pub fn get_global_configs(&self, def_name: &str) -> Option<ModuleConfigs> {
        let global_configs_map = self.global_configs_map.lock();
        global_configs_map.get(def_name).cloned()
    }

    /// Set global configs for the module definition by name.
    pub fn set_global_configs(&self, def_name: String, configs: ModuleConfigs) {
        let mut global_configs_map = self.global_configs_map.lock();

        let Some(existing_configs) = global_configs_map.get_mut(&def_name) else {
            global_configs_map.insert(def_name, configs);
            return;
        };

        for (key, value) in configs {
            existing_configs.set(key, value);
        }
    }

    /// Get the global configs map.
    pub fn get_global_configs_map(&self) -> ModuleConfigsMap {
        let global_configs_map = self.global_configs_map.lock();
        global_configs_map.clone()
    }

    /// Set the global configs map.
    pub fn set_global_configs_map(&self, new_configs_map: ModuleConfigsMap) {
        for (module_name, new_configs) in new_configs_map {
            self.set_global_configs(module_name, new_configs);
        }
    }

    /// Hands a value that arrived over a connection into a `config:<key>`
    /// port to the target module.
    pub(crate) async fn module_config_input(
        &self,
        module_id: &str,
        port: &str,
        value: Value,
    ) -> Result<()> {
        let key = port.strip_prefix("config:").unwrap_or(port);
        let control = self.module_txs.lock().get(module_id).cloned();
        let Some(control) = control else {
            // The module is not running, so the config can be set directly.
            let module = self.module_for_config(module_id)?;
            module
                .lock()
                .await
                .set_config(key.to_string(), value.clone())?;
            self.emit_module_config_updated(module_id.to_string(), key.to_string(), value);
            return Ok(());
        };
        self.send_config(&control, module_id, port, key, value)
    }

    /// [`module_config_input`](Self::module_config_input) for callers that
    /// cannot wait.
    pub(crate) fn try_module_config_input(
        &self,
        module_id: &str,
        port: &str,
        value: Value,
    ) -> Result<()> {
        let key = port.strip_prefix("config:").unwrap_or(port);
        let control = self.module_txs.lock().get(module_id).cloned();
        let Some(control) = control else {
            let module = self.module_for_config(module_id)?;
            // Nothing holds the lock of a stopped module for long, so a
            // failure here is a brief overlap with another config write.
            let Ok(mut module) = module.try_lock() else {
                return Err(Error::SendMessageFailed(format!(
                    "Module {} is busy",
                    module_id
                )));
            };
            module.set_config(key.to_string(), value.clone())?;
            drop(module);
            self.emit_module_config_updated(module_id.to_string(), key.to_string(), value);
            return Ok(());
        };
        self.send_config(&control, module_id, port, key, value)
    }

    fn module_for_config(&self, module_id: &str) -> Result<SharedModule> {
        self.modules
            .lock()
            .get(module_id)
            .cloned()
            .ok_or_else(|| Error::ModuleNotFound(module_id.to_string()))
    }

    fn send_config(
        &self,
        control: &mpsc::UnboundedSender<ModuleMessage>,
        module_id: &str,
        port: &str,
        key: &str,
        value: Value,
    ) -> Result<()> {
        control
            .send(ModuleMessage::Config {
                key: key.to_string(),
                value: value.clone(),
            })
            .map_err(|_| Error::SendMessageFailed("Failed to send config message".to_string()))?;
        // Same delivery semantics as set_module_configs: the event reports
        // successful delivery to the module's channel, not completed
        // application. This is what lets hosts show wire-driven config
        // values live.
        self.emit_module_config_updated(module_id.to_string(), key.to_string(), value);
        self.emit_module_input(module_id.to_string(), port.to_string());
        Ok(())
    }

    /// Send output from a module.
    ///
    /// The value goes straight into the queue of every connection leaving
    /// `port`. The call returns once all of them have taken it: a full
    /// connection whose policy is to wait holds the caller until its
    /// consumer makes room.
    ///
    /// Fails with [`Error::FrameKeyMissing`] when a connection leads into a
    /// frame that reads a key, the value has none and its flow is in no
    /// instance of the frame. The other connections have delivered the
    /// value by then.
    pub async fn send_module_out(
        &self,
        module_id: String,
        ctx: ModuleContext,
        port: String,
        value: Value,
    ) -> Result<()> {
        #[cfg(feature = "structured-execution")]
        if let Some(scope) = ctx.execution() {
            scope.check()?;
            if let Some(callback) = ctx.stream_output.clone() {
                if !callback.active.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(Error::ExecutionContract("stream output outlived process; implement process_stream for deferred work".into()));
                }
                let adapter = &callback.adapter;
                if adapter.module != module_id
                    || adapter.execution != scope.id()
                    || !Arc::ptr_eq(&self.executions, &scope.ma.executions)
                {
                    return Err(Error::ExecutionContract(
                        "foreign stream output capability".into(),
                    ));
                }
                let (_, stream) = adapter
                    .outputs
                    .iter()
                    .find(|(name, _)| name == &port)
                    .ok_or_else(|| Error::InvalidPin(port.clone()))?;
                return stream.send_context(ctx, value).await;
            }
            return Err(Error::ExecutionContract(
                "use open_output_stream for execution output".into(),
            ));
        }
        message::module_out(self, &module_id, ctx, &port, value).await
    }

    /// Send output from a module without waiting.
    ///
    /// Best effort: a full connection whose policy is to wait does not get
    /// the value. Prefer [`send_module_out`](Self::send_module_out) wherever
    /// the caller can await. Fails as that does.
    pub fn try_send_module_out(
        &self,
        module_id: String,
        ctx: ModuleContext,
        port: String,
        value: Value,
    ) -> Result<()> {
        #[cfg(feature = "structured-execution")]
        if let Some(scope) = ctx.execution() {
            scope.check()?;
            return Err(Error::ExecutionContract(
                "use open_output_stream for execution output".into(),
            ));
        }
        message::try_module_out(self, &module_id, ctx, &port, value)
    }

    /// Subscribe to all `ModularAgent` events.
    ///
    /// Returns a broadcast receiver of [`EventEnvelope`]s, each carrying a
    /// [`ModularAgentEvent`] together with the origin of the change.
    /// For filtered subscriptions, use [`subscribe_to_event`](Self::subscribe_to_event).
    ///
    /// **Note**: Subscribe before starting patches to avoid missing events.
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.observers.subscribe()
    }

    /// Subscribe to filtered [`ModularAgentEvent`]s.
    ///
    /// This method creates a filtered subscription to events. The provided closure
    /// filters and maps events, and only successfully mapped events are forwarded
    /// to the returned receiver.
    ///
    /// **Important**: Subscribe to events BEFORE starting patches to avoid missing
    /// events due to race conditions.
    ///
    /// # Arguments
    ///
    /// * `filter_map` - A closure that receives each [`EventEnvelope`] and returns
    ///   `Some(T)` for events you want to receive, or `None` to skip them.
    ///
    /// # Returns
    ///
    /// An unbounded receiver that will receive the filtered and mapped events.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use modular_agent_core::{ChannelKey, ModularAgent, ModularAgentEvent, Value};
    ///
    /// # async fn example(ma: &ModularAgent) {
    /// // Subscribe to the values written to one channel
    /// let output_channel = ChannelKey::global("output");
    /// let mut output_rx = ma.subscribe_to_event(move |envelope| {
    ///     if let ModularAgentEvent::ChannelUpdated { channel, value } = envelope.event {
    ///         if channel == output_channel {
    ///             return Some(value);
    ///         }
    ///     }
    ///     None
    /// });
    ///
    /// // Now start the patch and receive events
    /// while let Some(value) = output_rx.recv().await {
    ///     println!("Received: {:?}", value);
    /// }
    /// # }
    /// ```
    pub fn subscribe_to_event<F, T>(&self, mut filter_map: F) -> mpsc::UnboundedReceiver<T>
    where
        F: FnMut(EventEnvelope) -> Option<T> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut event_rx = self.subscribe();
        let shutdown = self.shutdown_token.child_token();

        self.tasks.spawn(async move {
            loop {
                tokio::select! {
                    // biased: events already in the broadcast channel (e.g.
                    // PatchStopped emitted by shutdown itself) are forwarded
                    // before cancellation is observed, so they are not lost.
                    biased;
                    // Without this arm the forwarder would outlive a dropped
                    // receiver until the next event arrives, which may be never.
                    _ = tx.closed() => break,
                    received = event_rx.recv() => match received {
                        Ok(envelope) => {
                            if let Some(mapped_event) = filter_map(envelope)
                                && tx.send(mapped_event).is_err()
                            {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(n)) => {
                            log::warn!("Event subscriber lagged by {} events", n);
                        }
                        Err(RecvError::Closed) => break,
                    },
                    _ = shutdown.cancelled() => break,
                }
            }
        });
        rx
    }

    pub(crate) fn emit_module_config_updated(&self, module_id: String, key: String, value: Value) {
        self.notify_observers(ModularAgentEvent::ModuleConfigUpdated(
            module_id, key, value,
        ));
    }

    pub(crate) fn emit_module_error(&self, module_id: String, message: String) {
        self.notify_observers(ModularAgentEvent::ModuleError(module_id, message));
    }

    pub fn emit_module_log(&self, module_id: String, level: ModuleLogLevel, message: String) {
        self.notify_observers(ModularAgentEvent::ModuleLog {
            module_id,
            level,
            message,
        });
    }

    pub(crate) fn emit_module_status_changed(&self, module_id: String, status: ModuleStatus) {
        self.module_statuses
            .lock()
            .insert(module_id.clone(), status);
        self.notify_observers(ModularAgentEvent::ModuleStatusChanged { module_id, status });
    }

    pub(crate) fn emit_module_input(&self, module_id: String, port: String) {
        self.notify_observers(ModularAgentEvent::ModuleIn(module_id, port));
    }

    pub(crate) fn emit_module_output(&self, module_id: String, port: String) {
        self.notify_observers(ModularAgentEvent::ModuleOut(module_id, port));
    }

    pub(crate) fn emit_delivery_stalled(&self, source: &str, target: &ConnectionTarget) {
        self.notify_observers(ModularAgentEvent::DeliveryStalled {
            source: source.to_string(),
            source_handle: target.source_handle.clone(),
            target: target.target.clone(),
            target_handle: target.target_handle.clone(),
        });
    }

    /// Emits the queue depths that changed since the previous call.
    fn report_queue_depths(&self) {
        let mut depths = Vec::new();
        {
            let connections = self.connections.lock();
            for (source, targets) in connections.iter() {
                for target in targets {
                    if let Some(edge) = &target.edge
                        && let Some(depth) = edge.depth_change()
                    {
                        depths.push(QueueDepth {
                            source: source.clone(),
                            source_handle: target.source_handle.clone(),
                            target: target.target.clone(),
                            target_handle: target.target_handle.clone(),
                            depth,
                            capacity: edge.capacity(),
                        });
                    }
                }
            }
        }
        depths.extend(self.boundary_depth_changes());
        if !depths.is_empty() {
            self.notify_observers(ModularAgentEvent::QueueDepths(depths));
        }
    }

    pub(crate) fn emit_module_spec_updated(&self, module_id: String) {
        self.notify_observers(ModularAgentEvent::ModuleSpecUpdated(module_id));
    }

    pub(crate) fn emit_patch_structure_changed(&self, patch_id: String) {
        self.notify_observers(ModularAgentEvent::PatchStructureChanged { patch_id });
    }

    /// Announces a structure change after which an instance would be made
    /// differently — modules or connections added or removed, a module's
    /// ports or `disabled` changed — which is what makes the instances made
    /// before it stale. Where a node is drawn and the viewport are structure
    /// for a host to redraw, and leave what runs as it is.
    fn emit_patch_graph_changed(&self, patch_id: String) {
        self.bump_patch_revision(&patch_id);
        self.emit_patch_structure_changed(patch_id);
    }

    pub(crate) fn emit_patch_instances_changed(&self, patch_id: String) {
        self.notify_observers(ModularAgentEvent::PatchInstancesChanged { patch_id });
    }

    pub(crate) fn emit_patch_added(&self, patch_id: String, name: Option<String>) {
        self.notify_observers(ModularAgentEvent::PatchAdded { patch_id, name });
    }

    pub(crate) fn emit_patch_removed(&self, patch_id: String, name: Option<String>) {
        self.notify_observers(ModularAgentEvent::PatchRemoved { patch_id, name });
    }

    pub(crate) fn emit_patch_started(&self, patch_id: String) {
        self.notify_observers(ModularAgentEvent::PatchStarted { patch_id });
    }

    pub(crate) fn emit_patch_stopped(&self, patch_id: String) {
        self.notify_observers(ModularAgentEvent::PatchStopped { patch_id });
    }

    pub(crate) fn emit_patch_renamed(
        &self,
        patch_id: String,
        old_name: Option<String>,
        new_name: String,
    ) {
        self.notify_observers(ModularAgentEvent::PatchRenamed {
            patch_id,
            old_name,
            new_name,
        });
    }

    #[cfg(feature = "file")]
    pub(crate) fn emit_patch_saved(&self, patch_id: String, name: String) {
        self.notify_observers(ModularAgentEvent::PatchSaved { patch_id, name });
    }

    pub(crate) fn emit_channel_updated(&self, channel: ChannelKey, value: Value) {
        self.notify_observers(ModularAgentEvent::ChannelUpdated { channel, value });
    }

    /// The single point where events are wrapped into envelopes, so every
    /// emitted event carries exactly the origin of the handle it went through.
    fn notify_observers(&self, event: ModularAgentEvent) {
        let _ = self.observers.send(EventEnvelope {
            origin: self.origin.clone(),
            event,
        });
    }
}

/// Whether a module spec patch warrants a `PatchStructureChanged`.
///
/// Any non-config key (ports, title, layout, ...) may change how hosts render
/// the patch, so treat those patches as structural. Config-only patches stay
/// quiet here; they are covered by `ModuleSpecUpdated`.
fn is_structural_spec_patch(value: &JsonValue) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.keys().any(|key| key != "configs"))
}

/// Whether a module spec patch changes what a copy of the module would be:
/// its ports or whether it runs at all.
fn changes_what_runs(value: &JsonValue) -> bool {
    value.as_object().is_some_and(|map| {
        map.keys()
            .any(|key| matches!(key.as_str(), "inputs" | "outputs" | "disabled"))
    })
}

/// Carrier for a [`ModularAgentEvent`] together with the origin of the change.
///
/// `origin` identifies the entry point that performed the mutation which
/// produced the event (see [`ModularAgent::with_origin`]). `None` means the
/// event originated inside the module runtime itself.
#[derive(Clone, Debug)]
pub struct EventEnvelope {
    pub origin: Option<Arc<str>>,
    pub event: ModularAgentEvent,
}

/// Events emitted by [`ModularAgent`] during operation.
///
/// Subscribe to these events using [`ModularAgent::subscribe`] or
/// [`ModularAgent::subscribe_to_event`].
///
/// # Example
///
/// ```rust,no_run
/// use modular_agent_core::{ModularAgent, ModularAgentEvent};
///
/// # fn example(ma: &ModularAgent) {
/// // Subscribe to every channel update
/// let mut rx = ma.subscribe_to_event(|envelope| {
///     if let ModularAgentEvent::ChannelUpdated { channel, value } = envelope.event {
///         Some((channel, value))
///     } else {
///         None
///     }
/// });
/// # }
/// ```
///
/// The enum is exhaustive on purpose: a host that relays events (to a UI, to
/// a log) matches on every variant, so a variant added here stops it from
/// compiling until it says what to do with the new event. The variants are
/// the same whatever features are enabled, for the same reason.
#[derive(Clone, Debug)]
pub enum ModularAgentEvent {
    /// A module's configuration was updated.
    ///
    /// Fields: `(module_id, config_key, new_value)`
    ModuleConfigUpdated(String, String, Value),

    /// A module encountered an error.
    ///
    /// Fields: `(module_id, error_message)`
    ModuleError(String, String),

    /// A module emitted a record meant for the host's log.
    ///
    /// The only way a patch's values reach the log: a module (the std Log
    /// node) emits it explicitly, and each host writes it with its own logger.
    ModuleLog {
        module_id: String,
        level: ModuleLogLevel,
        message: String,
    },

    /// A module's lifecycle status changed.
    ///
    /// Emitted on every transition made by the module lifecycle wrappers:
    /// `Start` when `start()` begins, `Init` when it fails, `Stop` when
    /// `stop()` begins and `Init` when it completes. The current value for
    /// every module in a patch is available from
    /// [`ModularAgent::get_module_statuses`], so hosts that subscribe late
    /// (a UI opened after the patch started) can catch up.
    ModuleStatusChanged {
        module_id: String,
        status: ModuleStatus,
    },

    /// A module took an input from one of its connections and is about to
    /// process it, or a config value arrived over a connection.
    ///
    /// Fields: `(module_id, port_name)`
    ModuleIn(String, String),

    /// A module sent a value from one of its output ports. Emitted once per
    /// value, before it is delivered, whatever the number of connections
    /// leaving the port.
    ///
    /// Fields: `(module_id, port_name)`
    ModuleOut(String, String),

    /// A producer has waited longer than the stall threshold
    /// ([`ModularAgent::set_stall_threshold`]) for room on a connection.
    ///
    /// Emitted once per wait; the producer keeps waiting. A cycle of full
    /// connections shows up as one of these per connection of the cycle.
    DeliveryStalled {
        source: String,
        source_handle: String,
        target: String,
        target_handle: String,
    },

    /// The connections whose queue depth changed since the previous report.
    ///
    /// Depths are sampled about once a second, so a queue that fills and
    /// drains between two samples is not reported.
    QueueDepths(Vec<QueueDepth>),

    /// A module's spec was updated.
    ///
    /// Fields: `(module_id)`
    ModuleSpecUpdated(String),

    /// A patch's structure (modules, connections, or non-config spec keys)
    /// was changed.
    ///
    /// Emitted by [`ModularAgent::add_module`], [`ModularAgent::remove_module`],
    /// [`ModularAgent::add_connection`], [`ModularAgent::remove_connection`],
    /// [`ModularAgent::add_modules_and_connections`],
    /// [`ModularAgent::update_patch_spec`], and by
    /// [`ModularAgent::update_module_spec`] when the patch contains keys other
    /// than `configs`, so hosts can refresh their view of the patch.
    PatchStructureChanged { patch_id: String },

    /// An instance of a patch was made or released, so
    /// [`ModularAgent::get_patch_instances`] lists something else than
    /// before.
    PatchInstancesChanged { patch_id: String },

    /// A patch was added.
    ///
    /// Emitted whenever a patch is created or loaded
    /// ([`ModularAgent::new_patch`], [`ModularAgent::add_patch`], their
    /// named variants, and `open_patch_from_file`).
    PatchAdded {
        patch_id: String,
        name: Option<String>,
    },

    /// A patch was removed.
    ///
    /// Emitted by [`ModularAgent::remove_patch`] after the patch and its
    /// modules have been torn down, so hosts can close any view of it.
    PatchRemoved {
        patch_id: String,
        name: Option<String>,
    },

    /// A patch started running.
    ///
    /// Emitted by [`ModularAgent::start_patch`] only on an actual transition,
    /// so starting an already-running patch produces no event.
    PatchStarted { patch_id: String },

    /// A patch stopped running.
    ///
    /// Emitted by [`ModularAgent::stop_patch`] only on an actual transition.
    /// Removing a patch emits [`ModularAgentEvent::PatchRemoved`] instead.
    PatchStopped { patch_id: String },

    /// A patch was renamed.
    ///
    /// Emitted by [`ModularAgent::rename_patch`]. `old_name` is `None` when
    /// the patch had no name before.
    PatchRenamed {
        patch_id: String,
        old_name: Option<String>,
        new_name: String,
    },

    /// A named patch was saved to disk.
    ///
    /// Emitted by `ModularAgent::save_patch` (feature `file`); unnamed patches
    /// produce no event.
    PatchSaved { patch_id: String, name: String },

    /// A value was written to a channel, by [`ModularAgent::write_channel`]
    /// or by an External Out / Local Out module.
    ///
    /// Emitted for every scope: a host that only deals with the process-wide
    /// channels checks `channel.scope`.
    ChannelUpdated { channel: ChannelKey, value: Value },
}

/// The queue depth of one connection, as reported by
/// [`ModularAgentEvent::QueueDepths`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueDepth {
    pub source: String,
    pub source_handle: String,
    pub target: String,
    pub target_handle: String,
    pub depth: usize,
    pub capacity: usize,
}

/// Applies a control message to a module. Returns `true` on a stop request.
async fn apply_control(
    module: &SharedModule,
    module_id: &str,
    token: &CancellationToken,
    message: ModuleMessage,
) -> bool {
    match message {
        ModuleMessage::Config { key, value } => {
            module
                .lock()
                .await
                .set_config(key, value)
                .unwrap_or_else(|e| {
                    log::error!("Config Error {}: {}", module_id, e);
                });
            false
        }
        ModuleMessage::Configs { configs } => {
            module
                .lock()
                .await
                .set_configs(configs)
                .unwrap_or_else(|e| {
                    log::error!("Configs Error {}: {}", module_id, e);
                });
            false
        }
        ModuleMessage::PatchStarted => {
            // Raced against the token like process(): a patch_started()
            // waiting on a full connection holds the module lock, which
            // stop_module needs.
            tokio::select! {
                biased;
                _ = token.cancelled() => {}
                r = async { module.lock().await.patch_started().await } => {
                    r.unwrap_or_else(|e| {
                        log::error!("Patch Started Error {}: {}", module_id, e);
                    });
                }
            }
            false
        }
        ModuleMessage::Stop => true,
    }
}

/// Applies every control message already queued. Returns `true` on a stop
/// request.
async fn drain_control(
    control: &mut mpsc::UnboundedReceiver<ModuleMessage>,
    module: &SharedModule,
    module_id: &str,
    token: &CancellationToken,
) -> bool {
    while let Ok(message) = control.try_recv() {
        if apply_control(module, module_id, token, message).await {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_context_tokens_are_not_evicted_at_prune_threshold() {
        let ma = ModularAgent::new();
        let tokens: Vec<_> = (0..=CONTEXT_TOKEN_PRUNE_THRESHOLD)
            .map(|ctx_id| ma.context_token(ctx_id))
            .collect();

        assert_eq!(tokens.len(), CONTEXT_TOKEN_PRUNE_THRESHOLD + 1);
        assert!(ma.abort_context(0));
        assert!(tokens[0].is_cancelled());
    }

    #[tokio::test]
    async fn event_forwarder_exits_when_receiver_is_dropped() {
        let ma = ModularAgent::new();
        let before = ma.tasks.len();

        let rx = ma.subscribe_to_event(|_| Some(()));
        assert_eq!(ma.tasks.len(), before + 1);

        // No event is ever emitted, so only `tx.closed()` can wake the forwarder.
        drop(rx);
        for _ in 0..100 {
            if ma.tasks.len() == before {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(ma.tasks.len(), before);
    }
}
