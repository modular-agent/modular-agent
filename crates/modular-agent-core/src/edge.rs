//! Per-connection bounded queues.
//!
//! Every connection owns one [`EdgeQueue`]. A producer pushes into it directly
//! from `output()`, and the target module's loop pops from all of its incoming
//! queues in turn through an [`Inlet`].

#[cfg(feature = "structured-execution")]
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(feature = "structured-execution")]
use std::sync::Weak;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::context::ModuleContext;
use crate::delivery::Delivery;
#[cfg(feature = "structured-execution")]
use crate::managed_stream::{ManagedStream, StreamId};
use crate::value::Value;

/// Queue capacity of a connection that does not set one.
pub const DEFAULT_EDGE_CAPACITY: usize = 256;

/// What a connection does with a value that arrives while its queue is full.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgePolicy {
    /// The producer waits until the consumer makes room.
    #[default]
    Wait,
    /// The arriving value is discarded.
    DropNew,
    /// The oldest queued value is discarded to make room.
    DropOld,
}

/// The queue settings a module type declares for connections into one of its
/// input ports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortPolicy {
    pub policy: EdgePolicy,

    /// `None` means [`DEFAULT_EDGE_CAPACITY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pushed {
    Queued,
    DroppedNew,
    /// The value was queued in place of the oldest one.
    DroppedOld,
    /// The target is not running; the value was discarded.
    Closed,
}

struct EdgeState {
    items: VecDeque<(ModuleContext, Delivery)>,
    data_len: usize,
    #[cfg(feature = "structured-execution")]
    streams: HashMap<StreamId, Weak<ManagedStream>>,
    open: bool,
}

pub(crate) struct EdgeQueue {
    port: String,
    policy: EdgePolicy,
    capacity: usize,
    state: Mutex<EdgeState>,
    /// Wakes producers waiting for room.
    space: Notify,
    /// Wakes the consumer; shared by every queue of its inlet.
    wake: Arc<Notify>,
    /// Depth at the last `depth_change` call.
    reported_depth: AtomicUsize,
    /// Number of connections that feed the queue: the one it was made for,
    /// and the copy each instance has of it when the target is shared.
    feeders: AtomicUsize,
}

impl EdgeQueue {
    fn new(port: String, policy: EdgePolicy, capacity: usize, wake: Arc<Notify>) -> Self {
        Self {
            port,
            policy,
            // A queue with no room could never accept a value under `Wait`.
            capacity: capacity.max(1),
            state: Mutex::new(EdgeState {
                items: VecDeque::new(),
                data_len: 0,
                #[cfg(feature = "structured-execution")]
                streams: HashMap::new(),
                open: false,
            }),
            space: Notify::new(),
            wake,
            reported_depth: AtomicUsize::new(0),
            feeders: AtomicUsize::new(1),
        }
    }

    /// Counts one more connection feeding the queue.
    pub(crate) fn add_feeder(&self) {
        self.feeders.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one connection less. Returns whether none is left, which is
    /// when the queue is to be detached.
    pub(crate) fn remove_feeder(&self) -> bool {
        self.feeders.fetch_sub(1, Ordering::Relaxed) == 1
    }

    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    pub(crate) fn policy(&self) -> EdgePolicy {
        self.policy
    }

    /// Returns the current depth if it differs from the one returned last.
    pub(crate) fn depth_change(&self) -> Option<usize> {
        let depth = self.state.lock().items.len();
        (self.reported_depth.swap(depth, Ordering::Relaxed) != depth).then_some(depth)
    }

    /// Queues a value without waiting. A full `Wait` queue hands it back.
    // The error is the value itself, returned so the caller can wait and
    // push it again; boxing it would allocate on every full queue.
    #[allow(clippy::result_large_err)]
    pub(crate) fn try_push(
        &self,
        ctx: ModuleContext,
        value: Value,
    ) -> std::result::Result<Pushed, (ModuleContext, Value)> {
        self.try_push_delivery(ctx, Delivery::Value(value))
            .map_err(|(ctx, delivery)| {
                let value = delivery.into_value();
                (ctx, value)
            })
    }

    // Return the delivery for retry without allocating on every full queue,
    // just as try_push does for ordinary values.
    #[allow(clippy::result_large_err)]
    pub(crate) fn try_push_delivery(
        &self,
        ctx: ModuleContext,
        value: Delivery,
    ) -> std::result::Result<Pushed, (ModuleContext, Delivery)> {
        let mut state = self.state.lock();
        if !state.open || value.is_cancelled(&ctx) {
            return Ok(Pushed::Closed);
        }
        let mut evicted = None;
        let pushed = if value.terminal() || state.data_len < self.capacity {
            Pushed::Queued
        } else {
            match self.policy {
                EdgePolicy::Wait => return Err((ctx, value)),
                EdgePolicy::DropNew => return Ok(Pushed::DroppedNew),
                EdgePolicy::DropOld => {
                    let index = state.items.iter().position(|(_, d)| !d.terminal()).unwrap();
                    evicted = state.items.remove(index);
                    state.data_len -= 1;
                    Pushed::DroppedOld
                }
            }
        };
        if !value.terminal() {
            state.data_len += 1;
        }
        state.items.push_back((ctx, value));
        drop(state);
        // A stream delivery may hold the last producer reference. Never run its
        // destructor (which detaches a queue) under the queue lock.
        drop(evicted);
        self.wake.notify_one();
        Ok(pushed)
    }

    /// Queues a value, waiting for room on a full `Wait` queue.
    ///
    /// `on_stall` runs once if the wait lasts longer than `stall_after`; the
    /// wait itself continues until there is room or the queue closes.
    pub(crate) async fn push(
        &self,
        ctx: ModuleContext,
        value: Value,
        stall_after: Duration,
        on_stall: impl FnOnce() + Send,
    ) -> Pushed {
        self.push_delivery(ctx, Delivery::Value(value), stall_after, on_stall)
            .await
    }

    pub(crate) async fn push_delivery(
        &self,
        ctx: ModuleContext,
        value: Delivery,
        stall_after: Duration,
        on_stall: impl FnOnce() + Send,
    ) -> Pushed {
        let mut item = (ctx, value);
        let mut on_stall = Some(on_stall);
        let mut deadline = None;
        loop {
            let notified = self.space.notified();
            tokio::pin!(notified);
            // Register before checking: a pop that lands between the check
            // and the await must still wake this producer.
            notified.as_mut().enable();
            item = match self.try_push_delivery(item.0, item.1) {
                Ok(pushed) => return pushed,
                Err(item) => item,
            };
            if on_stall.is_some() {
                // One deadline for the whole wait, so losing the race for a
                // freed slot does not restart the clock.
                let deadline = *deadline.get_or_insert_with(|| Instant::now() + stall_after);
                if tokio::time::timeout_at(deadline, notified.as_mut())
                    .await
                    .is_ok()
                {
                    continue;
                }
                if let Some(on_stall) = on_stall.take() {
                    on_stall();
                }
            }
            notified.await;
        }
    }

    fn pop(&self) -> Option<(ModuleContext, Delivery)> {
        let mut state = self.state.lock();
        let item = state.items.pop_front()?;
        if item.1.terminal() {
            #[cfg(feature = "structured-execution")]
            if let Some(id) = item.1.stream_id() {
                state.streams.remove(&id);
            }
        } else {
            state.data_len -= 1;
        }
        drop(state);
        self.space.notify_waiters();
        Some(item)
    }

    fn open(&self) {
        self.state.lock().open = true;
    }

    /// Discards what is queued and makes waiting producers give up. Returns
    /// the number of values discarded.
    fn close(&self) -> usize {
        #[cfg(feature = "structured-execution")]
        let streams;
        let items = {
            let mut state = self.state.lock();
            state.open = false;
            state.data_len = 0;
            #[cfg(feature = "structured-execution")]
            {
                streams = std::mem::take(&mut state.streams);
            }
            std::mem::take(&mut state.items)
        };
        #[cfg(feature = "structured-execution")]
        {
            for stream in streams.values().filter_map(Weak::upgrade) {
                stream.destination_closed();
            }
        }
        let dropped = items.len();
        drop(items);
        self.space.notify_waiters();
        dropped
    }

    #[cfg(feature = "structured-execution")]
    pub(crate) fn watch_stream(&self, stream: &Arc<ManagedStream>) -> bool {
        let mut state = self.state.lock();
        if !state.open {
            return false;
        }
        state.streams.insert(stream.id, Arc::downgrade(stream));
        true
    }

    #[cfg(feature = "structured-execution")]
    pub(crate) fn unwatch_stream(&self, id: StreamId) {
        self.state.lock().streams.remove(&id);
    }

    #[cfg(feature = "structured-execution")]
    pub(crate) fn discard_stream(&self, id: StreamId) {
        let discarded = {
            let mut state = self.state.lock();
            let items = std::mem::take(&mut state.items);
            let (discarded, kept) = items
                .into_iter()
                .partition::<VecDeque<_>, _>(|(_, d)| d.stream_id() == Some(id));
            state.items = kept;
            state.data_len = state.items.iter().filter(|(_, d)| !d.terminal()).count();
            discarded
        };
        drop(discarded);
        self.space.notify_waiters();
    }
}

struct InletState {
    edges: Vec<Arc<EdgeQueue>>,
    cursor: usize,
    open: bool,
    /// The consumer the inlet was last opened for.
    owner: u64,
}

/// The incoming queues of one module, popped in turn so a burst on one
/// connection cannot starve the others.
pub(crate) struct Inlet {
    wake: Arc<Notify>,
    state: Mutex<InletState>,
}

impl Inlet {
    pub(crate) fn new() -> Self {
        Self {
            wake: Arc::new(Notify::new()),
            state: Mutex::new(InletState {
                edges: Vec::new(),
                cursor: 0,
                open: false,
                owner: 0,
            }),
        }
    }

    /// Adds a queue delivering to `port`. It accepts values only while the
    /// inlet is open.
    pub(crate) fn attach(
        &self,
        port: String,
        policy: EdgePolicy,
        capacity: usize,
    ) -> Arc<EdgeQueue> {
        let edge = Arc::new(EdgeQueue::new(port, policy, capacity, self.wake.clone()));
        let mut state = self.state.lock();
        if state.open {
            edge.open();
        }
        state.edges.push(edge.clone());
        edge
    }

    /// Removes a queue, discarding what it holds.
    pub(crate) fn detach(&self, edge: &Arc<EdgeQueue>) {
        self.state.lock().edges.retain(|e| !Arc::ptr_eq(e, edge));
        edge.close();
    }

    /// Opens every queue for the consumer `owner`, the only one that can
    /// [`pop_delivery`](Self::pop_delivery) from now on.
    pub(crate) fn open(&self, owner: u64) {
        let mut state = self.state.lock();
        state.open = true;
        state.owner = owner;
        for edge in &state.edges {
            edge.open();
        }
    }

    /// Closes every queue. Returns the number of values discarded.
    pub(crate) fn close(&self) -> usize {
        let edges = {
            let mut state = self.state.lock();
            state.open = false;
            state.edges.clone()
        };
        edges.iter().map(|edge| edge.close()).sum()
    }

    /// Whether nothing would be lost by dropping this inlet: no module is
    /// consuming from it and no connection leads to it.
    pub(crate) fn is_idle(&self) -> bool {
        let state = self.state.lock();
        !state.open && state.edges.is_empty()
    }

    /// Takes the next value, starting after the queue served last.
    ///
    /// Yields nothing to a consumer the inlet is no longer open for: when a
    /// module is restarted, the loop being replaced must not take what was
    /// sent to its successor.
    pub(crate) fn pop_delivery(&self, owner: u64) -> Option<(String, ModuleContext, Delivery)> {
        let mut state = self.state.lock();
        if state.owner != owner {
            return None;
        }
        let count = state.edges.len();
        for offset in 0..count {
            let index = (state.cursor + offset) % count;
            if let Some((ctx, value)) = state.edges[index].pop() {
                let port = state.edges[index].port.clone();
                state.cursor = index + 1;
                return Some((port, ctx, value));
            }
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn pop(&self, owner: u64) -> Option<(String, ModuleContext, Value)> {
        self.pop_delivery(owner).map(|(port, ctx, delivery)| {
            let value = delivery.into_value();
            (port, ctx, value)
        })
    }

    /// Completes once a value has been queued since the last call returned.
    /// A value queued while nobody waits is remembered, so `pop` then `ready`
    /// never misses one.
    pub(crate) async fn ready(&self) {
        self.wake.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEVER: Duration = Duration::from_secs(3600);
    const OWNER: u64 = 1;
    const SHORT: Duration = Duration::from_millis(50);

    fn inlet_with(policy: EdgePolicy, capacity: usize) -> (Inlet, Arc<EdgeQueue>) {
        let inlet = Inlet::new();
        inlet.open(OWNER);
        let edge = inlet.attach("in".to_string(), policy, capacity);
        (inlet, edge)
    }

    async fn push(edge: &EdgeQueue, n: i64) -> Pushed {
        edge.push(ModuleContext::new(), Value::integer(n), NEVER, || {})
            .await
    }

    fn pop(inlet: &Inlet) -> Option<i64> {
        inlet.pop(OWNER).and_then(|(_, _, value)| value.as_i64())
    }

    #[tokio::test]
    async fn wait_blocks_until_the_consumer_makes_room() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 2);
        assert_eq!(push(&edge, 1).await, Pushed::Queued);
        assert_eq!(push(&edge, 2).await, Pushed::Queued);

        let blocked = push(&edge, 3);
        tokio::pin!(blocked);
        assert!(tokio::time::timeout(SHORT, blocked.as_mut()).await.is_err());

        assert_eq!(pop(&inlet), Some(1));
        assert_eq!(blocked.await, Pushed::Queued);
        assert_eq!(pop(&inlet), Some(2));
        assert_eq!(pop(&inlet), Some(3));
        assert_eq!(pop(&inlet), None);
    }

    #[tokio::test]
    async fn drop_new_keeps_what_is_queued() {
        let (inlet, edge) = inlet_with(EdgePolicy::DropNew, 2);
        push(&edge, 1).await;
        push(&edge, 2).await;
        assert_eq!(push(&edge, 3).await, Pushed::DroppedNew);
        assert_eq!(pop(&inlet), Some(1));
        assert_eq!(pop(&inlet), Some(2));
        assert_eq!(pop(&inlet), None);
    }

    #[tokio::test]
    async fn drop_old_with_capacity_one_keeps_the_latest() {
        let (inlet, edge) = inlet_with(EdgePolicy::DropOld, 1);
        assert_eq!(push(&edge, 1).await, Pushed::Queued);
        assert_eq!(push(&edge, 2).await, Pushed::DroppedOld);
        assert_eq!(push(&edge, 3).await, Pushed::DroppedOld);
        assert_eq!(pop(&inlet), Some(3));
        assert_eq!(pop(&inlet), None);
    }

    #[tokio::test]
    async fn zero_capacity_still_holds_one_value() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 0);
        assert_eq!(edge.capacity(), 1);
        assert_eq!(push(&edge, 1).await, Pushed::Queued);
        assert_eq!(pop(&inlet), Some(1));
    }

    #[tokio::test]
    async fn closed_queue_discards() {
        let inlet = Inlet::new();
        let edge = inlet.attach("in".to_string(), EdgePolicy::Wait, 2);
        assert_eq!(push(&edge, 1).await, Pushed::Closed);

        inlet.open(OWNER);
        assert_eq!(push(&edge, 2).await, Pushed::Queued);
        assert_eq!(inlet.close(), 1);
        assert_eq!(pop(&inlet), None);
        assert_eq!(push(&edge, 3).await, Pushed::Closed);
    }

    #[tokio::test]
    async fn close_releases_a_waiting_producer() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 1);
        push(&edge, 1).await;

        let blocked = push(&edge, 2);
        tokio::pin!(blocked);
        assert!(tokio::time::timeout(SHORT, blocked.as_mut()).await.is_err());

        inlet.close();
        assert_eq!(blocked.await, Pushed::Closed);
    }

    #[tokio::test]
    async fn detach_releases_a_waiting_producer() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 1);
        push(&edge, 1).await;

        let blocked = push(&edge, 2);
        tokio::pin!(blocked);
        assert!(tokio::time::timeout(SHORT, blocked.as_mut()).await.is_err());

        inlet.detach(&edge);
        assert_eq!(blocked.await, Pushed::Closed);
        assert_eq!(pop(&inlet), None);
    }

    #[tokio::test]
    async fn abandoned_wait_does_not_strand_the_next_producer() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 1);
        push(&edge, 1).await;

        {
            let abandoned = push(&edge, 2);
            tokio::pin!(abandoned);
            assert!(
                tokio::time::timeout(SHORT, abandoned.as_mut())
                    .await
                    .is_err()
            );
        }

        let waiting = push(&edge, 3);
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(SHORT, waiting.as_mut()).await.is_err());
        assert_eq!(pop(&inlet), Some(1));
        assert_eq!(waiting.await, Pushed::Queued);
        assert_eq!(pop(&inlet), Some(3));
    }

    #[tokio::test]
    async fn try_push_hands_back_the_value_when_full() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 1);
        assert_eq!(
            edge.try_push(ModuleContext::new(), Value::integer(1)).ok(),
            Some(Pushed::Queued)
        );
        let (_, value) = edge
            .try_push(ModuleContext::new(), Value::integer(2))
            .unwrap_err();
        assert_eq!(value.as_i64(), Some(2));
        assert_eq!(pop(&inlet), Some(1));
    }

    #[tokio::test]
    async fn stall_is_reported_once_and_the_wait_continues() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 1);
        let stalls = Arc::new(AtomicUsize::new(0));
        push(&edge, 1).await;

        let blocked = edge.push(
            ModuleContext::new(),
            Value::integer(2),
            Duration::from_millis(20),
            {
                let stalls = stalls.clone();
                move || {
                    stalls.fetch_add(1, Ordering::Relaxed);
                }
            },
        );
        tokio::pin!(blocked);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), blocked.as_mut())
                .await
                .is_err()
        );
        assert_eq!(stalls.load(Ordering::Relaxed), 1);

        assert_eq!(pop(&inlet), Some(1));
        assert_eq!(blocked.await, Pushed::Queued);
        assert_eq!(stalls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn depth_is_reported_only_when_it_changes() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 4);
        assert_eq!(edge.depth_change(), None);
        push(&edge, 1).await;
        push(&edge, 2).await;
        assert_eq!(edge.depth_change(), Some(2));
        assert_eq!(edge.depth_change(), None);
        pop(&inlet);
        pop(&inlet);
        assert_eq!(edge.depth_change(), Some(0));
    }

    #[tokio::test]
    async fn inlet_is_idle_only_when_closed_and_empty() {
        let inlet = Inlet::new();
        assert!(inlet.is_idle());
        let edge = inlet.attach("in".to_string(), EdgePolicy::Wait, 1);
        assert!(!inlet.is_idle());
        inlet.detach(&edge);
        assert!(inlet.is_idle());
        inlet.open(OWNER);
        assert!(!inlet.is_idle());
    }

    #[tokio::test]
    async fn replaced_consumer_takes_nothing() {
        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 2);
        inlet.close();
        inlet.open(OWNER + 1);
        push(&edge, 1).await;

        assert_eq!(pop(&inlet), None);
        let taken = inlet
            .pop(OWNER + 1)
            .and_then(|(_, _, value)| value.as_i64());
        assert_eq!(taken, Some(1));
    }

    #[tokio::test]
    async fn pop_takes_from_each_queue_in_turn() {
        let inlet = Inlet::new();
        inlet.open(OWNER);
        let busy = inlet.attach("busy".to_string(), EdgePolicy::Wait, 8);
        let quiet = inlet.attach("quiet".to_string(), EdgePolicy::Wait, 8);
        for n in 0..8 {
            push(&busy, n).await;
        }
        push(&quiet, 100).await;

        let ports: Vec<String> = std::iter::from_fn(|| inlet.pop(OWNER))
            .take(3)
            .map(|(port, _, _)| port)
            .collect();
        assert_eq!(ports, ["busy", "quiet", "busy"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_producers_lose_nothing_and_stay_in_order() {
        const PRODUCERS: i64 = 4;
        const PER_PRODUCER: i64 = 2_000;

        let (inlet, edge) = inlet_with(EdgePolicy::Wait, 1);
        let producers: Vec<_> = (0..PRODUCERS)
            .map(|producer| {
                let edge = edge.clone();
                tokio::spawn(async move {
                    for n in 0..PER_PRODUCER {
                        assert_eq!(
                            push(&edge, producer * PER_PRODUCER + n).await,
                            Pushed::Queued
                        );
                    }
                })
            })
            .collect();

        let consumer = async {
            let mut next = vec![0; PRODUCERS as usize];
            let mut received = 0;
            while received < PRODUCERS * PER_PRODUCER {
                let Some(value) = pop(&inlet) else {
                    inlet.ready().await;
                    continue;
                };
                let producer = (value / PER_PRODUCER) as usize;
                assert_eq!(value % PER_PRODUCER, next[producer]);
                next[producer] += 1;
                received += 1;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), consumer)
            .await
            .expect("a producer or the consumer was never woken");
        for producer in producers {
            producer.await.unwrap();
        }
        assert_eq!(pop(&inlet), None);
    }
}
