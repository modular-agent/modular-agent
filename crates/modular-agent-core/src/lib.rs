#![recursion_limit = "256"]
//! # Modular Agent Core
//!
//! A Rust framework that composes modules into an agent with stream-based message orchestration.
//!
//! This crate provides tools and abstractions to create, configure, and run modules
//! in a stream-based architecture. It supports defining module behaviors, managing
//! module flows, and handling module input/output through per-connection queues.
//!
//! ## Core Concepts
//!
//! ### ModularAgent
//!
//! [`ModularAgent`] is the central orchestrator that manages module lifecycle and
//! connections. It maintains module instances, connection maps, and handles events.
//!
//! ### Modules
//!
//! Modules are processing units that take values from the queues of their incoming
//! connections and process them one at a time. A module's output goes straight into the
//! queues of the connections leaving the port; a full queue makes the producer wait.
//! Implement the [`AsModule`] trait to create custom modules, or use the
//! `#[modular_agent]` macro for declarative module definitions.
//!
//! ### Streams
//!
//! Every single send is a one-value stream. Use [`ModuleOutput::open_sequence`]
//! or [`ModularAgent::open_channel_sequence`] to send zero or more values and
//! finish explicitly. Implement [`AsModule::open_stream`] to supply a separate
//! [`StreamReceiver`] for each opening, including overlapping streams on one port.
//!
//! ### Interpreters
//!
//! Applications install language factories with [`ModularAgent::register_interpreter`].
//! A module saves only [`InterpreterConfig`] and supplies its own [`InterpreterPurpose`]
//! to [`ModularAgent::compile_program`]. Use [`ExpressionBinding::configure`]
//! and [`ExpressionBinding::start_stream`] for synchronous expressions. Call
//! [`Program::start`] once per script module run or control call.
//! Scripts emit values through [`ScriptHost`]. Control calls receive a [`Host`]
//! for authorized operations.
//!
//! ### Patches
//!
//! Patches are collections of modules and their connections, defined in JSON format.
//! They can be loaded from files and managed via [`ModularAgent`] methods.
//!
//! ## Quick Start
//!
//! See the [CLI example](https://github.com/modular-agent/modular-agent/blob/main/crates/modular-agent-core/examples/cli.rs)
//! for a complete working example of loading a patch and running modules from the command line.
//!
//! ## Feature Flags
//!
//! - `file` - File handling support (enabled by default)
//! - `image` - Image processing with photon-rs (enabled by default)
//! - `mcp-server` - Built-in MCP server exposing flow-editing tools over streamable HTTP
//! - `workspace` - Workspace settings and patch management
//! - `test-utils` - Testing utilities including TestProbeModule

mod channel;
mod channel_module;
mod config;
mod context;
mod definition;
mod edge;
mod env;
mod error;
mod id;
mod interpreter;
mod message;
mod modular_agent;
mod module;
mod output;
mod patch;
mod registry;
mod runtime;
mod sequence;
mod spec;
mod stream;
mod value;

#[cfg(feature = "mcp-server")]
pub mod mcp_server;

#[cfg(feature = "test-utils")]
pub mod test_utils;

#[cfg(feature = "workspace")]
pub mod workspace;

// re-export async_trait
pub use async_trait::async_trait;

// re-export photon_rs
#[cfg(feature = "image")]
pub use photon_rs::{self, PhotonImage};

// re-export CancellationToken (used by ModuleContext and ModularAgent cancellation APIs)
pub use tokio_util::sync::CancellationToken;

// re-export inventory
pub use inventory;

// re-export FnvIndexMap
pub use fnv;
pub use indexmap;
pub type FnvIndexMap<K, V> = indexmap::IndexMap<K, V, fnv::FnvBuildHasher>;
pub type FnvIndexSet<T> = indexmap::IndexSet<T, fnv::FnvBuildHasher>;

// Re-export the crate under its canonical name for proc-macros.
pub extern crate self as modular_agent_core;

// Re-exports modular_agent_macros
pub use modular_agent_macros::modular_agent;

pub use channel::{ChannelKey, ChannelScope};
pub use config::{ModuleConfigs, ModuleConfigsMap};
pub use context::ModuleContext;
pub use definition::{ModuleConfigSpec, ModuleConfigSpecs, ModuleDefinition, ModuleDefinitions};
pub use edge::{DEFAULT_EDGE_CAPACITY, EdgePolicy, PortPolicy};
pub use env::{CONFIG_DIR_ENV, CONFIG_DIR_NAME, expand_vars, user_config_dir};
pub use error::{Error, Result};
pub use interpreter::{
    ControlExecution, Execution, ExecutionContext, ExpressionBinding, ExpressionExecution, Host,
    Interpreter, InterpreterConfig, InterpreterPurpose, Program, ProgramBinding, ScriptExecution,
    ScriptHost, StreamExpression,
};
pub use modular_agent::{EventEnvelope, ModularAgent, ModularAgentEvent, QueueDepth, SharedModule};
pub use module::{
    AsModule, HasModuleData, Module, ModuleData, ModuleEditError, ModuleEditResult, ModuleLogLevel,
    ModuleStatus, new_module_boxed,
};
pub use output::ModuleOutput;
pub use patch::{Patch, PatchInfo, validate_patch_name};
pub use registry::ModuleRegistration;
pub use sequence::{SequenceWriter, StreamReceiver, StreamStart};
pub use spec::{ConnectionSpec, ModuleSpec, PatchSpec, PatchSpecs};
pub use stream::StreamEvent;
pub use value::{Value, ValueArray, ValueMap, ValueObject, parse_index};
