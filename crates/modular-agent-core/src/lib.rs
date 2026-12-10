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
//! - `llm` - LLM integration with Message/ToolCall types (enabled by default)
//! - `mcp` - Model Context Protocol integration (enabled by default)
//! - `http` - HTTP routes that crates add to the host's server
//! - `mcp-server` - Built-in MCP server exposing flow-editing tools over streamable HTTP
//! - `test-utils` - Testing utilities including TestProbeModule
//! - `structured-execution` - Structured child calls, managed streams and scoped state (opt-in)

mod channel;
mod channel_module;
#[cfg(feature = "structured-execution")]
mod composition;
mod config;
mod context;
mod definition;
mod delivery;
mod edge;
mod env;
mod error;
#[cfg(feature = "structured-execution")]
mod execution;
#[cfg(feature = "structured-execution")]
mod execution_local;
#[cfg(feature = "structured-execution")]
mod execution_queue;
mod flow_local;
mod id;
mod instance;
mod instance_module;
#[cfg(feature = "structured-execution")]
mod managed_stream;
mod message;
mod modular_agent;
mod module;
#[cfg(feature = "structured-execution")]
mod module_scope;
mod output;
mod patch;
mod registry;
mod resource;
mod runtime;
mod saved;
mod spec;
mod stream;
mod value;

#[cfg(feature = "http")]
pub mod http;
#[cfg(feature = "llm")]
pub mod llm;
#[cfg(feature = "llm")]
pub mod session;
pub mod tool;
pub mod trace;

#[cfg(feature = "mcp")]
pub mod mcp;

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

// re-export im
pub use im;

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
#[cfg(feature = "structured-execution")]
pub use composition::{
    BranchResult, CallBody, CallHandle, CallResult, FailurePolicy, GroupOptions, GroupResult,
    OutputSubflowCall, ResultOrder, StreamCollector, SubflowCall, SubflowPort, call_body,
};
pub use config::{ModuleConfigs, ModuleConfigsMap};
#[cfg(feature = "structured-execution")]
pub use context::InputOrigin;
pub use context::ModuleContext;
pub use definition::{ModuleConfigSpec, ModuleConfigSpecs, ModuleDefinition, ModuleDefinitions};
pub use edge::{DEFAULT_EDGE_CAPACITY, EdgePolicy, PortPolicy};
pub use env::{CONFIG_DIR_ENV, CONFIG_DIR_NAME, expand_vars, user_config_dir};
pub use error::{Error, Result};
#[cfg(feature = "structured-execution")]
pub use execution::{ExecutionHandle, ExecutionId, ExecutionOutcome, ExecutionScope};
#[cfg(feature = "structured-execution")]
pub use execution_local::ExecutionLocal;
#[cfg(feature = "structured-execution")]
pub use execution_queue::{
    AdmissionPolicy, ExecutionPolicy, ExecutionQueue, ExecutionQueueOptions, RequestHandle,
    RequestResult,
};
pub use flow_local::{FLOW_LOCAL_DEFAULT_CAPACITY, FlowLocal};
pub use instance::{InstanceId, InstanceInfo, InstanceKey, InstanceLifetime, ScopedInstance};
#[cfg(feature = "llm")]
pub use llm::{
    ContentBlock, Message, MessageContent, MessageEvent, ToolCall, ToolCallFunction, Usage,
    estimate_context_tokens, estimate_message_tokens,
};
#[cfg(feature = "structured-execution")]
pub use managed_stream::{
    StreamHandle, StreamId, StreamInput, StreamNotification, StreamOutcome, StreamReceiver,
};
pub use modular_agent::{EventEnvelope, ModularAgent, ModularAgentEvent, QueueDepth, SharedModule};
pub use module::{
    AsModule, HasModuleData, Module, ModuleData, ModuleLogLevel, ModuleStatus, new_module_boxed,
};
#[cfg(feature = "structured-execution")]
pub use module_scope::ModuleScope;
pub use output::ModuleOutput;
pub use patch::{Patch, PatchInfo, validate_patch_name};
pub use registry::ModuleRegistration;
pub use resource::{Resource, ResourceOptions};
pub use saved::{
    DirSavedStore, InMemorySavedStore, Saved, SavedAddress, SavedInstance, SavedJournal, SavedSlot,
    SavedStore,
};
#[cfg(feature = "llm")]
pub use session::{SessionEntry, build_context, build_context_with_ids, build_history};
pub use spec::{ConnectionSpec, FrameSpec, ModuleSpec, PatchSpec, PatchSpecs};
pub use stream::StreamEvent;
pub use value::{Value, ValueMap, parse_index};
