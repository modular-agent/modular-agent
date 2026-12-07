//! Instances of a patch.
//!
//! A patch runs as its primary instance — the modules of its spec — plus any
//! number of further instances, each a copy of the patch's per-instance
//! modules under runtime ids of their own. A shared module exists once and
//! serves every instance.
//!
//! Which modules are per-instance follows from the connections. A port is on
//! the shared side or on the instance side: the ports of a shared type are on
//! the shared side, except the ones its definition puts on the instance side
//! (the output of Enter Instance, the input of Exit Instance, both ports of
//! Custom Tool). A module of any other type is per-instance when it is
//! connected to an instance-side port, directly or through other such
//! modules, and shared otherwise. A connection that joins a per-instance
//! module to a shared-side port is invalid: it stays in the patch, and
//! delivers nothing.
//!
//! A flow names its instance with the [`InstanceKey`] in its context. The key
//! is read in one place only: where a connection leads from a shared module
//! to a per-instance one. Everywhere else the connections of an instance lead
//! to its own modules, so delivery needs no key.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::FnvIndexMap;
use crate::context::ModuleContext;
use crate::edge::Inlet;
use crate::error::{Error, Result};
use crate::id::new_id;
use crate::modular_agent::{ConnectionTarget, ModularAgent, QueueDepth};
use crate::spec::{ConnectionSpec, ModuleSpec, PatchSpec};
use crate::trace::{TARGET, TraceNode, instance_label};

const DEFAULT_MAX_INSTANCES: usize = 256;
const DEFAULT_RELEASE_TIMEOUT: Duration = Duration::from_secs(30);

/// How an instance comes to exist and how long it lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceLifetime {
    /// Named by a value, so that every flow carrying the same value reaches
    /// the same instance: one per conversation, per file, per device. Made
    /// when the first such flow arrives, and kept until the patch stops.
    Persistent,

    /// Made by [`ModularAgent::create_scoped_instance`] under a key of its
    /// own, and released once nothing refers to that key any more: one per
    /// call, per request, per item.
    Scoped,
}

/// Identifies an instance within its patch.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstanceId {
    pub lifetime: InstanceLifetime,
    pub value: String,
}

/// Selects the instance of a patch that a flow belongs to.
///
/// A context carries at most one key, and the key belongs to one patch: in
/// any other patch the flow counts as having none, and runs in the primary
/// instance.
///
/// The key of a [scoped](InstanceLifetime::Scoped) instance counts its
/// holders. Every context of a flow in the instance holds it, so the instance
/// lasts until the values still under way have been processed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstanceKey(Arc<KeyInner>);

#[derive(Debug, Serialize, Deserialize)]
struct KeyInner {
    patch_id: String,

    #[serde(flatten)]
    id: InstanceId,

    /// Set on the key of a scoped instance made in this process; tells the
    /// reaper when the last holder is gone.
    #[serde(skip)]
    reaper: Option<mpsc::UnboundedSender<Reap>>,
}

impl Drop for KeyInner {
    fn drop(&mut self) {
        if let Some(reaper) = &self.reaper {
            // Fails only once the reaper is gone, at shutdown.
            let _ = reaper.send(Reap::Unreferenced {
                patch_id: self.patch_id.clone(),
                id: self.id.clone(),
            });
        }
    }
}

impl InstanceKey {
    pub(crate) fn persistent(patch_id: &str, value: String) -> Self {
        Self::uncounted(
            patch_id,
            InstanceId {
                lifetime: InstanceLifetime::Persistent,
                value,
            },
        )
    }

    fn uncounted(patch_id: &str, id: InstanceId) -> Self {
        Self(Arc::new(KeyInner {
            patch_id: patch_id.to_string(),
            id,
            reaper: None,
        }))
    }

    /// The patch the key belongs to.
    pub fn patch_id(&self) -> &str {
        &self.0.patch_id
    }

    /// The instance the key selects in that patch.
    pub fn id(&self) -> &InstanceId {
        &self.0.id
    }
}

impl PartialEq for InstanceKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.patch_id == other.0.patch_id && self.0.id == other.0.id
    }
}

impl Eq for InstanceKey {}

/// What a key or its issuer tells the reaper task.
enum Reap {
    /// The last holder of a scoped key is gone.
    Unreferenced { patch_id: String, id: InstanceId },

    /// The issuer dropped its [`ScopedInstance`].
    IssuerReleased { patch_id: String, id: InstanceId },
}

/// The issuer's hold on an instance made by
/// [`ModularAgent::create_scoped_instance`].
///
/// Keep it for as long as the result of the work is awaited. Once it is
/// dropped the instance is released as soon as no value is under way in it,
/// and after the release timeout
/// ([`ModularAgent::set_instance_release_timeout`]) at the latest.
pub struct ScopedInstance {
    key: InstanceKey,
}

impl ScopedInstance {
    pub fn id(&self) -> &InstanceId {
        self.key.id()
    }

    /// Returns `ctx` carrying the key of this instance. A value sent with it
    /// is delivered to the instance where a connection leads from a shared
    /// module to a per-instance one.
    pub fn enter(&self, ctx: &ModuleContext) -> ModuleContext {
        ctx.with_key(self.key.clone())
    }
}

impl Drop for ScopedInstance {
    fn drop(&mut self) {
        if let Some(reaper) = &self.key.0.reaper {
            let _ = reaper.send(Reap::IssuerReleased {
                patch_id: self.key.0.patch_id.clone(),
                id: self.key.0.id.clone(),
            });
        }
    }
}

/// An instance of a patch, as listed by
/// [`ModularAgent::get_patch_instances`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstanceInfo {
    pub id: InstanceId,

    /// Whether an instance made now would differ from this one: modules or
    /// connections were added to the patch or removed from it, or a module's
    /// ports or `disabled` changed. The instance keeps running what it was
    /// made with.
    pub stale: bool,

    /// Node id -> id of the module that stands for the node in this
    /// instance.
    pub modules: FnvIndexMap<String, String>,
}

/// Which side the modules of a patch are on, as worked out from its
/// connections by [`ModularAgent::get_patch_sides`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PatchSides {
    /// Ids of the modules that are copied for each instance. Every other
    /// module of the patch is shared.
    pub per_instance: Vec<String>,

    /// The connections that join a per-instance module to a shared-side
    /// port. They stay in the patch and deliver nothing: a value sent on
    /// one is discarded.
    pub invalid_connections: Vec<ConnectionSpec>,
}

/// What core keeps about a module outside the module's own lock, which
/// `process()` holds for as long as it runs.
struct Node {
    patch_id: String,
    node_id: String,

    /// Set on a node of a shared type: its ports on the instance side.
    /// `None` on a node that takes the side of what it is connected to.
    shared: Option<InstancePorts>,

    /// Set on a copy made for an instance.
    instance: Option<InstanceId>,

    /// The spec new instances copy: kept for the modules of a primary
    /// instance that can be per-instance.
    spec: Option<ModuleSpec>,
}

impl Node {
    /// Whether this is one of the modules that mark where the instances of
    /// a patch begin and end.
    fn is_boundary(&self) -> bool {
        self.instance.is_none()
            && self
                .shared
                .as_ref()
                .is_some_and(|ports| !ports.inputs.is_empty() || !ports.outputs.is_empty())
    }
}

/// The ports a shared type has on the instance side.
#[derive(Clone, Default)]
struct InstancePorts {
    inputs: Vec<String>,
    outputs: Vec<String>,
}

/// What one end of a connection says about the side the other end is on.
enum End<'a> {
    /// A module that takes the side of what it is connected to.
    Follows(&'a str),
    Instance,
    Shared,
}

/// A connection that joins a per-instance module to a shared-side port.
struct InvalidConnection {
    source_handle: String,
    target: String,
    target_handle: String,

    /// Whether the warning for a value discarded on it has been logged.
    warned: bool,
}

impl InvalidConnection {
    fn is(&self, target: &ConnectionTarget) -> bool {
        self.target == target.target
            && self.source_handle == target.source_handle
            && self.target_handle == target.target_handle
    }
}

/// The sides of a patch's modules, worked out from its connections.
#[derive(Default)]
struct Sides {
    /// The [`Instances::structure`] this was worked out at.
    structure: u64,

    /// The modules of the primary instance that are copied for each
    /// instance.
    per_instance: HashSet<String>,

    /// source module id -> its invalid connections
    invalid: HashMap<String, Vec<InvalidConnection>>,
}

impl Sides {
    fn work_out(
        nodes: &FnvIndexMap<String, Node>,
        connections: &FnvIndexMap<String, Vec<ConnectionTarget>>,
        patch_id: &str,
        structure: u64,
        previous: &Sides,
    ) -> Self {
        let end = |module_id: &str, port: &str, output: bool| -> Option<End<'_>> {
            let (module_id, node) = nodes.get_key_value(module_id)?;
            Some(match &node.shared {
                None => End::Follows(module_id),
                Some(ports) => {
                    let instance_side = if output {
                        &ports.outputs
                    } else {
                        &ports.inputs
                    };
                    if instance_side.iter().any(|name| name == port) {
                        End::Instance
                    } else {
                        End::Shared
                    }
                }
            })
        };

        let mut adjacent: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut reached: Vec<&str> = Vec::new();
        // Connections between a shared-side port and a module whose side is
        // not known yet, with that module.
        let mut undecided = Vec::new();
        let mut invalid = Vec::new();
        for (source, node) in nodes {
            if node.patch_id != patch_id || node.instance.is_some() {
                continue;
            }
            for target in connections.get(source).into_iter().flatten() {
                let ends = (
                    end(source, &target.source_handle, true),
                    end(&target.target, &target.target_handle, false),
                );
                // An end core has no module for: its definition is not
                // registered.
                let (Some(from), Some(to)) = ends else {
                    continue;
                };
                match (from, to) {
                    (End::Follows(a), End::Follows(b)) => {
                        adjacent.entry(a).or_default().push(b);
                        adjacent.entry(b).or_default().push(a);
                    }
                    (End::Follows(module), End::Instance)
                    | (End::Instance, End::Follows(module)) => reached.push(module),
                    (End::Follows(module), End::Shared) | (End::Shared, End::Follows(module)) => {
                        undecided.push((module, source, target));
                    }
                    (End::Instance, End::Shared) | (End::Shared, End::Instance) => {
                        invalid.push((source, target));
                    }
                    (End::Instance, End::Instance) | (End::Shared, End::Shared) => {}
                }
            }
        }

        let mut per_instance: HashSet<String> = HashSet::new();
        while let Some(module) = reached.pop() {
            if per_instance.insert(module.to_string()) {
                reached.extend(adjacent.get(module).into_iter().flatten());
            }
        }
        invalid.extend(
            undecided
                .into_iter()
                .filter(|(module, _, _)| per_instance.contains(*module))
                .map(|(_, source, target)| (source, target)),
        );

        let mut sides = Sides {
            structure,
            per_instance,
            invalid: HashMap::new(),
        };
        for (source, target) in invalid {
            // A connection already warned about is not warned about again
            // because something else in the patch changed.
            let warned = previous.invalid.get(source).is_some_and(|connections| {
                connections
                    .iter()
                    .any(|connection| connection.warned && connection.is(target))
            });
            sides
                .invalid
                .entry(source.clone())
                .or_default()
                .push(InvalidConnection {
                    source_handle: target.source_handle.clone(),
                    target: target.target.clone(),
                    target_handle: target.target_handle.clone(),
                    warned,
                });
        }
        sides
    }

    /// The sides as a host gets them, in the order of `nodes`.
    fn to_public(&self, nodes: &FnvIndexMap<String, Node>) -> PatchSides {
        let mut sides = PatchSides::default();
        for module_id in nodes.keys() {
            if self.per_instance.contains(module_id) {
                sides.per_instance.push(module_id.clone());
            }
            for connection in self.invalid.get(module_id).into_iter().flatten() {
                sides.invalid_connections.push(ConnectionSpec {
                    source: module_id.clone(),
                    source_handle: connection.source_handle.clone(),
                    target: connection.target.clone(),
                    target_handle: connection.target_handle.clone(),
                    ..Default::default()
                });
            }
        }
        sides
    }
}

struct Instance {
    /// Holds the key of a persistent instance. A scoped instance must not
    /// hold its own key: it lives only as long as others do.
    _keep: Option<InstanceKey>,
    key: Weak<KeyInner>,

    /// The patch's revision when the instance was made.
    revision: u64,

    /// Set once the modules have been started. Until then values for the
    /// instance wait for [`PatchInstances::creating`].
    ready: bool,

    /// node id -> module id
    modules: FnvIndexMap<String, String>,

    /// The queues of the connections that enter the instance from shared
    /// modules, each made when the first value takes it, with the id of the
    /// shared module.
    boundary: Vec<(String, ConnectionTarget)>,

    /// Targets a missing-target warning has been logged for.
    warned: HashSet<String>,

    /// Cancelled when the instance is released.
    released: CancellationToken,
}

impl Instance {
    /// The key to put on a flow one of the instance's modules starts.
    fn key(&self, patch_id: &str, id: &InstanceId) -> InstanceKey {
        match self.key.upgrade() {
            Some(key) => InstanceKey(key),
            // The last holder has just gone and the instance is about to be
            // released; this key no longer keeps it.
            None => InstanceKey::uncounted(patch_id, id.clone()),
        }
    }
}

#[derive(Default)]
struct PatchInstances {
    running: bool,

    /// Counts the changes to the patch's structure.
    revision: u64,

    /// Held while an instance is made or released, so that a key gets one
    /// instance however many values arrive for it at once.
    creating: Arc<AsyncMutex<()>>,

    sides: Sides,

    instances: FnvIndexMap<InstanceId, Instance>,
}

impl PatchInstances {
    /// Brings [`sides`](Self::sides) up to date with the patch's modules
    /// and connections.
    fn refresh_sides(
        &mut self,
        nodes: &FnvIndexMap<String, Node>,
        connections: &Mutex<FnvIndexMap<String, Vec<ConnectionTarget>>>,
        patch_id: &str,
        structure: u64,
    ) {
        if self.sides.structure != structure {
            self.sides =
                Sides::work_out(nodes, &connections.lock(), patch_id, structure, &self.sides);
        }
    }
}

#[derive(Default)]
struct State {
    /// module id -> node
    nodes: FnvIndexMap<String, Node>,

    /// patch id -> its instances, the primary one excepted
    patches: FnvIndexMap<String, PatchInstances>,
}

/// Where delivery has to depart from the connections of the emitting module.
pub(crate) enum Route {
    /// Nowhere: deliver to the connections as they are.
    Direct,

    /// The flow was started by a module of an instance: it gets this key.
    Stamp(InstanceKey),

    /// Deliver to these targets instead.
    Targets(Vec<ConnectionTarget>),

    /// The instance for this key has to be made first.
    Create(InstanceKey),
}

pub(crate) struct Instances {
    /// Number of instances in the process, the primary ones excepted.
    live: AtomicUsize,
    max_per_patch: AtomicUsize,
    release_timeout_ms: AtomicU64,

    /// Number of modules in the process with a port on the instance side.
    /// Lets delivery skip the lock while no patch has any: without one no
    /// module is per-instance and no connection is invalid.
    boundaries: AtomicUsize,

    /// Counts the changes to the modules and connections of primary
    /// instances, which is what the sides of a patch follow from. Raised
    /// after the change, so that sides worked out at the current count have
    /// seen it.
    structure: AtomicU64,

    /// Lock order: may be held while taking `connections` or `inlets`;
    /// never taken while `connections`, `inlets` or `module_txs` is held.
    state: Mutex<State>,

    reaper: Mutex<Option<mpsc::UnboundedSender<Reap>>>,
}

impl Default for Instances {
    fn default() -> Self {
        Self {
            live: AtomicUsize::new(0),
            max_per_patch: AtomicUsize::new(DEFAULT_MAX_INSTANCES),
            release_timeout_ms: AtomicU64::new(DEFAULT_RELEASE_TIMEOUT.as_millis() as u64),
            boundaries: AtomicUsize::new(0),
            // Ahead of the count in a `Sides` that has not been worked out.
            structure: AtomicU64::new(1),
            state: Default::default(),
            reaper: Default::default(),
        }
    }
}

impl ModularAgent {
    /// Sets how many instances a patch can have besides its primary one
    /// (default: 256).
    ///
    /// At the limit, a value that would make a persistent instance is
    /// discarded with a warning, and
    /// [`create_scoped_instance`](Self::create_scoped_instance) fails.
    pub fn set_max_instances(&self, max: usize) {
        self.instances.max_per_patch.store(max, Ordering::Relaxed);
    }

    /// Sets how long a scoped instance can outlive its [`ScopedInstance`]
    /// (default: 30 seconds).
    ///
    /// The instance is normally released when the last context carrying its
    /// key is dropped. A module that keeps contexts (to cancel the previous
    /// flow, to buffer values) never drops it, so the instance is released
    /// after this long whatever still refers to it.
    pub fn set_instance_release_timeout(&self, timeout: Duration) {
        self.instances
            .release_timeout_ms
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    /// The instances of a patch, the primary one excepted, oldest first.
    pub fn get_patch_instances(&self, patch_id: &str) -> Result<Vec<InstanceInfo>> {
        if !self.patches.lock().contains_key(patch_id) {
            return Err(Error::PatchNotFound(patch_id.to_string()));
        }
        let state = self.instances.state.lock();
        let Some(patch) = state.patches.get(patch_id) else {
            return Ok(Vec::new());
        };
        Ok(patch
            .instances
            .iter()
            .filter(|(_, instance)| instance.ready)
            .map(|(id, instance)| InstanceInfo {
                id: id.clone(),
                stale: instance.revision != patch.revision,
                modules: instance.modules.clone(),
            })
            .collect())
    }

    /// The modules of a patch that are copied for each instance, and the
    /// connections that join one of them to a shared-side port.
    ///
    /// Between the modules of a patch's instances and its shared modules, a
    /// value passes through a module with a port on the instance side (Enter
    /// Instance, Exit Instance, Custom Tool).
    pub fn get_patch_sides(&self, patch_id: &str) -> Result<PatchSides> {
        if !self.patches.lock().contains_key(patch_id) {
            return Err(Error::PatchNotFound(patch_id.to_string()));
        }
        let structure = self.instances.structure.load(Ordering::Acquire);
        let mut state = self.instances.state.lock();
        let State { nodes, patches } = &mut *state;
        let patch = patches.entry(patch_id.to_string()).or_default();
        patch.refresh_sides(nodes, &self.connections, patch_id, structure);
        Ok(patch.sides.to_public(nodes))
    }

    /// What an instance of a patch runs, as a patch spec: its copies, under
    /// their own module ids, and the shared modules the patch has now.
    ///
    /// The copies are the ones the instance was made with. One whose node
    /// has left the patch since is still listed, and a per-instance module
    /// added since is not, as the instance has no copy of it. A connection
    /// is listed when values travel on it between two listed modules, which
    /// leaves out the invalid ones ([`get_patch_sides`](Self::get_patch_sides)).
    pub async fn get_instance_spec(&self, patch_id: &str, id: &InstanceId) -> Result<PatchSpec> {
        let mut spec = self
            .get_patch_spec(patch_id)
            .await
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let structure = self.instances.structure.load(Ordering::Acquire);
        let (copies, sides) = {
            let mut state = self.instances.state.lock();
            let State { nodes, patches } = &mut *state;
            let patch = patches.entry(patch_id.to_string()).or_default();
            let copies = patch
                .instances
                .get(id)
                .filter(|instance| instance.ready)
                .map(|instance| instance.modules.clone())
                .ok_or_else(|| Error::InstanceNotFound(id.value.clone()))?;
            patch.refresh_sides(nodes, &self.connections, patch_id, structure);
            (copies, patch.sides.to_public(nodes))
        };
        let per_instance: HashSet<&str> = sides.per_instance.iter().map(String::as_str).collect();

        let mut modules = Vec::with_capacity(spec.modules.len());
        let mut shared = HashSet::new();
        // id of a per-instance module -> id of the instance's copy of it,
        // which is where a value from a shared module goes
        let mut entered = HashMap::new();
        let mut in_patch = HashSet::new();
        for module in std::mem::take(&mut spec.modules) {
            match copies.get(&module.node_id) {
                Some(copy_id) => {
                    in_patch.insert(copy_id.as_str());
                    if let Some(copy) = self.get_module_spec(copy_id).await {
                        if per_instance.contains(module.id.as_str()) {
                            entered.insert(module.id, copy_id.clone());
                        }
                        modules.push(copy);
                    }
                }
                None if !per_instance.contains(module.id.as_str()) => {
                    shared.insert(module.id.clone());
                    modules.push(module);
                }
                None => {}
            }
        }
        for copy_id in copies.values() {
            if !in_patch.contains(copy_id.as_str())
                && let Some(copy) = self.get_module_spec(copy_id).await
            {
                modules.push(copy);
            }
        }

        let mut connections = Vec::new();
        for connection in std::mem::take(&mut spec.connections) {
            if !shared.contains(&connection.source)
                || sides.invalid_connections.contains(&connection)
            {
                continue;
            }
            if shared.contains(&connection.target) {
                connections.push(connection);
            } else if let Some(copy_id) = entered.get(&connection.target) {
                connections.push(ConnectionSpec {
                    target: copy_id.clone(),
                    ..connection
                });
            }
        }
        {
            let listed: HashSet<&str> = modules.iter().map(|module| module.id.as_str()).collect();
            let live = self.connections.lock();
            for copy_id in copies.values() {
                for target in live.get(copy_id).into_iter().flatten() {
                    if listed.contains(target.target.as_str()) {
                        connections.push(ConnectionSpec {
                            source: copy_id.clone(),
                            source_handle: target.source_handle.clone(),
                            target: target.target.clone(),
                            target_handle: target.target_handle.clone(),
                            ..Default::default()
                        });
                    }
                }
            }
        }

        spec.modules = modules;
        spec.connections = connections;
        Ok(spec)
    }

    /// Makes an instance of a running patch under a new key, and starts it.
    ///
    /// Send values into it with the context [`ScopedInstance::enter`]
    /// returns. The instance is released once the returned handle and every
    /// context carrying the key are gone; a value that arrives for it
    /// afterwards is discarded.
    pub async fn create_scoped_instance(&self, patch_id: &str) -> Result<ScopedInstance> {
        let key = InstanceKey(Arc::new(KeyInner {
            patch_id: patch_id.to_string(),
            id: InstanceId {
                lifetime: InstanceLifetime::Scoped,
                value: new_id(),
            },
            reaper: Some(self.reaper()),
        }));
        self.create_instance_detached(key.clone()).await?;
        Ok(ScopedInstance { key })
    }

    /// Makes the persistent instance `key` selects unless it exists, and
    /// waits until it can take values.
    pub(crate) async fn ensure_instance(&self, key: &InstanceKey) {
        if let Err(e) = self.create_instance_detached(key.clone()).await {
            log::warn!(
                "Patch {}: no instance for key \"{}\": {}",
                key.patch_id(),
                key.id().value,
                e
            );
        }
    }

    /// Runs [`create_instance`](Self::create_instance) in a task of its own.
    ///
    /// The caller is usually a module's `process()`, which is dropped where
    /// it stands when the module is stopped; an instance must not be left
    /// half made.
    async fn create_instance_detached(&self, key: InstanceKey) -> Result<()> {
        let ma = self.base();
        self.tasks
            .spawn(async move { ma.create_instance(key).await })
            .await
            .map_err(|e| Error::Other(format!("instance creation failed: {e}")))?
    }

    async fn create_instance(&self, key: InstanceKey) -> Result<()> {
        let patch_id = key.patch_id();
        let id = key.id();
        let creating = self.creating_lock(patch_id);
        let _creating = creating.lock().await;

        let structure = self.instances.structure.load(Ordering::Acquire);
        let (primary, shared, invalid) = {
            let mut state = self.instances.state.lock();
            let State { nodes, patches } = &mut *state;
            let patch = patches.entry(patch_id.to_string()).or_default();
            if patch.instances.contains_key(id) {
                return Ok(());
            }
            if !patch.running {
                return Err(Error::PatchNotRunning(patch_id.to_string()));
            }
            let max = self.instances.max_per_patch.load(Ordering::Relaxed);
            if patch.instances.len() >= max {
                return Err(Error::TooManyInstances(max));
            }
            patch.instances.insert(
                id.clone(),
                Instance {
                    _keep: (id.lifetime == InstanceLifetime::Persistent).then(|| key.clone()),
                    key: Arc::downgrade(&key.0),
                    revision: patch.revision,
                    ready: false,
                    modules: Default::default(),
                    boundary: Vec::new(),
                    warned: HashSet::new(),
                    released: CancellationToken::new(),
                },
            );
            self.instances.live.fetch_add(1, Ordering::Relaxed);

            patch.refresh_sides(nodes, &self.connections, patch_id, structure);
            let mut primary = Vec::new();
            let mut shared = HashSet::new();
            for (module_id, node) in nodes
                .iter()
                .filter(|(_, node)| node.patch_id == patch_id && node.instance.is_none())
            {
                if !patch.sides.per_instance.contains(module_id) {
                    shared.insert(module_id.clone());
                } else if let Some(spec) = &node.spec {
                    primary.push((module_id.clone(), spec.clone()));
                }
            }
            // source module id -> the targets of its invalid connections
            let invalid: HashMap<String, Vec<ConnectionTarget>> = patch
                .sides
                .invalid
                .iter()
                .map(|(source, connections)| {
                    let targets = connections
                        .iter()
                        .map(|connection| ConnectionTarget {
                            target: connection.target.clone(),
                            source_handle: connection.source_handle.clone(),
                            target_handle: connection.target_handle.clone(),
                            edge: None,
                        })
                        .collect();
                    (source.clone(), targets)
                })
                .collect();
            (primary, shared, invalid)
        };

        // primary module id -> id of its copy
        let mut copies = FnvIndexMap::default();
        let mut modules = FnvIndexMap::default();
        let mut to_start = Vec::new();
        for (primary_id, mut spec) in primary {
            spec.id = new_id();
            match self.add_module_internal(patch_id.to_string(), spec, Some(id)) {
                Ok(copy) => {
                    if !copy.disabled {
                        to_start.push(copy.id.clone());
                    }
                    modules.insert(copy.node_id, copy.id.clone());
                    copies.insert(primary_id, copy.id);
                }
                Err(e) => log::error!(
                    "Failed to copy module {} for an instance: {}",
                    primary_id,
                    e
                ),
            }
        }
        self.copy_connections(&copies, &shared, &invalid);

        if let Some(instance) = self.instances.state.lock().instance_mut(patch_id, id) {
            instance.modules = modules;
        }

        for module_id in &to_start {
            if let Err(e) = self.start_module_loop(module_id).await {
                log::error!("Failed to start module {}: {}", module_id, e);
            }
        }
        self.send_patch_started(to_start.iter().map(String::as_str));

        if let Some(instance) = self.instances.state.lock().instance_mut(patch_id, id) {
            instance.ready = true;
        }
        tracing::info!(
            target: TARGET,
            patch = patch_id,
            instance = instance_label(id),
            "instance created"
        );
        self.emit_patch_instances_changed(patch_id.to_string());
        Ok(())
    }

    /// Gives the copies the connections of the modules they were copied
    /// from. A connection between two copied modules gets a queue of its
    /// own; one that leads to a shared module joins the queue of the
    /// connection it was copied from, unless it is invalid.
    fn copy_connections(
        &self,
        copies: &FnvIndexMap<String, String>,
        shared: &HashSet<String>,
        invalid: &HashMap<String, Vec<ConnectionTarget>>,
    ) {
        let mut connections = self.connections.lock();
        let mut inlets = self.inlets.lock();
        let mut copied = Vec::new();
        for (primary_id, copy_id) in copies {
            let Some(targets) = connections.get(primary_id) else {
                continue;
            };
            let invalid = invalid.get(primary_id);
            let targets: Vec<ConnectionTarget> = targets
                .iter()
                .filter(|target| {
                    !invalid.is_some_and(|invalid| {
                        invalid.iter().any(|other| {
                            other.target == target.target
                                && other.source_handle == target.source_handle
                                && other.target_handle == target.target_handle
                        })
                    })
                })
                .filter_map(|target| match copies.get(&target.target) {
                    Some(copy_target) => Some(ConnectionTarget {
                        target: copy_target.clone(),
                        edge: target.edge.as_ref().map(|edge| {
                            inlets
                                .entry(copy_target.clone())
                                .or_insert_with(|| Arc::new(Inlet::new()))
                                .attach(
                                    target.target_handle.clone(),
                                    edge.policy(),
                                    edge.capacity(),
                                )
                        }),
                        ..target.clone()
                    }),
                    None => shared.contains(&target.target).then(|| {
                        if let Some(edge) = &target.edge {
                            edge.add_feeder();
                        }
                        target.clone()
                    }),
                })
                .collect();
            if !targets.is_empty() {
                copied.push((copy_id.clone(), targets));
            }
        }
        connections.extend(copied);
    }

    /// Releases an instance: stops its modules and forgets them, their
    /// connections and the instance's channels.
    pub(crate) async fn release_instance(&self, patch_id: &str, id: &InstanceId) {
        let creating = self.creating_lock(patch_id);
        let _creating = creating.lock().await;
        self.teardown_instance(patch_id, id).await;
    }

    async fn teardown_instance(&self, patch_id: &str, id: &InstanceId) {
        let instance = {
            let mut state = self.instances.state.lock();
            state
                .patches
                .get_mut(patch_id)
                .and_then(|patch| patch.instances.shift_remove(id))
        };
        let Some(instance) = instance else {
            return;
        };
        self.instances.live.fetch_sub(1, Ordering::Relaxed);
        instance.released.cancel();
        for module_id in instance.modules.values() {
            if let Err(e) = self.remove_module_internal(module_id).await {
                log::error!("Failed to remove module {}: {}", module_id, e);
            }
        }
        self.remove_instance_channels(patch_id, id);
        tracing::info!(
            target: TARGET,
            patch = patch_id,
            instance = instance_label(id),
            "instance released"
        );
        self.emit_patch_instances_changed(patch_id.to_string());
    }

    pub(crate) fn set_instances_running(&self, patch_id: &str) {
        let mut state = self.instances.state.lock();
        state
            .patches
            .entry(patch_id.to_string())
            .or_default()
            .running = true;
    }

    /// Stops making instances for a patch and releases the ones it has.
    pub(crate) async fn release_instances(&self, patch_id: &str) {
        let creating = {
            let mut state = self.instances.state.lock();
            let Some(patch) = state.patches.get_mut(patch_id) else {
                return;
            };
            patch.running = false;
            patch.creating.clone()
        };
        let _creating = creating.lock().await;
        let ids: Vec<InstanceId> = {
            let state = self.instances.state.lock();
            state
                .patches
                .get(patch_id)
                .map(|patch| patch.instances.keys().cloned().collect())
                .unwrap_or_default()
        };
        for id in &ids {
            self.teardown_instance(patch_id, id).await;
        }
    }

    pub(crate) fn forget_patch_instances(&self, patch_id: &str) {
        self.instances.state.lock().patches.swap_remove(patch_id);
    }

    pub(crate) fn bump_patch_revision(&self, patch_id: &str) {
        let mut state = self.instances.state.lock();
        state
            .patches
            .entry(patch_id.to_string())
            .or_default()
            .revision += 1;
    }

    fn creating_lock(&self, patch_id: &str) -> Arc<AsyncMutex<()>> {
        let mut state = self.instances.state.lock();
        state
            .patches
            .entry(patch_id.to_string())
            .or_default()
            .creating
            .clone()
    }

    /// The channel to the task that releases scoped instances, started on
    /// first use.
    fn reaper(&self) -> mpsc::UnboundedSender<Reap> {
        let mut reaper = self.instances.reaper.lock();
        if let Some(reaper) = &*reaper {
            return reaper.clone();
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        *reaper = Some(tx.clone());

        let ma = self.base();
        self.tasks.spawn(async move {
            loop {
                let reap = tokio::select! {
                    _ = ma.shutdown_token.cancelled() => break,
                    reap = rx.recv() => reap,
                };
                match reap {
                    Some(Reap::Unreferenced { patch_id, id }) => {
                        let releaser = ma.clone();
                        ma.tasks.spawn(async move {
                            releaser.release_instance(&patch_id, &id).await;
                        });
                    }
                    Some(Reap::IssuerReleased { patch_id, id }) => {
                        ma.release_after_timeout(patch_id, id);
                    }
                    None => break,
                }
            }
        });
        tx
    }

    /// Releases an instance its issuer has let go of once the release
    /// timeout has passed, unless it is released before.
    fn release_after_timeout(&self, patch_id: String, id: InstanceId) {
        let released = {
            let mut state = self.instances.state.lock();
            state
                .instance_mut(&patch_id, &id)
                .map(|instance| instance.released.clone())
        };
        let Some(released) = released else {
            return;
        };
        let timeout =
            Duration::from_millis(self.instances.release_timeout_ms.load(Ordering::Relaxed));
        let ma = self.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                _ = released.cancelled() => {}
                _ = ma.shutdown_token.cancelled() => {}
                _ = tokio::time::sleep(timeout) => {
                    log::warn!(
                        "Patch {}: releasing instance {} with its key still held, {:?} after its issuer let go",
                        patch_id,
                        id.value,
                        timeout
                    );
                    ma.release_instance(&patch_id, &id).await;
                }
            }
        });
    }

    // Module mirror

    /// Records a module that has just been added to a patch.
    pub(crate) fn record_module(
        &self,
        patch_id: &str,
        spec: &ModuleSpec,
        instance: Option<&InstanceId>,
    ) {
        let shared = self
            .defs
            .lock()
            .get(&spec.def_name)
            .filter(|def| def.shared)
            .map(|def| InstancePorts {
                inputs: def.instance_inputs.clone(),
                outputs: def.instance_outputs.clone(),
            });
        let node = Node {
            patch_id: patch_id.to_string(),
            node_id: spec.node_id.clone(),
            spec: (shared.is_none() && instance.is_none()).then(|| spec.clone()),
            shared,
            instance: instance.cloned(),
        };
        let mut state = self.instances.state.lock();
        if node.is_boundary() {
            self.instances.boundaries.fetch_add(1, Ordering::Relaxed);
        }
        state.nodes.insert(spec.id.clone(), node);
        if instance.is_none() {
            self.note_structure_changed();
        }
    }

    /// The node ids of the modules the patch has now: those of its primary
    /// instance.
    pub(crate) fn primary_node_ids(&self, patch_id: &str) -> Vec<String> {
        self.instances
            .state
            .lock()
            .nodes
            .values()
            .filter(|node| node.patch_id == patch_id && node.instance.is_none())
            .map(|node| node.node_id.clone())
            .collect()
    }

    /// Records a change to a module's spec. Called by the module itself,
    /// from every function that edits its spec.
    pub(crate) fn record_module_spec(&self, module_id: &str, spec: &ModuleSpec) {
        let mut state = self.instances.state.lock();
        if let Some(node) = state.nodes.get_mut(module_id)
            && node.spec.is_some()
        {
            node.spec = Some(spec.clone());
        }
    }

    pub(crate) fn forget_module(&self, module_id: &str) {
        let mut state = self.instances.state.lock();
        let Some(node) = state.nodes.swap_remove(module_id) else {
            return;
        };
        if node.is_boundary() {
            self.instances.boundaries.fetch_sub(1, Ordering::Relaxed);
        }
        if node.instance.is_none() {
            self.note_structure_changed();
        }
    }

    /// Called after a module or a connection of a primary instance has been
    /// added or removed.
    pub(crate) fn note_structure_changed(&self) {
        self.instances.structure.fetch_add(1, Ordering::Release);
    }

    /// Whether the module is a copy made for an instance.
    pub(crate) fn is_instance_copy(&self, module_id: &str) -> bool {
        let state = self.instances.state.lock();
        state
            .nodes
            .get(module_id)
            .is_some_and(|node| node.instance.is_some())
    }

    /// Where a module is, for the records of its execution.
    pub(crate) fn trace_node(&self, module_id: &str) -> TraceNode {
        let Some((patch, node, instance)) = ({
            let state = self.instances.state.lock();
            state.nodes.get(module_id).map(|node| {
                (
                    node.patch_id.clone(),
                    node.node_id.clone(),
                    node.instance.as_ref().map(instance_label),
                )
            })
        }) else {
            return TraceNode::default();
        };
        let patch_name = self
            .patch_names
            .lock()
            .iter()
            .find(|(_, id)| **id == patch)
            .map(|(name, _)| name.clone());
        TraceNode {
            patch,
            patch_name,
            node,
            instance,
        }
    }

    // Delivery

    /// Decides where a value `source` emits with `ctx` goes, given the
    /// connections leaving the port.
    ///
    /// With `create` unset, a value for a persistent instance that does not
    /// exist is discarded instead of asking for the instance to be made, as
    /// a value for a missing scoped instance always is.
    pub(crate) fn route(
        &self,
        source: &str,
        ctx: &ModuleContext,
        targets: &[ConnectionTarget],
        create: bool,
    ) -> Route {
        if self.instances.boundaries.load(Ordering::Relaxed) == 0 {
            return Route::Direct;
        }
        let structure = self.instances.structure.load(Ordering::Acquire);
        let mut state = self.instances.state.lock();
        let State { nodes, patches } = &mut *state;
        let Some(node) = nodes.get(source) else {
            return Route::Direct;
        };
        // Looked up by index: an invalid connection delivers nothing even in
        // a patch nothing has recorded an instance, a run or an edit for.
        let patch = match patches.get_index_of(&node.patch_id) {
            Some(index) => &mut patches[index],
            None => patches.entry(node.patch_id.clone()).or_default(),
        };
        let own_key = ctx.key().filter(|key| key.patch_id() == node.patch_id);

        if let Some(id) = &node.instance {
            // The connections of a copy already lead to its own instance.
            // What is left to do is to mark a flow the copy started itself.
            if own_key.is_some() {
                return Route::Direct;
            }
            return patch.instances.get(id).map_or(Route::Direct, |instance| {
                Route::Stamp(instance.key(&node.patch_id, id))
            });
        }

        patch.refresh_sides(nodes, &self.connections, &node.patch_id, structure);
        let PatchInstances {
            sides, instances, ..
        } = patch;
        let Sides {
            per_instance,
            invalid,
            ..
        } = sides;

        // The key is read where a value passes from a shared module to a
        // per-instance one, whether into an input or into a config.
        let enters_instance =
            |target: &ConnectionTarget| per_instance.contains(target.target.as_str());
        let key = own_key.filter(|_| !per_instance.contains(source));
        let invalid = invalid.get_mut(source);
        if invalid.is_none() && !(key.is_some() && targets.iter().any(enters_instance)) {
            return Route::Direct;
        }

        let mut valid: Vec<&ConnectionTarget> = Vec::with_capacity(targets.len());
        match invalid {
            None => valid.extend(targets),
            Some(invalid) => {
                for target in targets {
                    let Some(connection) =
                        invalid.iter_mut().find(|connection| connection.is(target))
                    else {
                        valid.push(target);
                        continue;
                    };
                    if !std::mem::replace(&mut connection.warned, true) {
                        log::warn!(
                            "Patch {}: the connection {}:{} -> {}:{} joins a per-instance module to a shared one; values sent on it are discarded",
                            node.patch_id,
                            source,
                            target.source_handle,
                            target.target,
                            target.target_handle
                        );
                    }
                }
            }
        }
        let key = match key {
            Some(key) if valid.iter().any(|target| enters_instance(target)) => key,
            _ => return Route::Targets(valid.into_iter().cloned().collect()),
        };

        let instance = instances
            .get_mut(key.id())
            .filter(|instance| instance.ready);
        let Some(instance) = instance else {
            // Only a persistent instance is made here. A scoped one is made
            // by its issuer, so a value that outlives it cannot bring it
            // back.
            if create && key.id().lifetime == InstanceLifetime::Persistent {
                return Route::Create(key.clone());
            }
            log::warn!(
                "Patch {}: discarded a value for instance \"{}\", which does not exist",
                node.patch_id,
                key.id().value
            );
            return Route::Targets(
                valid
                    .into_iter()
                    .filter(|target| !enters_instance(target))
                    .cloned()
                    .collect(),
            );
        };

        let mut routed = Vec::with_capacity(valid.len());
        for target in valid {
            if !enters_instance(target) {
                routed.push(target.clone());
                continue;
            }
            let node_id = &nodes[&target.target].node_id;
            let Some(module_id) = instance.modules.get(node_id) else {
                // The node was added, or became per-instance, after the
                // instance was made.
                if instance.warned.insert(node_id.clone()) {
                    log::warn!(
                        "Patch {}: instance \"{}\" has no module for node {}; values sent to it from {} are discarded",
                        node.patch_id,
                        key.id().value,
                        node_id,
                        source
                    );
                }
                continue;
            };
            let existing = instance.boundary.iter().find(|(from, entry)| {
                from == source
                    && entry.target == *module_id
                    && entry.source_handle == target.source_handle
                    && entry.target_handle == target.target_handle
            });
            let entry = match existing {
                Some((_, entry)) => entry.clone(),
                None => {
                    let entry = ConnectionTarget {
                        target: module_id.clone(),
                        edge: target.edge.as_ref().map(|edge| {
                            self.inlets
                                .lock()
                                .entry(module_id.clone())
                                .or_insert_with(|| Arc::new(Inlet::new()))
                                .attach(
                                    target.target_handle.clone(),
                                    edge.policy(),
                                    edge.capacity(),
                                )
                        }),
                        ..target.clone()
                    };
                    instance.boundary.push((source.to_string(), entry.clone()));
                    entry
                }
            };
            routed.push(entry);
        }
        Route::Targets(routed)
    }

    /// Called when a connection turned a value away because its queue is
    /// closed. Warns, once per instance and target, when the value came
    /// from an instance whose target is gone from the patch: the instance
    /// runs the definition it was made from, which the patch has since left.
    pub(crate) fn note_closed(&self, source: &str, target: &ConnectionTarget) {
        if self.instances.live.load(Ordering::Relaxed) == 0 {
            return;
        }
        let (patch_id, id, primary) = {
            let state = self.instances.state.lock();
            let Some(node) = state.nodes.get(source) else {
                return;
            };
            let Some(id) = &node.instance else {
                return;
            };
            // A copy of the same instance: stopped or disabled, not gone.
            if state
                .nodes
                .get(&target.target)
                .is_some_and(|target| target.instance.is_some())
            {
                return;
            }
            let primary = state
                .nodes
                .iter()
                .find(|(_, other)| {
                    other.patch_id == node.patch_id
                        && other.instance.is_none()
                        && other.node_id == node.node_id
                })
                .map(|(module_id, _)| module_id.clone());
            (node.patch_id.clone(), id.clone(), primary)
        };
        // Still connected in the patch: the target is only not running.
        let connected = primary.is_some_and(|primary| {
            self.connections
                .lock()
                .get(&primary)
                .is_some_and(|targets| {
                    targets.iter().any(|other| {
                        other.target == target.target
                            && other.source_handle == target.source_handle
                            && other.target_handle == target.target_handle
                    })
                })
        });
        if connected {
            return;
        }
        let mut state = self.instances.state.lock();
        if let Some(instance) = state.instance_mut(&patch_id, &id)
            && instance.warned.insert(target.target.clone())
        {
            log::warn!(
                "Patch {}: instance \"{}\" sends to module {}, which the patch no longer has or connects; the values are discarded",
                patch_id,
                id.value,
                target.target
            );
        }
    }

    /// The depth changes of the queues that enter instances from shared
    /// modules, which are not in the connection map.
    pub(crate) fn boundary_depth_changes(&self) -> Vec<QueueDepth> {
        if self.instances.live.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let state = self.instances.state.lock();
        let mut depths = Vec::new();
        for instance in state
            .patches
            .values()
            .flat_map(|patch| patch.instances.values())
        {
            for (source, target) in &instance.boundary {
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
        depths
    }
}

impl State {
    fn instance_mut(&mut self, patch_id: &str, id: &InstanceId) -> Option<&mut Instance> {
        self.patches.get_mut(patch_id)?.instances.get_mut(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_survives_serialization_with_its_context() {
        let ctx = ModuleContext::new().with_key(InstanceKey::persistent("p1", "thread-7".into()));
        let json = serde_json::to_value(&ctx).unwrap();
        assert_eq!(
            json["key"],
            serde_json::json!({
                "patch_id": "p1",
                "lifetime": "persistent",
                "value": "thread-7",
            })
        );

        let restored: ModuleContext = serde_json::from_value(json).unwrap();
        assert_eq!(restored.key(), ctx.key());

        let unkeyed = serde_json::to_value(ModuleContext::new()).unwrap();
        assert!(unkeyed.get("key").is_none());
    }

    #[tokio::test]
    async fn a_scoped_key_reports_its_last_holder_and_its_issuer() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let key = InstanceKey(Arc::new(KeyInner {
            patch_id: "p1".into(),
            id: InstanceId {
                lifetime: InstanceLifetime::Scoped,
                value: "1".into(),
            },
            reaper: Some(tx),
        }));
        let ctx = ModuleContext::new().with_key(key.clone());
        let scoped = ScopedInstance { key };

        drop(scoped);
        assert!(matches!(rx.try_recv(), Ok(Reap::IssuerReleased { .. })));
        assert!(rx.try_recv().is_err());

        // A copy restored from serialized form is not a holder.
        let restored: ModuleContext =
            serde_json::from_value(serde_json::to_value(&ctx).unwrap()).unwrap();
        drop(ctx.clone());
        assert!(rx.try_recv().is_err());
        drop(ctx);
        assert!(matches!(rx.try_recv(), Ok(Reap::Unreferenced { .. })));
        drop(restored);
        assert!(rx.try_recv().is_err());
    }
}
