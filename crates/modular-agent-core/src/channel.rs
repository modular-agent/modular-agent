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
use crate::instance::InstanceId;
use crate::modular_agent::ModularAgent;
use crate::value::Value;

/// Who shares a channel.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChannelScope {
    /// One channel per name in the process. Hosts read and write these.
    Global,
    /// One channel per name in the patch with this id.
    Patch(String),
    /// One channel per name in one instance of a frame of a patch: what a
    /// Local In / Out copied for the instance uses, so instances do not
    /// hear each other.
    Instance {
        patch_id: String,
        frame_id: String,
        instance: InstanceId,
    },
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

    /// The channel `name` of one instance of the frame `frame_id` of the
    /// patch `patch_id`.
    pub fn instance(
        patch_id: impl Into<String>,
        frame_id: impl Into<String>,
        instance: InstanceId,
        name: impl Into<String>,
    ) -> Self {
        Self {
            scope: ChannelScope::Instance {
                patch_id: patch_id.into(),
                frame_id: frame_id.into(),
                instance,
            },
            name: name.into(),
        }
    }
}

impl fmt::Display for ChannelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.scope {
            ChannelScope::Global => write!(f, "{}", self.name),
            ChannelScope::Patch(patch_id) => write!(f, "{} (patch {})", self.name, patch_id),
            ChannelScope::Instance {
                patch_id,
                frame_id,
                instance,
            } => write!(
                f,
                "{} (patch {}, frame {}, instance {})",
                self.name, patch_id, frame_id, instance.value
            ),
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
        #[cfg(feature = "structured-execution")]
        if let Some(scope) = ctx.execution() {
            scope.fail(crate::Error::ExecutionContract(
                "typed executions cannot write legacy channels".into(),
            ));
            return;
        }
        let subscribers: Vec<(String, Arc<EdgeQueue>)> = {
            let mut channels = self.channels.lock();
            let cell = channels.entry(channel.clone()).or_default();
            cell.value = Some(value.clone());
            cell.subscribers
                .iter()
                .map(|s| (s.module_id.clone(), s.queue.clone()))
                .collect()
        };

        // First pass without waiting, so one full queue does not delay the
        // subscribers that have room.
        let mut full = Vec::new();
        for (module_id, queue) in subscribers {
            if let Err((ctx, value)) = queue.try_push(ctx.clone(), value.clone()) {
                full.push((module_id, queue, ctx, value));
            }
        }
        let stall_after = self.stall_threshold();
        for (module_id, queue, ctx, value) in full {
            queue
                .push(ctx, value, stall_after, || {
                    log::warn!("Delivery stalled on channel {} -> {}", channel, module_id);
                })
                .await;
        }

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
    /// arrive at the module's `process()` on `port`, like any other input.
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

    /// Forgets the channels of a patch and of its instances, values
    /// included.
    pub(crate) fn remove_patch_channels(&self, patch_id: &str) {
        self.channels.lock().retain(|key, _| match &key.scope {
            ChannelScope::Global => true,
            ChannelScope::Patch(id) | ChannelScope::Instance { patch_id: id, .. } => id != patch_id,
        });
    }

    /// Forgets the channels of one instance of a frame, values included.
    pub(crate) fn remove_instance_channels(
        &self,
        patch_id: &str,
        frame_id: &str,
        instance: &InstanceId,
    ) {
        self.channels.lock().retain(|key, _| {
            !matches!(
                &key.scope,
                ChannelScope::Instance { patch_id: id, frame_id: frame, instance: other }
                    if id == patch_id && frame == frame_id && other == instance
            )
        });
    }
}
