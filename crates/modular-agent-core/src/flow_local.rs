use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use tokio::time::Instant;

use crate::{ModuleContext, Result};

/// Number of flows a [`FlowLocal`] holds unless a module has a reason to differ.
pub const FLOW_LOCAL_DEFAULT_CAPACITY: usize = 1024;

/// What a module keeps for each flow while the flow is under way: the values
/// that wait for their counterparts, the ids already handled, a count.
///
/// A value is filed under the context's [`ModuleContext::ctx_key`], so the
/// items of a map are flows of their own. Nothing tells a module that a flow
/// has ended, so the values are bounded instead: a write beyond `capacity`
/// drops the flow written to longest ago, and with a `ttl` a value is gone
/// that long after its last write.
///
/// This is for bookkeeping within a flow only. A value that has to outlast
/// its flow belongs in a [`Saved`](crate::Saved) field.
pub struct FlowLocal<T> {
    capacity: usize,
    ttl: Option<Duration>,
    slots: HashMap<String, Slot<T>>,
    /// Write sequence number to key, so the first entry is the flow written
    /// to longest ago.
    order: BTreeMap<u64, String>,
    next_seq: u64,
}

struct Slot<T> {
    value: T,
    seq: u64,
    written: Instant,
}

impl<T> FlowLocal<T> {
    pub fn new(capacity: usize, ttl: Option<Duration>) -> Self {
        Self {
            capacity,
            ttl,
            slots: HashMap::new(),
            order: BTreeMap::new(),
            next_seq: 0,
        }
    }

    /// The value of the context's flow, unless it has expired.
    pub fn get(&self, ctx: &ModuleContext) -> Result<Option<&T>> {
        let now = Instant::now();
        Ok(self
            .slots
            .get(&ctx.ctx_key()?)
            .filter(|slot| !slot.is_expired(self.ttl, now))
            .map(|slot| &slot.value))
    }

    /// Sets the value of the context's flow and restarts its `ttl`.
    pub fn insert(&mut self, ctx: &ModuleContext, value: T) -> Result<()> {
        let key = ctx.ctx_key()?;
        let now = Instant::now();
        self.take(&key);

        while let Some(entry) = self.order.first_entry() {
            let expired = self
                .slots
                .get(entry.get())
                .is_none_or(|slot| slot.is_expired(self.ttl, now));
            if !expired && self.slots.len() < self.capacity {
                break;
            }
            self.slots.remove(&entry.remove());
        }

        let seq = self.next_seq;
        self.next_seq += 1;
        self.order.insert(seq, key.clone());
        self.slots.insert(
            key,
            Slot {
                value,
                seq,
                written: now,
            },
        );
        Ok(())
    }

    /// Takes the value of the context's flow out, unless it has expired.
    pub fn remove(&mut self, ctx: &ModuleContext) -> Result<Option<T>> {
        let now = Instant::now();
        let ttl = self.ttl;
        Ok(self
            .take(&ctx.ctx_key()?)
            .filter(|slot| !slot.is_expired(ttl, now))
            .map(|slot| slot.value))
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.order.clear();
    }

    fn take(&mut self, key: &str) -> Option<Slot<T>> {
        let slot = self.slots.remove(key)?;
        self.order.remove(&slot.seq);
        Some(slot)
    }
}

impl<T> Slot<T> {
    fn is_expired(&self, ttl: Option<Duration>, now: Instant) -> bool {
        ttl.is_some_and(|ttl| now.duration_since(self.written) >= ttl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(60);

    #[test]
    fn keeps_a_value_per_flow() {
        let mut local = FlowLocal::new(8, None);
        let a = ModuleContext::new();
        let b = ModuleContext::new();

        local.insert(&a, 1).unwrap();
        local.insert(&b, 2).unwrap();
        local.insert(&a, 3).unwrap();

        assert_eq!(local.get(&a).unwrap(), Some(&3));
        assert_eq!(local.get(&b).unwrap(), Some(&2));
        assert_eq!(local.remove(&a).unwrap(), Some(3));
        assert_eq!(local.get(&a).unwrap(), None);

        local.clear();
        assert_eq!(local.get(&b).unwrap(), None);
    }

    #[test]
    fn map_items_are_flows_of_their_own() {
        let mut local = FlowLocal::new(8, None);
        let ctx = ModuleContext::new();
        let first = ctx.push_map_frame(0, 2).unwrap();
        let second = ctx.push_map_frame(1, 2).unwrap();

        local.insert(&first, "first").unwrap();
        local.insert(&second, "second").unwrap();

        assert_eq!(local.get(&first).unwrap(), Some(&"first"));
        assert_eq!(local.get(&second).unwrap(), Some(&"second"));
        assert_eq!(local.get(&ctx).unwrap(), None);
    }

    #[test]
    fn beyond_capacity_drops_the_flow_written_to_longest_ago() {
        let mut local = FlowLocal::new(2, None);
        let a = ModuleContext::new();
        let b = ModuleContext::new();
        let c = ModuleContext::new();

        local.insert(&a, 1).unwrap();
        local.insert(&b, 2).unwrap();
        local.insert(&a, 3).unwrap();
        local.insert(&c, 4).unwrap();

        assert_eq!(local.get(&a).unwrap(), Some(&3));
        assert_eq!(local.get(&b).unwrap(), None);
        assert_eq!(local.get(&c).unwrap(), Some(&4));
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_ttl_a_value_stays() {
        let mut local = FlowLocal::new(8, None);
        let ctx = ModuleContext::new();

        local.insert(&ctx, 1).unwrap();
        tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
        local.insert(&ModuleContext::new(), 2).unwrap();

        assert_eq!(local.get(&ctx).unwrap(), Some(&1));
        assert_eq!(local.remove(&ctx).unwrap(), Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_value_expires_ttl_after_its_last_write() {
        let mut local = FlowLocal::new(8, Some(TTL));
        let ctx = ModuleContext::new();

        local.insert(&ctx, 1).unwrap();
        tokio::time::advance(TTL - Duration::from_secs(1)).await;
        local.insert(&ctx, 2).unwrap();
        tokio::time::advance(TTL - Duration::from_secs(1)).await;
        assert_eq!(local.get(&ctx).unwrap(), Some(&2));

        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(local.get(&ctx).unwrap(), None);
        assert_eq!(local.remove(&ctx).unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_releases_expired_values() {
        let mut local = FlowLocal::new(8, Some(TTL));
        let old = ModuleContext::new();
        local.insert(&old, 1).unwrap();

        tokio::time::advance(TTL).await;
        local.insert(&ModuleContext::new(), 2).unwrap();

        assert_eq!(local.slots.len(), 1);
        assert_eq!(local.order.len(), 1);
    }
}
