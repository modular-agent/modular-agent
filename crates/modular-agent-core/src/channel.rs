//! Named channels: a value written to a channel is kept as the channel's
//! current value and delivered to every module subscribed to it.
//!
//! External In / Out use the process-wide channels, Local In / Out the
//! channels of their own patch. The scope is part of the key, so a name can
//! never reach across it.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::context::ModuleContext;
use crate::edge::{EdgePolicy, EdgeQueue};
use crate::error::{Error, Result};
use crate::message::{self, Part, Route};
use crate::modular_agent::ModularAgent;
use crate::sequence::SequenceWriter;
use crate::value::Value;

/// Who shares a channel.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChannelScope {
    /// One channel per name in the process. Hosts read and write these.
    Global,
    /// One channel per name in the patch with this id.
    Patch(String),
}

/// Identifies a channel: a name within a scope.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChannelKey {
    pub scope: ChannelScope,
    pub name: String,
}

impl ChannelKey {
    /// The process-wide channel `name`.
    pub fn global(name: impl Into<String>) -> Self {
        Self {
            scope: ChannelScope::Global,
            name: name.into(),
        }
    }

    /// The channel `name` of the patch `patch_id`.
    pub fn patch(patch_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            scope: ChannelScope::Patch(patch_id.into()),
            name: name.into(),
        }
    }
}

impl fmt::Display for ChannelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.scope {
            ChannelScope::Global => write!(f, "{}", self.name),
            ChannelScope::Patch(patch_id) => write!(f, "{} (patch {})", self.name, patch_id),
        }
    }
}

#[derive(Default)]
pub(crate) struct ChannelCell {
    value: Option<Value>,
    subscribers: Vec<Subscriber>,
}

struct Subscriber {
    module_id: String,
    /// Attached to the subscriber's inlet, so the value arrives as an input.
    queue: Arc<EdgeQueue>,
}

impl ModularAgent {
    /// Opens a stream to the current subscribers. Subscribers added later
    /// receive future streams only. Only values update the channel.
    ///
    /// ```rust,no_run
    /// # use modular_agent_core::{ChannelKey, ModularAgent, ModuleContext, Result, Value};
    /// # async fn example(ma: ModularAgent) -> Result<()> {
    /// let mut stream = ma.open_channel_sequence(&ChannelKey::global("input"), ModuleContext::new()).await?;
    /// stream.write(Value::integer(1)).await?;
    /// stream.write(Value::integer(2)).await?;
    /// stream.finish().await
    /// # }
    /// ```
    pub async fn open_channel_sequence(
        &self,
        channel: &ChannelKey,
        ctx: ModuleContext,
    ) -> Result<SequenceWriter> {
        let routes = self.channel_routes(channel, None);
        SequenceWriter::open(self, ctx, routes, Some(channel.clone()), None).await
    }

    fn channel_routes(&self, channel: &ChannelKey, value: Option<Value>) -> Vec<Route> {
        let mut channels = self.channels.lock();
        let cell = if let Some(value) = value {
            let cell = channels.entry(channel.clone()).or_default();
            cell.value = Some(value);
            cell
        } else if let Some(cell) = channels.get(channel) {
            cell
        } else {
            return Vec::new();
        };
        cell.subscribers
            .iter()
            .map(|s| Route::subscription(channel, &s.module_id, s.queue.clone()))
            .collect()
    }

    pub(crate) fn set_channel_value(&self, channel: &ChannelKey, value: Value) {
        self.channels
            .lock()
            .entry(channel.clone())
            .or_default()
            .value = Some(value);
    }

    /// Writes a value to a channel.
    ///
    /// The value becomes the channel's current value and is delivered to
    /// every subscribed module as an input, then
    /// [`ModularAgentEvent::ChannelUpdated`](crate::ModularAgentEvent::ChannelUpdated)
    /// is emitted. Each subscription has a queue of its own; the call waits
    /// while one of them is full.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use modular_agent_core::{ChannelKey, ModularAgent, ModuleContext, Value};
    /// # async fn example(ma: ModularAgent) {
    /// ma.write_channel(
    ///     &ChannelKey::global("input"),
    ///     ModuleContext::new(),
    ///     Value::string("hello"),
    /// )
    /// .await;
    /// # }
    /// ```
    pub async fn write_channel(&self, channel: &ChannelKey, ctx: ModuleContext, value: Value) {
        let routes = self.channel_routes(channel, Some(value.clone()));
        message::deliver(self, &routes, &ctx, Part::Value(&value)).await;
        self.emit_channel_updated(channel.clone(), value);
    }

    /// The value last written to a channel, if any.
    pub fn get_channel_value(&self, channel: &ChannelKey) -> Option<Value> {
        self.channels
            .lock()
            .get(channel)
            .and_then(|cell| cell.value.clone())
    }

    /// Subscribes a module to a channel: values written to it from now on
    /// arrive on `port` like any other input. Already open streams keep
    /// their original set of subscribers.
    ///
    /// Call it from the module's `start()` (or later, while it runs) and
    /// [`unsubscribe_channel`](Self::unsubscribe_channel) from `stop()`.
    pub fn subscribe_channel(
        &self,
        channel: &ChannelKey,
        module_id: &str,
        port: &str,
    ) -> Result<()> {
        let queue = {
            let inlets = self.inlets.lock();
            let inlet = inlets
                .get(module_id)
                .ok_or_else(|| Error::ModuleNotFound(module_id.to_string()))?;
            inlet.attach(
                port.to_string(),
                EdgePolicy::Wait,
                self.edge_capacity.load(Ordering::Relaxed),
            )
        };
        self.channels
            .lock()
            .entry(channel.clone())
            .or_default()
            .subscribers
            .push(Subscriber {
                module_id: module_id.to_string(),
                queue,
            });
        Ok(())
    }

    /// Ends a module's subscription to a channel, discarding what is still
    /// queued for it.
    pub fn unsubscribe_channel(&self, channel: &ChannelKey, module_id: &str) {
        let mut queues = Vec::new();
        {
            let mut channels = self.channels.lock();
            let Some(cell) = channels.get_mut(channel) else {
                return;
            };
            cell.subscribers.retain(|s| {
                if s.module_id == module_id {
                    queues.push(s.queue.clone());
                    false
                } else {
                    true
                }
            });
            if cell.value.is_none() && cell.subscribers.is_empty() {
                channels.swap_remove(channel);
            }
        }
        let mut inlets = self.inlets.lock();
        if let Some(inlet) = inlets.get(module_id) {
            for queue in &queues {
                inlet.detach(queue);
            }
            if inlet.is_idle() {
                inlets.swap_remove(module_id);
            }
        }
    }

    /// Forgets the channels of a patch, values included.
    pub(crate) fn remove_patch_channels(&self, patch_id: &str) {
        self.channels
            .lock()
            .retain(|key, _| !matches!(&key.scope, ChannelScope::Patch(id) if id == patch_id));
    }
}
