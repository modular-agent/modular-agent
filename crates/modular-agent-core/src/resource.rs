use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::marker::PhantomData;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::error::Result;
use crate::modular_agent::ModularAgent;

type CloseFn<R> = Box<dyn FnOnce(R) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// How a resource made by [`ModularAgent::resource_with`] ends. The options of
/// the caller that makes the resource apply; a caller that joins it has no say.
pub struct ResourceOptions<R> {
    idle: Duration,
    close: Option<CloseFn<R>>,
}

impl<R> Default for ResourceOptions<R> {
    fn default() -> Self {
        Self {
            idle: Duration::ZERO,
            close: None,
        }
    }
}

impl<R> ResourceOptions<R> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps the resource this long after its last user is gone, for a user
    /// that comes back. `Duration::MAX` keeps it until
    /// [`ModularAgent::shutdown`].
    pub fn idle(mut self, idle: Duration) -> Self {
        self.idle = idle;
        self
    }

    /// Closes the resource with `close` instead of dropping it. The key stays
    /// taken until `close` returns, so the next user of the key waits for it.
    pub fn close<F, Fut>(mut self, close: F) -> Self
    where
        F: FnOnce(R) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.close = Some(Box::new(move |value| Box::pin(close(value))));
        self
    }
}

/// A share of a resource held by [`ModularAgent`] under a key: a client, a
/// connection, an open device. The resource is released when the last share
/// of it is dropped.
pub struct Resource<R> {
    inner: Arc<Inner<R>>,
}

impl<R> Resource<R> {
    /// Takes the resource off its key, so that the next caller makes a new
    /// one instead of joining this one. For a resource that has ended by
    /// itself, such as a connection the other side closed. Those who hold it
    /// keep it, and it is released when the last of them is gone.
    pub fn retire(&self) {
        self.inner.home.retire(self.inner.id);
    }
}

impl<R> Deref for Resource<R> {
    type Target = R;

    fn deref(&self) -> &R {
        // `.expect()`: the value is taken only in `Inner::drop`, which runs
        // after the last `Resource` is gone.
        self.inner
            .value
            .as_ref()
            .expect("a resource outlives its handles")
    }
}

impl<R> Drop for Resource<R> {
    fn drop(&mut self) {
        self.inner.home.release(self.inner.id);
    }
}

struct Inner<R> {
    id: u64,
    value: Option<R>,
    idle: Duration,
    home: Box<dyn Home>,
    // Where the resource was made: `drop` may run on a thread without a runtime.
    runtime: Handle,
    ending: Mutex<Ending<R>>,
}

struct Ending<R> {
    close: Option<CloseFn<R>>,
    /// The hold on the resource's slot, given up once the resource is closed.
    slot: Option<Box<dyn Any + Send>>,
}

impl<R> Drop for Inner<R> {
    fn drop(&mut self) {
        let ending = self.ending.get_mut();
        let slot = ending.slot.take();
        match (ending.close.take(), self.value.take()) {
            (Some(close), Some(value)) => {
                let closing = close(value);
                self.runtime.spawn(async move {
                    closing.await;
                    drop(slot);
                });
            }
            (_, value) => {
                drop(value);
                drop(slot);
            }
        }
    }
}

/// What a resource does on its slot without knowing the type of its key.
trait Home: Send + Sync {
    /// One share fewer.
    fn release(&self, id: u64);
    fn retire(&self, id: u64);
}

struct Keyed<K, R> {
    resources: Weak<Resources>,
    key: K,
    _resource: PhantomData<fn() -> R>,
}

impl<K, R> Home for Keyed<K, R>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    R: Send + Sync + 'static,
{
    fn release(&self, id: u64) {
        let Some(resources) = self.resources.upgrade() else {
            return;
        };
        let released = resources.with_slots(|slots: &mut Slots<K, R>| {
            let Some(Slot::Ready(entry)) = slots.get_mut(&self.key) else {
                return None;
            };
            if entry.inner.id != id {
                return None;
            }
            entry.users -= 1;
            if entry.users > 0 {
                return None;
            }
            let idle = entry.inner.idle;
            if idle.is_zero() {
                return vacate(&resources, slots, &self.key);
            }
            if idle != Duration::MAX {
                entry.idle_gen += 1;
                let idle_gen = entry.idle_gen;
                let (weak, key) = (self.resources.clone(), self.key.clone());
                let timer = entry.inner.runtime.spawn(async move {
                    tokio::time::sleep(idle).await;
                    if let Some(resources) = weak.upgrade() {
                        expire::<K, R>(&resources, &key, id, idle_gen);
                    }
                });
                entry.idle_timer = Some(timer.abort_handle());
            }
            None
        });
        // Outside the lock, as everywhere: dropping the last reference closes
        // the resource, and that takes the lock again.
        drop(released);
    }

    fn retire(&self, id: u64) {
        let Some(resources) = self.resources.upgrade() else {
            return;
        };
        let retired = resources.with_slots(|slots: &mut Slots<K, R>| {
            let current =
                matches!(slots.get(&self.key), Some(Slot::Ready(entry)) if entry.inner.id == id);
            if current {
                slots.remove(&self.key)
            } else {
                None
            }
        });
        drop(retired);
    }
}

/// Releases a resource whose idle time is over, unless it has been used since.
fn expire<K, R>(resources: &Arc<Resources>, key: &K, id: u64, idle_gen: u64)
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    R: Send + Sync + 'static,
{
    let expired = resources.with_slots(|slots: &mut Slots<K, R>| {
        let due = matches!(
            slots.get(key),
            Some(Slot::Ready(entry))
                if entry.inner.id == id && entry.users == 0 && entry.idle_gen == idle_gen
        );
        if due {
            vacate(resources, slots, key)
        } else {
            None
        }
    });
    drop(expired);
}

type Slots<K, R> = HashMap<K, Slot<R>>;

enum Slot<R> {
    /// A resource is being made or closed. Whoever does it holds the sender
    /// and drops it when done; the others wait for that and look again.
    Busy {
        id: u64,
        done: watch::Receiver<()>,
    },
    Ready(Entry<R>),
}

struct Entry<R> {
    inner: Arc<Inner<R>>,
    users: usize,
    /// Counts the times the last user left, so that a timer started by an
    /// earlier one does nothing.
    idle_gen: u64,
    idle_timer: Option<AbortHandle>,
}

/// Holds a slot while its resource is made or closed. Dropping it frees the
/// slot, unless a resource has taken it, and wakes those waiting.
struct Busy<K, R>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    R: Send + Sync + 'static,
{
    resources: Weak<Resources>,
    key: K,
    id: u64,
    _done: watch::Sender<()>,
    _resource: PhantomData<fn() -> R>,
}

impl<K, R> Drop for Busy<K, R>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    R: Send + Sync + 'static,
{
    fn drop(&mut self) {
        let Some(resources) = self.resources.upgrade() else {
            return;
        };
        resources.with_slots(|slots: &mut Slots<K, R>| {
            if matches!(slots.get(&self.key), Some(Slot::Busy { id, .. }) if *id == self.id) {
                slots.remove(&self.key);
            }
        });
    }
}

/// Marks the slot of `key` busy. The slot must be empty.
fn occupy<K, R>(resources: &Arc<Resources>, slots: &mut Slots<K, R>, key: &K) -> Busy<K, R>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    R: Send + Sync + 'static,
{
    let (tx, done) = watch::channel(());
    let id = resources.next_id();
    slots.insert(key.clone(), Slot::Busy { id, done });
    Busy {
        resources: Arc::downgrade(resources),
        key: key.clone(),
        id,
        _done: tx,
        _resource: PhantomData,
    }
}

/// Takes the resource off its slot and keeps the slot busy until the resource
/// is closed. Returns the slot's reference to the resource, for the caller to
/// drop once the lock is released.
fn vacate<K, R>(
    resources: &Arc<Resources>,
    slots: &mut Slots<K, R>,
    key: &K,
) -> Option<Arc<Inner<R>>>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    R: Send + Sync + 'static,
{
    let Some(Slot::Ready(entry)) = slots.remove(key) else {
        return None;
    };
    if let Some(timer) = entry.idle_timer {
        timer.abort();
    }
    let busy = occupy(resources, slots, key);
    entry.inner.ending.lock().slot = Some(Box::new(busy));
    Some(entry.inner)
}

trait Table: Send {
    fn as_any_mut(&mut self) -> &mut dyn Any;
    /// Takes every resource off its slot, for shutdown.
    fn drain(&mut self, resources: &Arc<Resources>, drained: &mut Drained);
}

#[derive(Default)]
struct Drained {
    /// The slots' references, to drop once the lock is released.
    released: Vec<Box<dyn Any + Send>>,
    closing: Vec<watch::Receiver<()>>,
}

impl<K, R> Table for Slots<K, R>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    R: Send + Sync + 'static,
{
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn drain(&mut self, resources: &Arc<Resources>, drained: &mut Drained) {
        let ready: Vec<K> = self
            .iter()
            .filter(|(_, slot)| matches!(slot, Slot::Ready(_)))
            .map(|(key, _)| key.clone())
            .collect();
        for key in ready {
            let in_use = matches!(self.get(&key), Some(Slot::Ready(entry)) if entry.users > 0);
            let inner = if in_use {
                // Left to those who hold it, as after `retire`.
                match self.remove(&key) {
                    Some(Slot::Ready(entry)) => Some(entry.inner),
                    _ => None,
                }
            } else {
                vacate(resources, self, &key)
            };
            if let Some(inner) = inner {
                drained.released.push(Box::new(inner));
            }
        }
        for slot in self.values() {
            if let Slot::Busy { done, .. } = slot {
                drained.closing.push(done.clone());
            }
        }
    }
}

/// The resources a [`ModularAgent`] holds, one table for each pair of key
/// type and resource type.
#[derive(Default)]
pub(crate) struct Resources {
    // Never held across an await, nor while a resource is dropped.
    tables: Mutex<HashMap<TypeId, Box<dyn Table>>>,
    next_id: AtomicU64,
}

impl Resources {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn with_slots<K, R, T>(&self, f: impl FnOnce(&mut Slots<K, R>) -> T) -> T
    where
        K: Hash + Eq + Clone + Send + Sync + 'static,
        R: Send + Sync + 'static,
    {
        let mut tables = self.tables.lock();
        let table = tables
            .entry(TypeId::of::<Slots<K, R>>())
            .or_insert_with(|| Box::new(Slots::<K, R>::new()));
        // `.expect()`: the table filed under a type's id is of that type.
        let slots = table
            .as_any_mut()
            .downcast_mut()
            .expect("a table is filed under its own type");
        f(slots)
    }

    /// Closes the resources nobody uses and waits, up to `timeout`, for them
    /// and for those already closing. A resource in use is taken off its key
    /// and closes when its users let go.
    pub(crate) async fn close_all(self: &Arc<Self>, timeout: Duration) {
        let mut drained = Drained::default();
        {
            let mut tables = self.tables.lock();
            for table in tables.values_mut() {
                table.drain(self, &mut drained);
            }
        }
        drained.released.clear();
        let closed = async {
            for mut done in drained.closing {
                // An error is the sender gone, which is what is waited for.
                let _ = done.changed().await;
            }
        };
        if tokio::time::timeout(timeout, closed).await.is_err() {
            log::warn!("Resources still closing after {timeout:?}");
        }
    }
}

enum Step<K, R>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    R: Send + Sync + 'static,
{
    Got(Resource<R>),
    Wait(watch::Receiver<()>),
    Make(Busy<K, R>),
}

impl ModularAgent {
    /// The resource held under `key`, made with `init` if there is none:
    /// modules that pass equal keys share one client, connection or device.
    ///
    /// The key is what the resource is made from — the connection settings
    /// themselves, not a name for them — so that changed settings give
    /// another resource. Resources of different types never share a key.
    ///
    /// `init` runs once however many callers arrive together; the others wait
    /// for it. A failed `init` is not kept: its error goes to the caller that
    /// ran it, and the next caller runs its own.
    ///
    /// The resource is dropped when the last [`Resource`] of it is, and a
    /// caller arriving meanwhile waits until that is done. Nothing is saved:
    /// a module made again gets a new resource the first time it asks.
    pub async fn resource<K, R, F, Fut>(&self, key: K, init: F) -> Result<Resource<R>>
    where
        K: Hash + Eq + Clone + Send + Sync + 'static,
        R: Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<R>>,
    {
        self.resource_with(key, ResourceOptions::new(), init).await
    }

    /// [`resource`](Self::resource) with a say in how the resource ends.
    pub async fn resource_with<K, R, F, Fut>(
        &self,
        key: K,
        options: ResourceOptions<R>,
        init: F,
    ) -> Result<Resource<R>>
    where
        K: Hash + Eq + Clone + Send + Sync + 'static,
        R: Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<R>>,
    {
        let resources = &self.resources;
        loop {
            let step = resources.with_slots(|slots: &mut Slots<K, R>| match slots.get_mut(&key) {
                Some(Slot::Ready(entry)) => {
                    entry.users += 1;
                    if let Some(timer) = entry.idle_timer.take() {
                        timer.abort();
                    }
                    Step::Got(Resource {
                        inner: entry.inner.clone(),
                    })
                }
                Some(Slot::Busy { done, .. }) => Step::Wait(done.clone()),
                None => Step::Make(occupy(resources, slots, &key)),
            });
            match step {
                Step::Got(resource) => return Ok(resource),
                Step::Wait(mut done) => {
                    // An error is the sender gone, which is what is waited for.
                    let _ = done.changed().await;
                }
                Step::Make(busy) => {
                    // An error or a cancellation drops `busy`, which frees the slot.
                    let value = init().await?;
                    let inner = Arc::new(Inner {
                        id: resources.next_id(),
                        value: Some(value),
                        idle: options.idle,
                        home: Box::new(Keyed::<K, R> {
                            resources: Arc::downgrade(resources),
                            key: key.clone(),
                            _resource: PhantomData,
                        }),
                        runtime: Handle::current(),
                        ending: Mutex::new(Ending {
                            close: options.close,
                            slot: None,
                        }),
                    });
                    resources.with_slots(|slots: &mut Slots<K, R>| {
                        slots.insert(
                            key,
                            Slot::Ready(Entry {
                                inner: inner.clone(),
                                users: 1,
                                idle_gen: 0,
                                idle_timer: None,
                            }),
                        );
                    });
                    drop(busy);
                    return Ok(Resource { inner });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use tokio::sync::oneshot;

    use super::*;
    use crate::error::Error;

    /// Counts how many were made and how many dropped.
    #[derive(Default)]
    struct Counts {
        made: AtomicUsize,
        dropped: AtomicUsize,
    }

    impl Counts {
        fn made(&self) -> usize {
            self.made.load(Ordering::SeqCst)
        }

        fn dropped(&self) -> usize {
            self.dropped.load(Ordering::SeqCst)
        }
    }

    struct Probe {
        serial: usize,
        counts: Arc<Counts>,
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.counts.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn make(counts: &Arc<Counts>) -> Result<Probe> {
        Ok(Probe {
            serial: counts.made.fetch_add(1, Ordering::SeqCst),
            counts: counts.clone(),
        })
    }

    async fn probe(ma: &ModularAgent, key: &str, counts: &Arc<Counts>) -> Resource<Probe> {
        ma.resource(key.to_string(), || make(counts)).await.unwrap()
    }

    #[tokio::test]
    async fn equal_keys_share_one_resource() {
        let ma = ModularAgent::new();
        let counts = Arc::new(Counts::default());

        let a = probe(&ma, "a", &counts).await;
        let a2 = probe(&ma, "a", &counts).await;
        let b = probe(&ma, "b", &counts).await;

        assert_eq!(a.serial, a2.serial);
        assert_ne!(a.serial, b.serial);
        assert_eq!(counts.made(), 2);
    }

    #[tokio::test]
    async fn resource_types_do_not_share_keys() {
        let ma = ModularAgent::new();

        let number = ma.resource("k", || async { Ok(1u32) }).await.unwrap();
        let text = ma
            .resource("k", || async { Ok("one".to_string()) })
            .await
            .unwrap();

        assert_eq!(*number, 1);
        assert_eq!(*text, "one");
    }

    #[tokio::test]
    async fn callers_arriving_together_run_init_once() {
        let ma = ModularAgent::new();
        let counts = Arc::new(Counts::default());
        let (go, wait) = oneshot::channel::<()>();

        let first = tokio::spawn({
            let (ma, counts) = (ma.clone(), counts.clone());
            async move {
                ma.resource("a".to_string(), || async {
                    let _ = wait.await;
                    make(&counts).await
                })
                .await
                .unwrap()
            }
        });
        tokio::task::yield_now().await;
        let second = tokio::spawn({
            let (ma, counts) = (ma.clone(), counts.clone());
            async move { probe(&ma, "a", &counts).await }
        });
        tokio::task::yield_now().await;
        assert_eq!(counts.made(), 0);

        go.send(()).unwrap();
        let (first, second) = (first.await.unwrap(), second.await.unwrap());

        assert_eq!(first.serial, second.serial);
        assert_eq!(counts.made(), 1);
    }

    #[tokio::test]
    async fn released_with_its_last_user() {
        let ma = ModularAgent::new();
        let counts = Arc::new(Counts::default());

        let a = probe(&ma, "a", &counts).await;
        let a2 = probe(&ma, "a", &counts).await;
        drop(a);
        assert_eq!(counts.dropped(), 0);
        drop(a2);
        assert_eq!(counts.dropped(), 1);

        probe(&ma, "a", &counts).await;
        assert_eq!(counts.made(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_resource_waits_for_a_user_to_come_back() {
        let ma = ModularAgent::new();
        let counts = Arc::new(Counts::default());
        let get = || {
            ma.resource_with(
                "a".to_string(),
                ResourceOptions::new().idle(Duration::from_secs(60)),
                || make(&counts),
            )
        };

        drop(get().await.unwrap());
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!(counts.dropped(), 0);

        // Coming back starts the idle time over.
        drop(get().await.unwrap());
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!((counts.made(), counts.dropped()), (1, 0));

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(counts.dropped(), 1);
    }

    #[tokio::test]
    async fn retired_resource_is_not_joined() {
        let ma = ModularAgent::new();
        let counts = Arc::new(Counts::default());

        let old = probe(&ma, "a", &counts).await;
        old.retire();
        let new = probe(&ma, "a", &counts).await;

        assert_ne!(old.serial, new.serial);
        assert_eq!(counts.dropped(), 0);
        drop(old);
        assert_eq!(counts.dropped(), 1);

        // The retired one leaving does not release its successor.
        assert_eq!(probe(&ma, "a", &counts).await.serial, new.serial);
    }

    #[tokio::test]
    async fn next_user_waits_for_the_close() {
        let ma = ModularAgent::new();
        let counts = Arc::new(Counts::default());
        let (finish, finished) = oneshot::channel::<()>();
        let closing = ResourceOptions::new().close(|probe: Probe| async move {
            let _ = finished.await;
            drop(probe);
        });

        let a = ma
            .resource_with("a".to_string(), closing, || make(&counts))
            .await
            .unwrap();
        drop(a);

        let next = tokio::spawn({
            let (ma, counts) = (ma.clone(), counts.clone());
            async move { probe(&ma, "a", &counts).await }
        });
        tokio::task::yield_now().await;
        assert_eq!((counts.made(), counts.dropped()), (1, 0));

        finish.send(()).unwrap();
        let _next = next.await.unwrap();
        assert_eq!((counts.made(), counts.dropped()), (2, 1));
    }

    #[tokio::test]
    async fn failed_init_is_not_kept() {
        let ma = ModularAgent::new();
        let counts = Arc::new(Counts::default());

        let failed = ma
            .resource("a".to_string(), || async {
                Err::<Probe, _>(Error::Other("no".into()))
            })
            .await;
        assert!(failed.is_err());

        probe(&ma, "a", &counts).await;
        assert_eq!(counts.made(), 1);
    }

    #[tokio::test]
    async fn shutdown_closes_what_nobody_uses() {
        let ma = ModularAgent::new();
        let counts = Arc::new(Counts::default());
        let get = |key: &str| {
            ma.resource_with(
                key.to_string(),
                ResourceOptions::new().idle(Duration::MAX),
                || make(&counts),
            )
        };

        drop(get("idle").await.unwrap());
        let used = get("used").await.unwrap();
        assert_eq!(counts.dropped(), 0);

        ma.shutdown(Duration::from_secs(5)).await.unwrap();
        assert_eq!(counts.dropped(), 1);

        drop(used);
        assert_eq!(counts.dropped(), 2);
    }
}
