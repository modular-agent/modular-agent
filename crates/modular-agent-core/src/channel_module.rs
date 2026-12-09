//! Channel modules: the modules that read and write channels.
//!
//! A channel holds a named value. Writing to it delivers the value to every
//! module subscribed to it. The External modules use the process-wide
//! channels, which is where a host talks to a patch; the Local modules use
//! the channels of their own patch.
//!
//! ```text
//!  host                              Module Network                              host
//!   │                                                                             ▲
//!   │  write_channel(global "input", value)                                       │
//!   ▼                                                                             │
//! ┌─────────────┐     ┌─────────────┐     ┌─────────────┐     ┌─────────────┐     │
//! │ ExtIn->     │────▶│  Module A   │────▶│  Module B   │────▶│ ->ExtOut    │─────┘
//! │ name="input"│     └─────────────┘     └─────────────┘     │name="output"│
//! └─────────────┘                                             └─────────────┘
//!                                                                    │
//!                                                                    ▼
//!                                       ModularAgentEvent::ChannelUpdated { global "output", value }
//! ```
//!
//! # Module Types
//!
//! ## External Modules (process-wide channels)
//!
//! - [`ExternalChannelInModule`] (`ExtIn->`): subscribes to a channel and
//!   outputs what is written to it, by
//!   [`ModularAgent::write_channel`](crate::ModularAgent::write_channel) or by
//!   an `->ExtOut` of the same name.
//!
//! - [`ExternalChannelOutModule`] (`->ExtOut`): writes what it receives to a
//!   channel, which emits
//!   [`ModularAgentEvent::ChannelUpdated`](crate::ModularAgentEvent::ChannelUpdated).
//!
//! ## Local Modules (channels of the patch)
//!
//! - [`LocalChannelInModule`] (`LocalIn->`) and [`LocalChannelOutModule`]
//!   (`->LocalOut`): the same, on a channel only the modules of their patch
//!   share.
//!
//! # Patch Example
//!
//! ```json
//! {
//!   "modules": [
//!     {
//!       "id": "in",
//!       "def_name": "modular_agent_core::channel_module::ExternalChannelInModule",
//!       "outputs": ["value"],
//!       "configs": { "name": "input" }
//!     },
//!     {
//!       "id": "out",
//!       "def_name": "modular_agent_core::channel_module::ExternalChannelOutModule",
//!       "inputs": ["value"],
//!       "configs": { "name": "output" }
//!     }
//!   ],
//!   "connections": [
//!     { "source": "in", "source_handle": "value", "target": "out", "target_handle": "value" }
//!   ]
//! }
//! ```

use async_trait::async_trait;

use modular_agent_macros::modular_agent;

use crate::channel::ChannelKey;
use crate::context::ModuleContext;
use crate::error::Result;
#[cfg(feature = "structured-execution")]
use crate::error::Error;
use crate::modular_agent::ModularAgent;
use crate::module::{AsModule, Module, ModuleData, ModuleStatus};
use crate::output::ModuleOutput;
use crate::spec::ModuleSpec;
use crate::value::Value;

const CATEGORY: &str = "Core/Channel";

const PORT_VALUE: &str = "value";

const CONFIG_NAME: &str = "name";

fn configured_name(spec: &ModuleSpec) -> Option<String> {
    spec.configs
        .as_ref()
        .and_then(|c| c.get_string(CONFIG_NAME).ok())
}

/// The channel `name` a Local In / Out uses: its patch's, or its instance's
/// own when the module is a copy made for an instance.
fn local_channel(module: &impl Module, name: &str) -> ChannelKey {
    match (module.instance_frame(), module.instance()) {
        (Some(frame_id), Some(instance)) => {
            ChannelKey::instance(module.patch_id(), frame_id, instance.clone(), name)
        }
        _ => ChannelKey::patch(module.patch_id(), name),
    }
}

/// Writes the values it receives to a process-wide channel.
///
/// The value becomes the channel's current value, goes to every
/// [`ExternalChannelInModule`] of the same name, and is announced to the host
/// as [`ModularAgentEvent::ChannelUpdated`](crate::ModularAgentEvent::ChannelUpdated).
///
/// # Configuration
///
/// - `name`: The channel to write to (required)
#[modular_agent(
    kind = "Channel",
    title = "->ExtOut",
    shared,
    category = CATEGORY,
    inputs = [PORT_VALUE],
    string_config(
        name = CONFIG_NAME,
    )
)]
struct ExternalChannelOutModule {
    data: ModuleData,
    channel: Option<ChannelKey>,
}

impl ExternalChannelOutModule {
    fn channel_of(spec: &ModuleSpec) -> Option<ChannelKey> {
        configured_name(spec)
            .filter(|name| !name.is_empty())
            .map(ChannelKey::global)
    }
}

#[async_trait]
impl AsModule for ExternalChannelOutModule {
    // This operator has a separate lifetime/buffering contract. Reject before
    // changing state until its managed-stream semantics are implemented.
    #[cfg(feature = "structured-execution")]
    async fn process_stream(
        &mut self,
        _: ModuleContext,
        _: String,
        _: crate::StreamInput,
    ) -> Result<()> {
        Err(Error::ExecutionContract(
            "ExternalChannelOutModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let channel = Self::channel_of(&spec);
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            channel,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        self.channel = Self::channel_of(&self.data.spec);
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        if let Some(channel) = &self.channel {
            self.ma().write_channel(channel, ctx, value).await;
        }
        Ok(())
    }
}

/// Outputs the values written to a process-wide channel.
///
/// This is where a host's input enters a patch: a value passed to
/// [`ModularAgent::write_channel`](crate::ModularAgent::write_channel) under
/// this module's channel comes out of its output port.
///
/// # Configuration
///
/// - `name`: The channel to listen to (required)
#[modular_agent(
    kind = "Channel",
    title = "ExtIn->",
    shared,
    category = CATEGORY,
    outputs = [PORT_VALUE],
    string_config(
        name = CONFIG_NAME,
    )
)]
struct ExternalChannelInModule {
    data: ModuleData,
    channel: Option<ChannelKey>,
}

impl ExternalChannelInModule {
    fn channel_of(&self) -> Option<ChannelKey> {
        configured_name(&self.data.spec).map(ChannelKey::global)
    }
}

#[async_trait]
impl AsModule for ExternalChannelInModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            channel: None,
        })
    }

    async fn start(&mut self) -> Result<()> {
        self.channel = self.channel_of();
        if let Some(channel) = &self.channel {
            self.ma()
                .subscribe_channel(channel, &self.data.id, PORT_VALUE)?;
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        if let Some(channel) = self.channel.take() {
            self.ma().unsubscribe_channel(&channel, &self.data.id);
        }
        Ok(())
    }

    fn configs_changed(&mut self) -> Result<()> {
        // The subscription belongs to the running state: start() makes it
        // and stop() ends it, so a stopped module has nothing to re-point.
        if self.data.status != ModuleStatus::Start {
            return Ok(());
        }
        let channel = self.channel_of();
        if self.channel != channel {
            if let Some(old) = &self.channel {
                self.ma().unsubscribe_channel(old, &self.data.id);
            }
            if let Some(new) = &channel {
                self.ma()
                    .subscribe_channel(new, &self.data.id, PORT_VALUE)?;
            }
            self.channel = channel;
        }
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        self.output(ctx, PORT_VALUE, value).await
    }
}

/// Writes the values it receives to a channel of its patch.
///
/// Like [`ExternalChannelOutModule`], but only the modules of the same patch
/// share the channel: the same name in another patch is another channel.
/// Where the patch runs as several instances, each instance has the channel
/// to itself, unless the node is set to be shared.
///
/// # Configuration
///
/// - `name`: The channel to write to (required)
#[modular_agent(
    kind = "Channel",
    title = "->LocalOut",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    string_config(
        name = CONFIG_NAME,
    )
)]
struct LocalChannelOutModule {
    data: ModuleData,
    name: Option<String>,
}

#[async_trait]
impl AsModule for LocalChannelOutModule {
    // This operator has a separate lifetime/buffering contract. Reject before
    // changing state until its managed-stream semantics are implemented.
    #[cfg(feature = "structured-execution")]
    async fn process_stream(
        &mut self,
        _: ModuleContext,
        _: String,
        _: crate::StreamInput,
    ) -> Result<()> {
        Err(Error::ExecutionContract(
            "LocalChannelOutModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let name = configured_name(&spec);
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            name,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        self.name = configured_name(&self.data.spec);
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let Some(name) = self.name.as_deref().filter(|name| !name.is_empty()) else {
            return Ok(());
        };
        let channel = local_channel(self, name);
        self.ma().write_channel(&channel, ctx, value).await;
        Ok(())
    }
}

/// Outputs the values written to a channel of its patch.
///
/// Like [`ExternalChannelInModule`], but only the modules of the same patch
/// share the channel: the same name in another patch is another channel.
/// Where the patch runs as several instances, each instance has the channel
/// to itself, unless the node is set to be shared.
///
/// # Configuration
///
/// - `name`: The channel to listen to (required)
#[modular_agent(
    kind = "Channel",
    title = "LocalIn->",
    category = CATEGORY,
    outputs = [PORT_VALUE],
    string_config(
        name = CONFIG_NAME,
    )
)]
struct LocalChannelInModule {
    data: ModuleData,
    channel: Option<ChannelKey>,
}

impl LocalChannelInModule {
    fn channel_of(&self) -> Option<ChannelKey> {
        configured_name(&self.data.spec).map(|name| local_channel(self, &name))
    }
}

#[async_trait]
impl AsModule for LocalChannelInModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            channel: None,
        })
    }

    async fn start(&mut self) -> Result<()> {
        self.channel = self.channel_of();
        if let Some(channel) = &self.channel {
            self.ma()
                .subscribe_channel(channel, &self.data.id, PORT_VALUE)?;
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        if let Some(channel) = self.channel.take() {
            self.ma().unsubscribe_channel(&channel, &self.data.id);
        }
        Ok(())
    }

    fn configs_changed(&mut self) -> Result<()> {
        // Same as ExternalChannelInModule: only a running module is subscribed.
        if self.data.status != ModuleStatus::Start {
            return Ok(());
        }
        let channel = self.channel_of();
        if self.channel != channel {
            if let Some(old) = &self.channel {
                self.ma().unsubscribe_channel(old, &self.data.id);
            }
            if let Some(new) = &channel {
                self.ma()
                    .subscribe_channel(new, &self.data.id, PORT_VALUE)?;
            }
            self.channel = channel;
        }
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        self.output(ctx, PORT_VALUE, value).await
    }
}
