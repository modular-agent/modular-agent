//! Instances of the frames of a patch.
//!
//! A patch runs as the modules of its spec. A frame of the patch can have
//! any number of instances besides: each is a copy of the modules in the
//! frame, under runtime ids of their own. A module in no frame exists once
//! and serves every instance.
//!
//! A flow names its instance with the [`InstanceKey`] in its context. The key
//! is read in one place only: where a connection leads into a frame from
//! outside it. Everywhere else the connections of an instance lead to its own
//! modules, or out of the frame, so delivery needs no key.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::FnvIndexMap;
use crate::context::ModuleContext;
use crate::edge::Inlet;
use crate::error::{Error, Result};
use crate::id::new_id;
use crate::modular_agent::{ConnectionTarget, ModularAgent, QueueDepth};
use crate::spec::{ConnectionSpec, FrameSpec, ModuleSpec, PatchSpec};
use crate::trace::{TARGET, TraceNode, instance_label};
use crate::value::Value;

const DEFAULT_MAX_INSTANCES: usize = 256;
const DEFAULT_RELEASE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_SWEEP_INTERVAL: Duration = Duration::from_secs(30);
// Keeps the sweep from spinning on an idle timeout of zero.
const MIN_SWEEP_INTERVAL: Duration = Duration::from_millis(10);

/// How an instance comes to exist and how long it lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceLifetime {
    /// Named by a value, so that every flow carrying the same value reaches
    /// the same instance: one per conversation, per file, per device. Made
    /// when the first such flow arrives, released once its modules have
    /// processed nothing for the idle timeout
    /// ([`ModularAgent::set_instance_idle_timeout`]), and made again when
    /// the next such flow arrives.
    Persistent,

    /// Made by [`ModularAgent::create_scoped_instance`] under a key of its
    /// own, and released once nothing refers to that key any more: one per
    /// call, per request, per item.
    Scoped,
}

/// Identifies an instance within its frame.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstanceId {
    pub lifetime: InstanceLifetime,
    pub value: String,
}

/// Selects the instance of a frame that a flow belongs to.
///
/// A context carries at most one key, and the key belongs to one frame of
/// one patch: entering any other frame, the flow counts as having none.
///
/// The key of a [scoped](InstanceLifetime::Scoped) instance counts its
/// holders. Every context of a flow in the instance holds it, so the instance
/// lasts until the values still under way have been processed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstanceKey(Arc<KeyInner>);

#[derive(Debug, Serialize, Deserialize)]
struct KeyInner {
    patch_id: String,
    frame_id: String,

    #[serde(flatten)]
    id: InstanceId,

    /// Set on the key of a scoped instance made in this process; tells the
    /// reaper when the last holder is gone.
    #[serde(skip)]
    reaper: Option<mpsc::UnboundedSender<Reap>>,
}

impl KeyInner {
    fn place(&self) -> Place {
        Place {
            patch_id: self.patch_id.clone(),
            frame_id: self.frame_id.clone(),
            id: self.id.clone(),
        }
    }
}

impl Drop for KeyInner {
    fn drop(&mut self) {
        if let Some(reaper) = &self.reaper {
            // Fails only once the reaper is gone, at shutdown.
            let _ = reaper.send(Reap::Unreferenced(self.place()));
        }
    }
}

impl InstanceKey {
    pub(crate) fn persistent(patch_id: &str, frame_id: &str, value: String) -> Self {
        Self::uncounted(
            patch_id,
            frame_id,
            InstanceId {
                lifetime: InstanceLifetime::Persistent,
                value,
            },
        )
    }

    fn uncounted(patch_id: &str, frame_id: &str, id: InstanceId) -> Self {
        Self(Arc::new(KeyInner {
            patch_id: patch_id.to_string(),
            frame_id: frame_id.to_string(),
            id,
            reaper: None,
        }))
    }

    /// The patch the key belongs to.
    pub fn patch_id(&self) -> &str {
        &self.0.patch_id
    }

    /// The frame of that patch the key belongs to.
    pub fn frame_id(&self) -> &str {
        &self.0.frame_id
    }

    /// The instance the key selects in that frame.
    pub fn id(&self) -> &InstanceId {
        &self.0.id
    }

    fn is_of(&self, patch_id: &str, frame_id: &str) -> bool {
        self.0.patch_id == patch_id && self.0.frame_id == frame_id
    }
}

impl PartialEq for InstanceKey {
    fn eq(&self, other: &Self) -> bool {
        self.is_of(&other.0.patch_id, &other.0.frame_id) && self.0.id == other.0.id
    }
}

impl Eq for InstanceKey {}

/// Where an instance is: its frame, and the patch of that.
struct Place {
    patch_id: String,
    frame_id: String,
    id: InstanceId,
}

/// What a key or its issuer tells the reaper task.
enum Reap {
    /// The last holder of a scoped key is gone.
    Unreferenced(Place),

    /// The issuer dropped its [`ScopedInstance`].
    IssuerReleased(Place),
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
    /// is delivered to the instance where a connection leads into the
    /// instance's frame.
    pub fn enter(&self, ctx: &ModuleContext) -> ModuleContext {
        ctx.with_key(self.key.clone())
    }
}

impl Drop for ScopedInstance {
    fn drop(&mut self) {
        if let Some(reaper) = &self.key.0.reaper {
            let _ = reaper.send(Reap::IssuerReleased(self.key.0.place()));
        }
    }
}

/// An instance of a frame, as listed by
/// [`ModularAgent::get_patch_instances`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstanceInfo {
    /// Id of the frame the instance is one of.
    pub frame: String,

    pub id: InstanceId,

    /// Whether an instance made now would differ from this one: modules or
    /// connections were added to the patch or removed from it, a module was
    /// put into another frame, or a module's ports or `disabled` changed.
    /// The instance keeps running what it was made with.
    pub stale: bool,

    /// Node id -> id of the module that stands for the node in this
    /// instance.
    pub modules: FnvIndexMap<String, String>,
}

/// When the copies of an instance last processed a value, and how many are
/// processing one now. The module loops write it; the idle sweep reads it.
pub(crate) struct Activity {
    made: Instant,

    /// Milliseconds after `made`.
    last_ms: AtomicU64,
    busy: AtomicUsize,
}

impl Activity {
    fn new() -> Self {
        Self {
            made: Instant::now(),
            last_ms: AtomicU64::new(0),
            busy: AtomicUsize::new(0),
        }
    }

    fn touch(&self) {
        self.last_ms
            .store(self.made.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// Marks a copy as processing a value for as long as the result is kept.
    pub(crate) fn enter(self: &Arc<Self>) -> Active {
        self.touch();
        self.busy.fetch_add(1, Ordering::Relaxed);
        Active(self.clone())
    }

    /// How long ago a copy last processed a value. `None` while one does.
    fn idle_for(&self) -> Option<Duration> {
        if self.busy.load(Ordering::Relaxed) > 0 {
            return None;
        }
        let last = Duration::from_millis(self.last_ms.load(Ordering::Relaxed));
        Some(self.made.elapsed().saturating_sub(last))
    }
}

/// A copy processing a value. See [`Activity::enter`].
pub(crate) struct Active(Arc<Activity>);

impl Drop for Active {
    fn drop(&mut self) {
        // The time first: the sweep must not find the instance free with the
        // time of the value's arrival still in place.
        self.0.touch();
        self.0.busy.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What core keeps about a module outside the module's own lock, which
/// `process()` holds for as long as it runs.
struct Node {
    #[cfg(feature = "structured-execution")]
    def_name: String,
    inputs: Vec<String>,
    outputs: Vec<String>,
    patch_id: String,
    node_id: String,

    /// The frame the module is directly in. For a copy, the frame of its
    /// instance.
    frame: Option<String>,

    /// Set on a copy made for an instance.
    instance: Option<InstanceId>,

    /// The spec new instances copy: kept for the modules of the patch's
    /// spec that can be in a frame.
    spec: Option<ModuleSpec>,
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

    /// The queues of the connections that enter the instance from outside
    /// its frame, each made when the first value takes it, with the id of
    /// the module outside.
    boundary: Vec<(String, ConnectionTarget)>,

    /// Targets a missing-target warning has been logged for.
    warned: HashSet<String>,

    /// Cancelled when the instance is released.
    released: CancellationToken,

    activity: Arc<Activity>,
}

impl Instance {
    /// Whether the idle sweep may release the instance, which has the id
    /// `id`.
    fn is_idle(&self, id: &InstanceId, timeout: Duration) -> bool {
        id.lifetime == InstanceLifetime::Persistent
            && self.ready
            && self.activity.idle_for().is_some_and(|idle| idle >= timeout)
    }

    /// The key to put on a flow one of the instance's modules starts.
    fn key(&self, patch_id: &str, frame_id: &str, id: &InstanceId) -> InstanceKey {
        match self.key.upgrade() {
            Some(key) => InstanceKey(key),
            // The last holder has just gone and the instance is about to be
            // released; this key no longer keeps it.
            None => InstanceKey::uncounted(patch_id, frame_id, id.clone()),
        }
    }
}

/// What core keeps about a frame, and the instances of it.
#[derive(Default)]
struct Frame {
    /// The path to the key in a value entering the frame. Empty for a frame
    /// that reads none.
    key: Vec<String>,

    instances: FnvIndexMap<InstanceId, Instance>,
}

#[derive(Default)]
struct PatchInstances {
    running: bool,

    /// Counts the changes to the patch's structure.
    revision: u64,

    /// Held while an instance is made or released, so that a key gets one
    /// instance however many values arrive for it at once.
    creating: Arc<AsyncMutex<()>>,

    /// frame id -> the frame
    frames: FnvIndexMap<String, Frame>,
}

#[derive(Default)]
struct State {
    /// module id -> node
    nodes: FnvIndexMap<String, Node>,

    /// patch id -> its frames and their instances
    patches: FnvIndexMap<String, PatchInstances>,
}

/// Where delivery has to depart from the connections of the emitting module.
pub(crate) enum Route {
    /// Nowhere: deliver to the connections as they are.
    Direct,

    /// The instances for these keys have to be made first.
    Create(Vec<InstanceKey>),

    /// Deliver to these targets instead, each with the context that goes
    /// with it. The error is what the value could not be delivered for on
    /// one of the connections left out.
    Targets(Vec<(ConnectionTarget, ModuleContext)>, Option<Error>),
}

pub(crate) struct Instances {
    /// Number of instances in the process.
    live: AtomicUsize,
    max_per_patch: AtomicUsize,
    release_timeout_ms: AtomicU64,
    idle_timeout_ms: AtomicU64,

    /// Set once the idle sweep has been started.
    sweeping: AtomicBool,

    /// Number of modules in the process that are in a frame, copies
    /// included. Lets delivery skip the lock while no patch has any:
    /// without one no connection enters a frame and no flow starts in an
    /// instance.
    framed: AtomicUsize,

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
            idle_timeout_ms: AtomicU64::new(DEFAULT_IDLE_TIMEOUT.as_millis() as u64),
            sweeping: AtomicBool::new(false),
            framed: AtomicUsize::new(0),
            state: Default::default(),
            reaper: Default::default(),
        }
    }
}

/// The path a frame's `key` names: its dot-separated parts.
fn key_path(key: &str) -> Vec<String> {
    if key.is_empty() {
        return Vec::new();
    }
    key.split('.').map(str::to_string).collect()
}

/// The key `value` has at `path`, if it has one.
fn key_at(path: &[String], value: &Value) -> Result<Option<String>> {
    if path.is_empty() {
        return Ok(None);
    }
    let mut current = value.clone();
    for name in path {
        match current.get_prop(name) {
            Some(next) => current = next,
            None => return Ok(None),
        }
    }
    match &current {
        Value::Unit => Ok(None),
        Value::Integer(key) => Ok(Some(key.to_string())),
        _ => match current.as_str() {
            Some("") => Ok(None),
            Some(key) => Ok(Some(key.to_string())),
            None => Err(Error::InvalidValue(format!(
                "key at `{}`: not a string or an integer",
                path.join(".")
            ))),
        },
    }
}

impl ModularAgent {
    /// Sets how many instances the frames of a patch can have together
    /// (default: 256).
    ///
    /// At the limit, a value that would make a persistent instance is
    /// discarded with a warning, and
    /// [`create_scoped_instance`](Self::create_scoped_instance) fails. A
    /// persistent instance released for being idle
    /// ([`set_instance_idle_timeout`](Self::set_instance_idle_timeout)) no
    /// longer counts.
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

    /// Sets how long a persistent instance is kept after its modules last
    /// processed a value (default: 10 minutes). [`Duration::MAX`] keeps it
    /// until the patch stops.
    ///
    /// An instance one of whose modules is processing a value is never
    /// released, however long that takes. The next value for the key makes
    /// the instance again, from the frame as it is then: `Saved` fields come
    /// back, and whatever else the modules or the instance's channels held
    /// is gone. A value that arrives in the instant of the release is
    /// discarded with a warning.
    pub fn set_instance_idle_timeout(&self, timeout: Duration) {
        let ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        self.instances.idle_timeout_ms.store(ms, Ordering::Relaxed);
    }

    /// The instances of a patch's frames, frame by frame, oldest first.
    pub fn get_patch_instances(&self, patch_id: &str) -> Result<Vec<InstanceInfo>> {
        if !self.patches.lock().contains_key(patch_id) {
            return Err(Error::PatchNotFound(patch_id.to_string()));
        }
        let state = self.instances.state.lock();
        let Some(patch) = state.patches.get(patch_id) else {
            return Ok(Vec::new());
        };
        let mut infos = Vec::new();
        for (frame_id, frame) in &patch.frames {
            for (id, instance) in &frame.instances {
                if instance.ready {
                    infos.push(InstanceInfo {
                        frame: frame_id.clone(),
                        id: id.clone(),
                        stale: instance.revision != patch.revision,
                        modules: instance.modules.clone(),
                    });
                }
            }
        }
        Ok(infos)
    }

    /// What an instance of a frame runs, as a patch spec: its copies, under
    /// their own module ids, and the modules the patch has now outside the
    /// frame.
    ///
    /// The copies are the ones the instance was made with. One whose node
    /// has left the frame since is still listed, and a module put into the
    /// frame since is not, as the instance has no copy of it. A connection
    /// is listed when values travel on it between two listed modules.
    pub async fn get_instance_spec(
        &self,
        patch_id: &str,
        frame_id: &str,
        id: &InstanceId,
    ) -> Result<PatchSpec> {
        let mut spec = self
            .get_patch_spec(patch_id)
            .await
            .ok_or_else(|| Error::PatchNotFound(patch_id.to_string()))?;
        let copies = {
            let state = self.instances.state.lock();
            state
                .patches
                .get(patch_id)
                .and_then(|patch| patch.frames.get(frame_id))
                .and_then(|frame| frame.instances.get(id))
                .filter(|instance| instance.ready)
                .map(|instance| instance.modules.clone())
                .ok_or_else(|| Error::InstanceNotFound(id.value.clone()))?
        };

        let mut modules = Vec::with_capacity(spec.modules.len());
        let mut outside = HashSet::new();
        // id of a module in the frame -> id of the instance's copy of it,
        // which is where a value from outside the frame goes
        let mut entered = HashMap::new();
        let mut in_patch = HashSet::new();
        for module in std::mem::take(&mut spec.modules) {
            let in_frame = module.frame.as_deref() == Some(frame_id);
            match copies.get(&module.node_id) {
                Some(copy_id) => {
                    in_patch.insert(copy_id.as_str());
                    if let Some(copy) = self.get_module_spec(copy_id).await {
                        if in_frame {
                            entered.insert(module.id, copy_id.clone());
                        }
                        modules.push(ModuleSpec {
                            frame: Some(frame_id.to_string()),
                            ..copy
                        });
                    }
                }
                None if !in_frame => {
                    outside.insert(module.id.clone());
                    modules.push(module);
                }
                None => {}
            }
        }
        for copy_id in copies.values() {
            if !in_patch.contains(copy_id.as_str())
                && let Some(copy) = self.get_module_spec(copy_id).await
            {
                modules.push(ModuleSpec {
                    frame: Some(frame_id.to_string()),
                    ..copy
                });
            }
        }

        let mut connections = Vec::new();
        for connection in std::mem::take(&mut spec.connections) {
            if !outside.contains(&connection.source) {
                continue;
            }
            if outside.contains(&connection.target) {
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

    /// The frame the connections leaving `port` of a module lead into: the
    /// one their targets are in, and the module itself is not. `None` when
    /// they enter no frame, and [`Error::AmbiguousFrame`] when they enter
    /// more than one.
    ///
    /// This is the frame a module names an instance of for the values it
    /// sends from `port` ([`create_scoped_instance`](Self::create_scoped_instance),
    /// [`Module::keyed`](crate::Module::keyed)).
    pub fn target_frame(&self, module_id: &str, port: &str) -> Result<Option<String>> {
        let targets = self.connection_targets(module_id, Some(port));
        let state = self.instances.state.lock();
        let frame_of = |module_id: &str| {
            state
                .nodes
                .get(module_id)
                .and_then(|node| node.frame.as_deref())
        };
        let own = frame_of(module_id);
        let mut entered = None;
        for target in &targets {
            let frame = frame_of(&target.target);
            if frame.is_none() || frame == own {
                continue;
            }
            if entered.is_some_and(|entered| Some(entered) != frame) {
                return Err(Error::AmbiguousFrame(format!("{module_id}:{port}")));
            }
            entered = frame;
        }
        Ok(entered.map(str::to_string))
    }

    /// Makes an instance of a frame of a running patch under a new key, and
    /// starts it.
    ///
    /// Send values into it with the context [`ScopedInstance::enter`]
    /// returns. The instance is released once the returned handle and every
    /// context carrying the key are gone; a value that arrives for it
    /// afterwards is discarded.
    pub async fn create_scoped_instance(
        &self,
        patch_id: &str,
        frame_id: &str,
    ) -> Result<ScopedInstance> {
        let key = InstanceKey(Arc::new(KeyInner {
            patch_id: patch_id.to_string(),
            frame_id: frame_id.to_string(),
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
                "Patch {}: no instance of frame {} for key \"{}\": {}",
                key.patch_id(),
                key.frame_id(),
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
        let frame_id = key.frame_id();
        let id = key.id();
        let creating = self.creating_lock(patch_id);
        let _creating = creating.lock().await;

        let (primary, in_frame) = {
            let mut state = self.instances.state.lock();
            let State { nodes, patches } = &mut *state;
            let patch = patches.entry(patch_id.to_string()).or_default();
            let count: usize = patch
                .frames
                .values()
                .map(|frame| frame.instances.len())
                .sum();
            let frame = patch
                .frames
                .get_mut(frame_id)
                .ok_or_else(|| Error::FrameNotFound(frame_id.to_string()))?;
            if frame.instances.contains_key(id) {
                return Ok(());
            }
            if !patch.running {
                return Err(Error::PatchNotRunning(patch_id.to_string()));
            }
            let max = self.instances.max_per_patch.load(Ordering::Relaxed);
            if count >= max {
                return Err(Error::TooManyInstances(max));
            }
            frame.instances.insert(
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
                    activity: Arc::new(Activity::new()),
                },
            );
            self.instances.live.fetch_add(1, Ordering::Relaxed);
            if id.lifetime == InstanceLifetime::Persistent {
                self.start_idle_sweep();
            }

            let mut primary = Vec::new();
            let mut in_frame = HashSet::new();
            for (module_id, node) in nodes.iter().filter(|(_, node)| {
                node.patch_id == patch_id
                    && node.instance.is_none()
                    && node.frame.as_deref() == Some(frame_id)
            }) {
                in_frame.insert(module_id.clone());
                if let Some(spec) = &node.spec {
                    primary.push((module_id.clone(), spec.clone()));
                }
            }
            (primary, in_frame)
        };

        // primary module id -> id of its copy
        let mut copies = FnvIndexMap::default();
        let mut modules = FnvIndexMap::default();
        let mut to_start = Vec::new();
        for (primary_id, mut spec) in primary {
            spec.id = new_id();
            match self.add_module_internal(patch_id.to_string(), spec, Some(&key)) {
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
        self.copy_connections(&copies, &in_frame);

        if let Some(instance) = self
            .instances
            .state
            .lock()
            .instance_mut(patch_id, frame_id, id)
        {
            instance.modules = modules;
        }

        for module_id in &to_start {
            if let Err(e) = self.start_module_loop(module_id).await {
                log::error!("Failed to start module {}: {}", module_id, e);
            }
        }
        self.send_patch_started(to_start.iter().map(String::as_str));

        if let Some(instance) = self
            .instances
            .state
            .lock()
            .instance_mut(patch_id, frame_id, id)
        {
            instance.ready = true;
        }
        tracing::info!(
            target: TARGET,
            patch = patch_id,
            frame = frame_id,
            instance = instance_label(id),
            "instance created"
        );
        self.emit_patch_instances_changed(patch_id.to_string());
        Ok(())
    }

    /// Gives the copies the connections of the modules they were copied
    /// from. A connection between two copied modules gets a queue of its
    /// own; one that leaves the frame joins the queue of the connection it
    /// was copied from. `in_frame` is the modules of the frame in the
    /// patch's spec: a connection to one the instance has no copy of is
    /// left out.
    fn copy_connections(&self, copies: &FnvIndexMap<String, String>, in_frame: &HashSet<String>) {
        let mut connections = self.connections.lock();
        let mut inlets = self.inlets.lock();
        let mut copied = Vec::new();
        for (primary_id, copy_id) in copies {
            let Some(targets) = connections.get(primary_id) else {
                continue;
            };
            let targets: Vec<ConnectionTarget> = targets
                .iter()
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
                    None => (!in_frame.contains(&target.target)).then(|| {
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
    async fn release_instance(&self, place: &Place) {
        let creating = self.creating_lock(&place.patch_id);
        let _creating = creating.lock().await;
        self.teardown_instance(&place.patch_id, &place.frame_id, &place.id)
            .await;
    }

    async fn teardown_instance(&self, patch_id: &str, frame_id: &str, id: &InstanceId) {
        let instance = {
            let mut state = self.instances.state.lock();
            state
                .patches
                .get_mut(patch_id)
                .and_then(|patch| patch.frames.get_mut(frame_id))
                .and_then(|frame| frame.instances.shift_remove(id))
        };
        if let Some(instance) = instance {
            self.dismantle_instance(patch_id, frame_id, id, instance)
                .await;
        }
    }

    /// Finishes the release of an instance that has been taken out of its
    /// frame.
    async fn dismantle_instance(
        &self,
        patch_id: &str,
        frame_id: &str,
        id: &InstanceId,
        instance: Instance,
    ) {
        self.instances.live.fetch_sub(1, Ordering::Relaxed);
        instance.released.cancel();
        #[cfg(feature = "structured-execution")]
        self.finish_executions(patch_id, Some((frame_id, id))).await;
        for module_id in instance.modules.values() {
            if let Err(e) = self.remove_module_internal(module_id).await {
                log::error!("Failed to remove module {}: {}", module_id, e);
            }
        }
        self.remove_instance_channels(patch_id, frame_id, id);
        tracing::info!(
            target: TARGET,
            patch = patch_id,
            frame = frame_id,
            instance = instance_label(id),
            "instance released"
        );
        self.emit_patch_instances_changed(patch_id.to_string());
    }

    /// Starts the task that releases idle persistent instances, on first
    /// use.
    fn start_idle_sweep(&self) {
        if self.instances.sweeping.swap(true, Ordering::Relaxed) {
            return;
        }
        let ma = self.base();
        self.tasks.spawn(async move {
            loop {
                let pause =
                    (ma.instance_idle_timeout() / 4).clamp(MIN_SWEEP_INTERVAL, MAX_SWEEP_INTERVAL);
                tokio::select! {
                    _ = ma.shutdown_token.cancelled() => break,
                    _ = tokio::time::sleep(pause) => {}
                }
                ma.release_idle_instances().await;
            }
        });
    }

    fn instance_idle_timeout(&self) -> Duration {
        Duration::from_millis(self.instances.idle_timeout_ms.load(Ordering::Relaxed))
    }

    async fn release_idle_instances(&self) {
        if self.instances.live.load(Ordering::Relaxed) == 0 {
            return;
        }
        let timeout = self.instance_idle_timeout();
        let idle: Vec<Place> = {
            let state = self.instances.state.lock();
            let mut idle = Vec::new();
            for (patch_id, patch) in &state.patches {
                for (frame_id, frame) in &patch.frames {
                    for (id, instance) in &frame.instances {
                        if instance.is_idle(id, timeout) {
                            idle.push(Place {
                                patch_id: patch_id.clone(),
                                frame_id: frame_id.clone(),
                                id: id.clone(),
                            });
                        }
                    }
                }
            }
            idle
        };
        for place in &idle {
            let creating = self.creating_lock(&place.patch_id);
            let _creating = creating.lock().await;
            // Asked again: a copy may have taken a value since.
            let instance = {
                let mut state = self.instances.state.lock();
                state
                    .patches
                    .get_mut(&place.patch_id)
                    .and_then(|patch| patch.frames.get_mut(&place.frame_id))
                    .and_then(|frame| {
                        frame
                            .instances
                            .get(&place.id)
                            .is_some_and(|instance| instance.is_idle(&place.id, timeout))
                            .then(|| frame.instances.shift_remove(&place.id))
                            .flatten()
                    })
            };
            if let Some(instance) = instance {
                self.dismantle_instance(&place.patch_id, &place.frame_id, &place.id, instance)
                    .await;
            }
        }
    }

    /// The activity of the instance `module_id` is a copy of. `None` for a
    /// module of a patch's spec.
    pub(crate) fn instance_activity(&self, module_id: &str) -> Option<Arc<Activity>> {
        let state = self.instances.state.lock();
        let node = state.nodes.get(module_id)?;
        let id = node.instance.as_ref()?;
        state
            .patches
            .get(&node.patch_id)?
            .frames
            .get(node.frame.as_deref()?)?
            .instances
            .get(id)
            .map(|instance| instance.activity.clone())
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
        let instances: Vec<(String, InstanceId)> = {
            let state = self.instances.state.lock();
            state
                .patches
                .get(patch_id)
                .into_iter()
                .flat_map(|patch| &patch.frames)
                .flat_map(|(frame_id, frame)| {
                    frame
                        .instances
                        .keys()
                        .map(|id| (frame_id.clone(), id.clone()))
                })
                .collect()
        };
        for (frame_id, id) in &instances {
            self.teardown_instance(patch_id, frame_id, id).await;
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
                    Some(Reap::Unreferenced(place)) => {
                        let releaser = ma.clone();
                        ma.tasks.spawn(async move {
                            releaser.release_instance(&place).await;
                        });
                    }
                    Some(Reap::IssuerReleased(place)) => {
                        ma.release_after_timeout(place);
                    }
                    None => break,
                }
            }
        });
        tx
    }

    /// Releases an instance its issuer has let go of once the release
    /// timeout has passed, unless it is released before.
    fn release_after_timeout(&self, place: Place) {
        let released = {
            let mut state = self.instances.state.lock();
            state
                .instance_mut(&place.patch_id, &place.frame_id, &place.id)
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
                        place.patch_id,
                        place.id.value,
                        timeout
                    );
                    ma.release_instance(&place).await;
                }
            }
        });
    }

    // Frame mirror

    /// Records a frame of a patch: one just added, or one whose spec has
    /// changed.
    pub(crate) fn record_frame(&self, patch_id: &str, frame: &FrameSpec) {
        let mut state = self.instances.state.lock();
        state
            .patches
            .entry(patch_id.to_string())
            .or_default()
            .frames
            .entry(frame.id.clone())
            .or_default()
            .key = key_path(&frame.key);
    }

    /// Releases the instances of a frame that has been removed from its
    /// patch, and forgets the frame. No value reaches them any more: the
    /// modules that were in the frame are in another, or in none.
    pub(crate) async fn release_frame(&self, patch_id: &str, frame_id: &str) {
        let creating = self.creating_lock(patch_id);
        let _creating = creating.lock().await;
        let ids: Vec<InstanceId> = {
            let state = self.instances.state.lock();
            state
                .patches
                .get(patch_id)
                .and_then(|patch| patch.frames.get(frame_id))
                .map(|frame| frame.instances.keys().cloned().collect())
                .unwrap_or_default()
        };
        for id in &ids {
            self.teardown_instance(patch_id, frame_id, id).await;
        }
        let mut state = self.instances.state.lock();
        if let Some(patch) = state.patches.get_mut(patch_id) {
            patch.frames.shift_remove(frame_id);
        }
    }

    // Module mirror

    /// Resolve a single wired stream path without taking any module mutex.
    /// Unconnected filter outputs are allowed; branching, cycles and missing ends are not.
    #[cfg(feature = "structured-execution")]
    pub fn resolve_output_subflow(
        &self,
        source: &str,
        port: &str,
        return_definition: &str,
        queue_capacity: usize,
        max_values: usize,
    ) -> Result<crate::OutputSubflowCall> {
        let nodes = {
            let state = self.instances.state.lock();
            state
                .nodes
                .iter()
                .map(|(id, n)| {
                    (
                        id.clone(),
                        (
                            n.patch_id.clone(),
                            n.def_name.clone(),
                            n.inputs.clone(),
                            n.outputs.clone(),
                        ),
                    )
                })
                .collect::<HashMap<_, _>>()
        };
        let defs = self.get_module_definitions();
        let (patch, name, _, outputs) = nodes
            .get(source)
            .ok_or_else(|| Error::ModuleNotFound(source.into()))?;
        defs.get(name)
            .ok_or_else(|| Error::ModuleDefinitionNotFound(name.clone()))?;
        if !outputs.iter().any(|p| p == port) {
            return Err(Error::InvalidPin(port.into()));
        }
        let mut visited = HashSet::from([source.to_owned()]);
        let mut next = self.connection_targets(source, Some(port));
        loop {
            if next.len() != 1 {
                return Err(Error::ExecutionContract(
                    "body needs one connected path ending at Subflow Return".into(),
                ));
            }
            let target = next.pop().unwrap();
            if !visited.insert(target.target.clone()) {
                return Err(Error::ExecutionContract("subflow contains a cycle".into()));
            }
            let (target_patch, name, inputs, outputs) = nodes
                .get(&target.target)
                .ok_or_else(|| Error::ModuleNotFound(target.target.clone()))?;
            if target_patch != patch {
                return Err(Error::ExecutionContract("subflow leaves its patch".into()));
            }
            defs.get(name)
                .ok_or_else(|| Error::ModuleDefinitionNotFound(name.clone()))?;
            if !inputs.contains(&target.target_handle) {
                return Err(Error::InvalidPin(target.target_handle.clone()));
            }
            if name == return_definition {
                if !self.connection_targets(&target.target, None).is_empty() {
                    return Err(Error::ExecutionContract("Subflow Return.result is reserved for its caller; connect the caller's result to Display".into()));
                }
                return Ok(crate::OutputSubflowCall {
                    source: crate::SubflowPort::new(source, port),
                    outputs: vec![crate::SubflowPort::new(target.target, "result")],
                    queue_capacity,
                    max_values,
                });
            }
            next = self.connection_targets(&target.target, None);
            for edge in &next {
                if !outputs.contains(&edge.source_handle) {
                    return Err(Error::InvalidPin(edge.source_handle.clone()));
                }
            }
        }
    }

    /// Records a module that has just been added to a patch: one of the
    /// patch's spec, in `frame` or in none, or a copy made for `instance`.
    pub(crate) fn record_module(
        &self,
        patch_id: &str,
        spec: &ModuleSpec,
        frame: Option<&str>,
        instance: Option<&InstanceKey>,
    ) {
        let shared = self
            .defs
            .lock()
            .get(&spec.def_name)
            .is_some_and(|def| def.shared);
        let frame = instance.map(InstanceKey::frame_id).or(frame);
        let node = Node {
            #[cfg(feature = "structured-execution")]
            def_name: spec.def_name.clone(),
            inputs: spec.inputs.clone().unwrap_or_default(),
            outputs: spec.outputs.clone().unwrap_or_default(),
            patch_id: patch_id.to_string(),
            node_id: spec.node_id.clone(),
            frame: frame.map(str::to_string),
            instance: instance.map(|key| key.id().clone()),
            spec: (!shared && instance.is_none()).then(|| spec.clone()),
        };
        let mut state = self.instances.state.lock();
        if node.frame.is_some() {
            self.instances.framed.fetch_add(1, Ordering::Relaxed);
        }
        state.nodes.insert(spec.id.clone(), node);
    }

    /// Records the frame a module of a patch's spec has been put into.
    pub(crate) fn record_module_frame(&self, module_id: &str, frame: Option<&str>) {
        let mut state = self.instances.state.lock();
        let Some(node) = state.nodes.get_mut(module_id) else {
            return;
        };
        match (node.frame.is_some(), frame.is_some()) {
            (false, true) => {
                self.instances.framed.fetch_add(1, Ordering::Relaxed);
            }
            (true, false) => {
                self.instances.framed.fetch_sub(1, Ordering::Relaxed);
            }
            _ => {}
        }
        node.frame = frame.map(str::to_string);
    }

    /// The node ids of the modules the frame has now: those of the patch's
    /// spec that are in it.
    pub(crate) fn frame_node_ids(&self, patch_id: &str, frame_id: &str) -> Result<Vec<String>> {
        let state = self.instances.state.lock();
        let known = state
            .patches
            .get(patch_id)
            .is_some_and(|patch| patch.frames.contains_key(frame_id));
        if !known {
            return Err(Error::FrameNotFound(frame_id.to_string()));
        }
        Ok(state
            .nodes
            .values()
            .filter(|node| {
                node.patch_id == patch_id
                    && node.instance.is_none()
                    && node.frame.as_deref() == Some(frame_id)
            })
            .map(|node| node.node_id.clone())
            .collect())
    }

    /// Records a change to a module's spec. Called by the module itself,
    /// from every function that edits its spec.
    pub(crate) fn record_module_spec(&self, module_id: &str, spec: &ModuleSpec) {
        let mut state = self.instances.state.lock();
        if let Some(node) = state.nodes.get_mut(module_id) {
            node.inputs = spec.inputs.clone().unwrap_or_default();
            node.outputs = spec.outputs.clone().unwrap_or_default();
        }
        if let Some(node) = state.nodes.get_mut(module_id)
            && node.spec.is_some()
        {
            node.spec = Some(spec.clone());
        }
    }

    pub(crate) fn forget_module(&self, module_id: &str) {
        let mut entered = Vec::new();
        {
            let mut state = self.instances.state.lock();
            let Some(node) = state.nodes.swap_remove(module_id) else {
                return;
            };
            if node.frame.is_some() {
                self.instances.framed.fetch_sub(1, Ordering::Relaxed);
            }
            // The queues on which the module's values entered instances go
            // with it. A copy that sends into another frame is one of many:
            // every instance it is made for would leave its queues behind.
            if self.instances.live.load(Ordering::Relaxed) > 0
                && let Some(patch) = state.patches.get_mut(&node.patch_id)
            {
                for instance in patch
                    .frames
                    .values_mut()
                    .flat_map(|frame| frame.instances.values_mut())
                {
                    instance.boundary.retain(|(source, target)| {
                        if source == module_id {
                            entered.push(target.clone());
                        }
                        source != module_id
                    });
                }
            }
        }
        for target in &entered {
            self.detach_edge(target);
        }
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

    #[cfg(feature = "structured-execution")]
    pub(crate) fn with_execution_owner<T>(
        &self,
        patch_id: &str,
        ctx: &ModuleContext,
        register: impl FnOnce(Option<CancellationToken>) -> T,
    ) -> Result<T> {
        let Some(key) = ctx.key() else {
            return Ok(register(None));
        };
        if key.patch_id() != patch_id {
            return Err(Error::ExecutionContract(
                "execution instance belongs to another patch".into(),
            ));
        }
        let state = self.instances.state.lock();
        let token = state
            .patches
            .get(patch_id)
            .and_then(|p| p.frames.get(key.frame_id()))
            .and_then(|f| f.instances.get(key.id()))
            .map(|i| i.released.clone())
            .ok_or_else(|| Error::InstanceNotFound(format!("{:?}", key.id())))?;
        // Register before teardown can remove the instance and snapshot its work.
        let registered = register(Some(token));
        drop(state);
        Ok(registered)
    }

    #[cfg(feature = "structured-execution")]
    pub(crate) fn validate_execution_port(
        &self,
        scope: &crate::ExecutionScope,
        module: &str,
        port: &str,
        output: bool,
    ) -> Result<()> {
        if port.starts_with("config:") {
            return Err(Error::ExecutionContract(
                "streams cannot use config ports".into(),
            ));
        }
        let state = self.instances.state.lock();
        let node = state
            .nodes
            .get(module)
            .ok_or_else(|| Error::ModuleNotFound(module.into()))?;
        if node.patch_id != scope.inner.patch
            || (node.instance.is_some()
                && (node.instance != scope.inner.instance || node.frame != scope.inner.frame))
        {
            return Err(Error::ExecutionContract(
                "module is outside the execution owner".into(),
            ));
        }
        let ports = if output { &node.outputs } else { &node.inputs };
        if !ports.iter().any(|p| p == port) {
            return Err(Error::InvalidPin(port.into()));
        }
        drop(state);
        if !self
            .module_tokens
            .lock()
            .get(module)
            .is_some_and(|(_, token)| !token.is_cancelled())
        {
            return Err(Error::StreamDelivery("module is not running".into()));
        }
        Ok(())
    }

    /// Decides where `value`, which `source` emits with `ctx`, goes, given
    /// the connections leaving the port.
    ///
    /// A connection that leads into a frame from outside it — from no
    /// frame, or from another one — delivers to the instance of the frame
    /// that, in this order:
    ///
    /// 1. the value names, with what it has at the frame's `key` path;
    /// 2. the flow is already in, by the key in `ctx`;
    /// 3. is none, for a frame without a `key`: the modules of the patch's
    ///    spec take the value.
    ///
    /// A value none of these places is not delivered on that connection,
    /// and the route carries the error. Every other connection delivers as
    /// it is.
    ///
    /// With `create` unset, a value for a persistent instance that does not
    /// exist is discarded instead of asking for the instance to be made, as
    /// a value for a missing scoped instance always is.
    pub(crate) fn route(
        &self,
        source: &str,
        ctx: &ModuleContext,
        value: &Value,
        targets: &[ConnectionTarget],
        create: bool,
    ) -> Route {
        if self.instances.framed.load(Ordering::Relaxed) == 0 {
            return Route::Direct;
        }
        let mut state = self.instances.state.lock();
        let State { nodes, patches } = &mut *state;
        let Some(node) = nodes.get(source) else {
            return Route::Direct;
        };
        let Some(patch) = patches.get_mut(&node.patch_id) else {
            return Route::Direct;
        };
        let patch_id = node.patch_id.as_str();

        // A flow a copy starts itself runs in the copy's instance.
        let stamp = match (&node.frame, &node.instance) {
            (Some(frame_id), Some(id))
                if !ctx.key().is_some_and(|key| key.is_of(patch_id, frame_id)) =>
            {
                patch
                    .frames
                    .get(frame_id)
                    .and_then(|frame| frame.instances.get(id))
                    .map(|instance| instance.key(patch_id, frame_id, id))
            }
            _ => None,
        };
        let entered = |target: &ConnectionTarget| {
            let frame = nodes.get(&target.target)?.frame.as_deref()?;
            (node.frame.as_deref() != Some(frame)).then_some(frame)
        };
        if stamp.is_none() && !targets.iter().any(|target| entered(target).is_some()) {
            return Route::Direct;
        }
        let ctx = match stamp {
            Some(key) => ctx.with_key(key),
            None => ctx.clone(),
        };

        let mut routed = Vec::with_capacity(targets.len());
        let mut to_create: Vec<InstanceKey> = Vec::new();
        let mut missing = Vec::new();
        let mut failed = None;
        for target in targets {
            let frame = entered(target)
                .and_then(|frame_id| Some((frame_id, patch.frames.get_mut(frame_id)?)));
            let Some((frame_id, frame)) = frame else {
                routed.push((target.clone(), ctx.clone()));
                continue;
            };
            let key = match key_at(&frame.key, value) {
                Ok(Some(value)) => InstanceKey::persistent(patch_id, frame_id, value),
                Ok(None) => match ctx.key().filter(|key| key.is_of(patch_id, frame_id)) {
                    Some(key) => key.clone(),
                    None if frame.key.is_empty() => {
                        routed.push((target.clone(), ctx.clone()));
                        continue;
                    }
                    None => {
                        failed.get_or_insert_with(|| Error::FrameKeyMissing {
                            frame: frame_id.to_string(),
                            path: frame.key.join("."),
                        });
                        continue;
                    }
                },
                Err(e) => {
                    failed.get_or_insert(e);
                    continue;
                }
            };

            let instance = frame
                .instances
                .get_mut(key.id())
                .filter(|instance| instance.ready);
            let Some(instance) = instance else {
                // Only a persistent instance is made here. A scoped one is
                // made by its issuer, so a value that outlives it cannot
                // bring it back.
                if create && key.id().lifetime == InstanceLifetime::Persistent {
                    if !to_create.contains(&key) {
                        to_create.push(key);
                    }
                } else if !missing.contains(&key) {
                    missing.push(key);
                }
                continue;
            };

            let node_id = &nodes[&target.target].node_id;
            let Some(module_id) = instance.modules.get(node_id) else {
                // The node was added, or put into the frame, after the
                // instance was made.
                if instance.warned.insert(node_id.clone()) {
                    log::warn!(
                        "Patch {}: instance \"{}\" of frame {} has no module for node {}; values sent to it from {} are discarded",
                        patch_id,
                        key.id().value,
                        frame_id,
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
            routed.push((entry, ctx.with_key(key)));
        }

        // The caller makes the instances and asks again, which is when the
        // values that still have none are reported.
        if !to_create.is_empty() {
            return Route::Create(to_create);
        }
        for key in &missing {
            log::warn!(
                "Patch {}: discarded a value for instance \"{}\" of frame {}, which does not exist",
                patch_id,
                key.id().value,
                key.frame_id()
            );
        }
        Route::Targets(routed, failed)
    }

    /// Called when a connection turned a value away because its queue is
    /// closed. Warns, once per instance and target, when the value came
    /// from an instance whose target is gone from the patch: the instance
    /// runs the definition it was made from, which the patch has since left.
    pub(crate) fn note_closed(&self, source: &str, target: &ConnectionTarget) {
        if self.instances.live.load(Ordering::Relaxed) == 0 {
            return;
        }
        let (patch_id, frame_id, id, primary) = {
            let state = self.instances.state.lock();
            let Some(node) = state.nodes.get(source) else {
                return;
            };
            let (Some(frame_id), Some(id)) = (&node.frame, &node.instance) else {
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
            (node.patch_id.clone(), frame_id.clone(), id.clone(), primary)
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
        if let Some(instance) = state.instance_mut(&patch_id, &frame_id, &id)
            && instance.warned.insert(target.target.clone())
        {
            log::warn!(
                "Patch {}: instance \"{}\" of frame {} sends to module {}, which the patch no longer has or connects; the values are discarded",
                patch_id,
                id.value,
                frame_id,
                target.target
            );
        }
    }

    /// The depth changes of the queues that enter instances from outside
    /// their frames, which are not in the connection map.
    pub(crate) fn boundary_depth_changes(&self) -> Vec<QueueDepth> {
        if self.instances.live.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let state = self.instances.state.lock();
        let mut depths = Vec::new();
        for instance in state
            .patches
            .values()
            .flat_map(|patch| patch.frames.values())
            .flat_map(|frame| frame.instances.values())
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
    fn instance_mut(
        &mut self,
        patch_id: &str,
        frame_id: &str,
        id: &InstanceId,
    ) -> Option<&mut Instance> {
        self.patches
            .get_mut(patch_id)?
            .frames
            .get_mut(frame_id)?
            .instances
            .get_mut(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_survives_serialization_with_its_context() {
        let ctx =
            ModuleContext::new().with_key(InstanceKey::persistent("p1", "f1", "thread-7".into()));
        let json = serde_json::to_value(&ctx).unwrap();
        assert_eq!(
            json["key"],
            serde_json::json!({
                "patch_id": "p1",
                "frame_id": "f1",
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
            frame_id: "f1".into(),
            id: InstanceId {
                lifetime: InstanceLifetime::Scoped,
                value: "1".into(),
            },
            reaper: Some(tx),
        }));
        let ctx = ModuleContext::new().with_key(key.clone());
        let scoped = ScopedInstance { key };

        drop(scoped);
        assert!(matches!(rx.try_recv(), Ok(Reap::IssuerReleased(_))));
        assert!(rx.try_recv().is_err());

        // A copy restored from serialized form is not a holder.
        let restored: ModuleContext =
            serde_json::from_value(serde_json::to_value(&ctx).unwrap()).unwrap();
        drop(ctx.clone());
        assert!(rx.try_recv().is_err());
        drop(ctx);
        assert!(matches!(rx.try_recv(), Ok(Reap::Unreferenced(_))));
        drop(restored);
        assert!(rx.try_recv().is_err());
    }
}
