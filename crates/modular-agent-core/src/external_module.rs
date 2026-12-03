//! External and local I/O modules: the modules that read and write channels.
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
//! - [`ExternalInputModule`] (`ExtIn->`): subscribes to a channel and outputs
//!   what is written to it, by
//!   [`ModularAgent::write_channel`](crate::ModularAgent::write_channel) or by
//!   an `->ExtOut` of the same name.
//!
//! - [`ExternalOutputModule`] (`->ExtOut`): writes what it receives to a
//!   channel, which emits
//!   [`ModularAgentEvent::ChannelUpdated`](crate::ModularAgentEvent::ChannelUpdated).
//!
//! ## Local Modules (channels of the patch)
//!
//! - [`LocalInputModule`] (`LocalIn->`) and [`LocalOutputModule`]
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
//!       "def_name": "modular_agent_core::external_module::ExternalInputModule",
//!       "outputs": ["value"],
//!       "configs": { "name": "input" }
//!     },
//!     {
//!       "id": "out",
//!       "def_name": "modular_agent_core::external_module::ExternalOutputModule",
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
use crate::modular_agent::ModularAgent;
use crate::module::{AsModule, Module, ModuleData, ModuleStatus};
use crate::output::ModuleOutput;
use crate::spec::ModuleSpec;
use crate::value::Value;

const CATEGORY: &str = "Core/IO";

const PORT_VALUE: &str = "value";

const CONFIG_NAME: &str = "name";

fn configured_name(spec: &ModuleSpec) -> Option<String> {
    spec.configs
        .as_ref()
        .and_then(|c| c.get_string(CONFIG_NAME).ok())
}

/// Writes the values it receives to a process-wide channel.
///
/// The value becomes the channel's current value, goes to every
/// [`ExternalInputModule`] of the same name, and is announced to the host as
/// [`ModularAgentEvent::ChannelUpdated`](crate::ModularAgentEvent::ChannelUpdated).
///
/// # Configuration
///
/// - `name`: The channel to write to (required)
#[modular_agent(
    kind = "External",
    title = "->ExtOut",
    always_shared,
    category = CATEGORY,
    inputs = [PORT_VALUE],
    string_config(
        name = CONFIG_NAME,
    )
)]
struct ExternalOutputModule {
    data: ModuleData,
    channel: Option<ChannelKey>,
}

impl ExternalOutputModule {
    fn channel_of(spec: &ModuleSpec) -> Option<ChannelKey> {
        configured_name(spec)
            .filter(|name| !name.is_empty())
            .map(ChannelKey::global)
    }
}

#[async_trait]
impl AsModule for ExternalOutputModule {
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
    kind = "External",
    title = "ExtIn->",
    always_shared,
    category = CATEGORY,
    outputs = [PORT_VALUE],
    string_config(
        name = CONFIG_NAME,
    )
)]
struct ExternalInputModule {
    data: ModuleData,
    channel: Option<ChannelKey>,
}

impl ExternalInputModule {
    fn channel_of(&self) -> Option<ChannelKey> {
        configured_name(&self.data.spec).map(ChannelKey::global)
    }
}

#[async_trait]
impl AsModule for ExternalInputModule {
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
/// Like [`ExternalOutputModule`], but only the modules of the same patch
/// share the channel: the same name in another patch is another channel.
///
/// # Configuration
///
/// - `name`: The channel to write to (required)
#[modular_agent(
    kind = "Local",
    title = "->LocalOut",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    string_config(
        name = CONFIG_NAME,
    )
)]
struct LocalOutputModule {
    data: ModuleData,
    name: Option<String>,
}

#[async_trait]
impl AsModule for LocalOutputModule {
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
        let channel = ChannelKey::patch(self.patch_id(), name);
        self.ma().write_channel(&channel, ctx, value).await;
        Ok(())
    }
}

/// Outputs the values written to a channel of its patch.
///
/// Like [`ExternalInputModule`], but only the modules of the same patch
/// share the channel: the same name in another patch is another channel.
///
/// # Configuration
///
/// - `name`: The channel to listen to (required)
#[modular_agent(
    kind = "Local",
    title = "LocalIn->",
    category = CATEGORY,
    outputs = [PORT_VALUE],
    string_config(
        name = CONFIG_NAME,
    )
)]
struct LocalInputModule {
    data: ModuleData,
    channel: Option<ChannelKey>,
}

impl LocalInputModule {
    fn channel_of(&self) -> Option<ChannelKey> {
        configured_name(&self.data.spec).map(|name| ChannelKey::patch(self.patch_id(), name))
    }
}

#[async_trait]
impl AsModule for LocalInputModule {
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
        // Same as ExternalInputModule: only a running module is subscribed.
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
