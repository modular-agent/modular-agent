use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use modular_agent_core::{
    Error, Result, SequenceWriter, StreamReceiver, Value, async_trait, value_array,
};

pub(super) fn side(port: &str) -> Result<usize> {
    match port {
        "left" => Ok(0),
        "right" => Ok(1),
        _ => Err(Error::PinNotFound(port.into())),
    }
}

fn pair(left: Value, right: Value) -> Value {
    Value::array(value_array![left, right])
}

fn ordered_pair(side: usize, value: Value, other: Value) -> Value {
    if side == 0 {
        pair(value, other)
    } else {
        pair(other, value)
    }
}

pub(super) enum Operation {
    Zip([VecDeque<Value>; 2]),
    Merge,
    CombineLatest([Option<Value>; 2]),
}

struct Pair {
    output: SequenceWriter,
    operation: Operation,
    ended: [bool; 2],
}

impl Pair {
    // None is a successful end. One arrival can emit at most one value,
    // and may also close the output immediately after that value.
    fn step(&mut self, side: usize, value: Option<Value>) -> (Option<Value>, bool) {
        if value.is_none() {
            self.ended[side] = true;
        }
        let both_ended = self.ended == [true, true];
        match &mut self.operation {
            Operation::Zip(pending) => {
                let next = value.and_then(|value| {
                    if let Some(other) = pending[1 - side].pop_front() {
                        Some(ordered_pair(side, value, other))
                    } else {
                        pending[side].push_back(value);
                        None
                    }
                });
                let done = (0..2).any(|i| self.ended[i] && pending[i].is_empty());
                (next, done)
            }
            Operation::Merge => (value, both_ended),
            Operation::CombineLatest(latest) => {
                let Some(value) = value else {
                    return (None, latest[side].is_none() || both_ended);
                };
                latest[side] = Some(value);
                let next = match latest {
                    [Some(left), Some(right)] => Some(pair(left.clone(), right.clone())),
                    _ => None,
                };
                (next, false)
            }
        }
    }
}

pub(super) struct Input {
    side: usize,
    active: Arc<Mutex<Option<Pair>>>,
}

impl Input {
    pub(super) fn pair(side: usize) -> (Self, Self) {
        let active = Arc::new(Mutex::new(None));
        let input = |side| Self {
            side,
            active: active.clone(),
        };
        (input(side), input(1 - side))
    }

    pub(super) fn begin(&self, output: SequenceWriter, operation: Operation) {
        *self.active.lock().unwrap() = Some(Pair {
            output,
            operation,
            ended: [false; 2],
        });
    }

    async fn accept(&self, value: Option<Value>) -> Result<()> {
        // Core dispatches serially. Take the pair out while awaiting delivery:
        // no lock spans an await, and cancellation drops the writer and buffers.
        let Some(mut pair) = self.active.lock().unwrap().take() else {
            return Ok(());
        };
        let (next, done) = pair.step(self.side, value);
        if let Some(next) = next {
            pair.output.write(next).await?;
        }
        if done {
            pair.output.finish().await?;
        } else {
            *self.active.lock().unwrap() = Some(pair);
        }
        Ok(())
    }
}

#[async_trait]
impl StreamReceiver for Input {
    async fn write(&mut self, value: Value) -> Result<()> {
        self.accept(Some(value)).await
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        self.accept(None).await
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // An abandoned input invalidates just this pair. A successful end
        // may leave values for the other side to consume.
        self.active
            .lock()
            .unwrap()
            .take_if(|pair| !pair.ended[self.side]);
    }
}

/// Match values across streams. A module extracts the key from each value
/// and sends each returned pair as a single output. Keys must be unique
/// among outstanding values on each port.
pub struct MatchByKey<K> {
    pending: HashMap<K, (usize, Value)>,
}

impl<K> Default for MatchByKey<K> {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash> MatchByKey<K> {
    /// Accept a value on `left` or `right`. Return `[left, right]` once both
    /// values are present, freeing the key for reuse.
    pub fn insert(&mut self, port: &str, key: K, value: Value) -> Result<Option<Value>> {
        let side = side(port)?;
        match self.pending.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert((side, value));
                Ok(None)
            }
            Entry::Occupied(entry) if entry.get().0 == side => {
                Err(Error::InvalidValue("duplicate pending key".into()))
            }
            Entry::Occupied(entry) => {
                let (_, other) = entry.remove();
                Ok(Some(ordered_pair(side, value, other)))
            }
        }
    }
}
