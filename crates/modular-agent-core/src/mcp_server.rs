//! Built-in MCP server exposing flow-editing tools over streamable HTTP.
//!
//! External agents (e.g. Claude Code) connect to `<host>/mcp` and use
//! fine-grained tools (`add_module`, `add_connection`, `start_patch`, ...) to
//! build and run workflows. All tools are thin wrappers over [`ModularAgent`]
//! methods plus pre-validation that turns mistakes (wrong definition names,
//! wrong port names) into self-correctable error messages.
//!
//! [`mcp_router`] returns an axum Router serving `/mcp`; the host owns the
//! listener, so it can serve other routes (e.g. a health check) on the same
//! port. When [`McpServerConfig::token`] is set, every request must carry an
//! `Authorization: Bearer <token>` header; without a token the server is
//! unauthenticated, so a host should bind it to loopback only. Requests whose
//! `Host` is not loopback or listed in [`McpServerConfig::allowed_hosts`] are
//! rejected (DNS rebinding protection).
//!
//! # Example
//!
//! ```rust,no_run
//! use modular_agent_core::ModularAgent;
//! use modular_agent_core::mcp_server::{McpServerConfig, mcp_router};
//! use tokio_util::sync::CancellationToken;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let ma = ModularAgent::init()?;
//! ma.ready().await?;
//! let (router, handle) = mcp_router(
//!     ma,
//!     McpServerConfig {
//!         patches_dir: Some("/path/to/patches".into()),
//!         token: Some("secret".into()),
//!         ..Default::default()
//!     },
//! );
//! let listener = tokio::net::TcpListener::bind("127.0.0.1:8765").await?;
//! let shutdown = CancellationToken::new();
//! let server = tokio::spawn(
//!     axum::serve(listener, router)
//!         .with_graceful_shutdown(shutdown.clone().cancelled_owned())
//!         .into_future(),
//! );
//! // ... later: end the MCP sessions first, or open SSE streams keep the
//! // graceful shutdown waiting.
//! handle.stop().await;
//! shutdown.cancel();
//! server.await??;
//! # Ok(())
//! # }
//! ```

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use axum::{
    extract::Request,
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::wrapper::{Json, Parameters},
    model::{
        CallToolResult, ContentBlock, Implementation, JsonObject, ServerCapabilities, ServerConfig,
    },
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::channel::{ChannelKey, ChannelScope};
use crate::config::ModuleConfigs;
use crate::context::ModuleContext;
use crate::definition::ModuleDefinition;
use crate::edge::EdgePolicy;
use crate::error::{Error, Result};
use crate::modular_agent::{ModularAgent, ModularAgentEvent};
use crate::patch::validate_patch_name;
use crate::saved::SavedInstance;
use crate::spec::{ConnectionSpec, FrameSpec, ModuleSpec, PatchSpec};
use crate::value::Value;

const SERVER_INSTRUCTIONS: &str = r#"Modular Agent flow editor.

FLOW MODEL
- A patch is a workflow graph: modules (nodes) connected by directed edges.
- Each module is an instance of a module definition, identified by def_name
  (a fully-qualified Rust path, e.g. "modular_agent_llm::chat::ChatModule").
- A connection routes values from a source module's output port to a target
  module's input port. Port names must exactly match the definition's ports.
- Special ports:
  - Every module has an implicit "err" output port emitting error messages.
  - A target_handle of the form "config:<key>" writes incoming values into
    the target module's config <key> instead of a regular input port.

LAYOUT CONVENTION
- Node position and size are stored as x, y, width, height fields on the
  module spec (pixels). The editor grid unit is 240: place nodes at multiples
  of 240 and lay flows out left to right (x grows in the data-flow
  direction). When width/height are omitted, the editor sizes the node from
  the module definition's hints (grid-unit multipliers, default 1x1 grid
  unit), so omitting them is usually the right choice. Definitions with a
  free_size hint do not follow the 240 grid; their hint sizes are pixels.
- add_module accepts x/y/width/height directly; update_module_spec changes
  them later, e.g. patch {"x": 480, "y": 240}.

DYNAMIC CONFIGS AND PORTS
- Some modules generate additional configs and ports from a config value
  (e.g. Switch's "n" controls the conditions c0..c(n-1) and the numbered
  output ports). The definition only lists the initial ones; the keys valid
  right now are the "configs" of the live module spec, as returned by
  add_module and get_patch_spec.

SECRETS AND GLOBAL CONFIGS
- API keys and tokens (Slack bot/app tokens, LLM API keys, ...) are GLOBAL
  configurations attached to a module definition. The user sets them in the
  application settings. They are not settable through this server and must
  NEVER be written into a module instance's configs.

TYPICAL WORKFLOW
1. list_module_definitions to discover modules (get_module_definition for
   details on one).
2. create_patch, then add_module per node and add_connection per edge.
3. save_patch to persist, start_patch / stop_patch to run.

VERIFYING A FLOW
1. start_patch to run the workflow.
2. write_channel to feed a test value into a channel (an
   ExternalChannelInModule's configured name), or wait for a real event source
   (e.g. a Slack message).
3. Poll get_external_outputs and get_module_errors. Both return latest_seq;
   pass it back as since_seq on the next call to receive only new records.
   dropped > 0 means the collector fell behind the event stream and some
   records were lost before capture.
4. stop_patch when done.

WORKED EXAMPLE - "listen to a Slack channel, send each message to a chat
LLM, post the reply back to Slack":
  A: modular_agent_slack::modules::SlackListenerModule   at x=0,   y=0
  B: modular_agent_slack::modules::SlackToMessageModule  at x=240, y=0
  C: modular_agent_llm::chat::ChatModule                at x=480, y=0
  D: modular_agent_slack::modules::SlackPostModule       at x=720, y=0
Connections:
  A.value   -> B.value
  B.message -> C.message
  C.message -> D.message
Slack tokens and the LLM API key are global configs set by the user."#;

/// Configuration for [`mcp_router`].
#[derive(Clone, Default)]
pub struct McpServerConfig {
    /// Root directory where the `save_patch` tool writes patch JSON files
    /// (`<patches_dir>/<name>.json`). When `None`, saving is unavailable.
    pub patches_dir: Option<PathBuf>,
    /// Bearer token required on every request. `None` disables
    /// authentication.
    pub token: Option<String>,
    /// Hosts accepted in the `Host` header on top of the loopback ones
    /// (`localhost`, `127.0.0.1`, `::1`): the names clients use to reach a
    /// server listening beyond loopback. Entries are `host` or `host:port`.
    pub allowed_hosts: Vec<String>,
}

/// Handle to the MCP sessions and event collector behind a router returned
/// by [`mcp_router`]. Dropping it does NOT stop them; call
/// [`stop`](Self::stop).
pub struct McpServerHandle {
    cancel: CancellationToken,
    collector: tokio::task::JoinHandle<()>,
}

impl McpServerHandle {
    /// Terminates active MCP sessions and waits for the event collector to
    /// finish. Call this before shutting down the HTTP server: an open
    /// session's SSE stream otherwise keeps a graceful shutdown waiting.
    pub async fn stop(self) {
        self.cancel.cancel();
        if let Err(e) = self.collector.await {
            log::warn!("MCP event collector join error: {}", e);
        }
    }
}

/// Build the built-in MCP server as an axum Router serving `/mcp`.
///
/// The host binds the listener and serves the router, alone or merged with
/// its own routes. Must be called within a Tokio runtime: it spawns the task
/// that collects runtime events for the polling tools.
pub fn mcp_router(ma: ModularAgent, config: McpServerConfig) -> (axum::Router, McpServerHandle) {
    // Stamp here so every change made through MCP tools carries the "mcp"
    // origin even if the host passes a plain handle.
    let ma = ma.with_origin("mcp");

    let cancel = CancellationToken::new();

    // One ring shared by all sessions: runtime events keep accumulating
    // while no session is polling, so a session connecting later still sees
    // recent errors/outputs.
    let ring = Arc::new(EventRing::new());
    let collector = tokio::spawn(run_event_collector(
        ma.clone(),
        ring.clone(),
        cancel.child_token(),
    ));

    let http_config =
        StreamableHttpServerConfig::default().with_cancellation_token(cancel.child_token());
    let allowed_hosts = http_config
        .allowed_hosts
        .iter()
        .cloned()
        .chain(config.allowed_hosts)
        .collect::<Vec<_>>();
    let http_config = http_config.with_allowed_hosts(allowed_hosts);

    let patches_dir = config.patches_dir;
    let service = StreamableHttpService::new(
        {
            let ma = ma.clone();
            let ring = ring.clone();
            move || {
                Ok(McpServer::new(
                    ma.clone(),
                    patches_dir.clone(),
                    ring.clone(),
                ))
            }
        },
        LocalSessionManager::default().into(),
        http_config,
    );
    let mut router = axum::Router::new().nest_service("/mcp", service);
    if let Some(token) = config.token {
        let expected: Arc<str> = token.into();
        router = router.route_layer(middleware::from_fn(move |req: Request, next: Next| {
            let expected = expected.clone();
            async move { require_bearer(expected, req, next).await }
        }));
    }

    (router, McpServerHandle { cancel, collector })
}

// --- Bearer authentication ---

/// Constant-time byte comparison: XOR-folds all byte pairs so response
/// timing does not reveal the position of the first mismatch. The length
/// check leaks only the token length.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn require_bearer(expected: Arc<str>, req: Request, next: Next) -> Response {
    let authorized = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| constant_time_eq(t.as_bytes(), expected.as_bytes()));
    if authorized {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response()
    }
}

// --- Runtime event ring buffer ---

const RING_CAPACITY: usize = 200;
const DEFAULT_POLL_LIMIT: usize = 50;

/// Upper bound on waiting for a module's mutex when resolving the patch id
/// of a captured error; see [`run_event_collector`].
const PATCH_ID_RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

// JsonSchema so the error-polling tool can expose a typed output schema.
#[derive(Clone, Serialize, JsonSchema)]
struct ErrorRecord {
    seq: u64,
    time_ms: u64,
    patch_id: Option<String>,
    module_id: String,
    message: String,
}

#[derive(Clone, Serialize)]
struct OutputRecord {
    seq: u64,
    time_ms: u64,
    channel: String,
    value: Value,
}

/// Bounded capture of runtime events for polling tools. `seq` is a single
/// monotonic counter across both buffers; each buffer stores records in
/// seq order, so paging with the seq of the last returned record as
/// since_seq never loses a record and never returns one twice.
struct EventRing {
    seq: AtomicU64,
    dropped: AtomicU64,
    errors: Mutex<VecDeque<ErrorRecord>>,
    outputs: Mutex<VecDeque<OutputRecord>>,
}

impl EventRing {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            errors: Mutex::new(VecDeque::new()),
            outputs: Mutex::new(VecDeque::new()),
        }
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    // Seq allocation happens while the buffer lock is held so the deque is
    // always sorted by seq — a record can never appear "behind" one a
    // reader has already seen, which the paging cursor depends on.

    fn push_error(
        &self,
        time_ms: u64,
        patch_id: Option<String>,
        module_id: String,
        message: String,
    ) {
        let mut errors = self.errors.lock();
        if errors.len() >= RING_CAPACITY {
            errors.pop_front();
        }
        errors.push_back(ErrorRecord {
            seq: self.next_seq(),
            time_ms,
            patch_id,
            module_id,
            message,
        });
    }

    fn push_output(&self, time_ms: u64, channel: String, value: Value) {
        let mut outputs = self.outputs.lock();
        if outputs.len() >= RING_CAPACITY {
            outputs.pop_front();
        }
        outputs.push_back(OutputRecord {
            seq: self.next_seq(),
            time_ms,
            channel,
            value,
        });
    }

    /// Oldest-first page of errors after `since_seq`; truncated to `limit`
    /// so the caller can continue from the last returned seq.
    fn collect_errors(
        &self,
        patch_id: Option<&str>,
        since_seq: u64,
        limit: usize,
    ) -> Vec<ErrorRecord> {
        let errors = self.errors.lock();
        let mut result: Vec<ErrorRecord> = errors
            .iter()
            .filter(|r| r.seq > since_seq)
            .filter(|r| patch_id.is_none_or(|p| r.patch_id.as_deref() == Some(p)))
            .cloned()
            .collect();
        result.truncate(limit);
        result
    }

    /// Oldest-first page of external outputs after `since_seq`.
    fn collect_outputs(
        &self,
        channel: Option<&str>,
        since_seq: u64,
        limit: usize,
    ) -> Vec<OutputRecord> {
        let outputs = self.outputs.lock();
        let mut result: Vec<OutputRecord> = outputs
            .iter()
            .filter(|r| r.seq > since_seq)
            .filter(|r| channel.is_none_or(|c| r.channel == c))
            .cloned()
            .collect();
        result.truncate(limit);
        result
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn run_event_collector(ma: ModularAgent, ring: Arc<EventRing>, cancel: CancellationToken) {
    let mut rx = ma.subscribe();
    loop {
        let envelope = tokio::select! {
            _ = cancel.cancelled() => break,
            recv = rx.recv() => match recv {
                Ok(envelope) => envelope,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    ring.dropped.fetch_add(n, Ordering::Relaxed);
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };
        match envelope.event {
            ModularAgentEvent::ModuleError(module_id, message) => {
                // Resolve the patch at capture time: once the module is
                // gone the mapping is unrecoverable. The module mutex is
                // held for the whole duration of process() and errors are
                // emitted while it is still held, so an unbounded lock
                // here could stall capture behind a long-running module
                // until broadcast events are dropped as Lagged. A short
                // bounded wait resolves the common case (the module loop
                // releases the lock right after emitting) and otherwise
                // records the error without a patch id.
                let patch_id = match ma.get_module(&module_id) {
                    Some(module) => {
                        match tokio::time::timeout(PATCH_ID_RESOLVE_TIMEOUT, module.lock()).await {
                            Ok(module) => Some(module.patch_id().to_string()),
                            Err(_) => None,
                        }
                    }
                    None => None,
                };
                ring.push_error(now_ms(), patch_id, module_id, message);
            }
            // The channels of a patch are its own wiring: only the
            // process-wide ones are outputs to a client.
            ModularAgentEvent::ChannelUpdated { channel, value }
                if channel.scope == ChannelScope::Global =>
            {
                ring.push_output(now_ms(), channel.name, value);
            }
            _ => {}
        }
    }
}

struct McpServer {
    ma: ModularAgent,
    patches_dir: Option<PathBuf>,
    ring: Arc<EventRing>,
}

impl McpServer {
    fn new(ma: ModularAgent, patches_dir: Option<PathBuf>, ring: Arc<EventRing>) -> Self {
        Self {
            ma,
            patches_dir,
            ring,
        }
    }
}

// Text-ack tools return Result<CallToolResult, McpError>; JSON-returning
// tools return Result<Json<T>, CallToolResult> so the #[tool] macro derives
// an output_schema from T and Json<T> produces structured_content (plus a
// JSON-string text fallback for older clients). In both shapes, failures an
// external agent can fix by itself (wrong names, invalid values) are
// reported as is_error results (err_text / err), not protocol errors.
fn ok_text(text: impl Into<String>) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn err_text(text: impl Into<String>) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![ContentBlock::text(text)]))
}

/// is_error result for the Err arm of structured-output tools.
fn err(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text)])
}

fn ok_json(value: &impl serde::Serialize) -> Result<Json<JsonObject>, CallToolResult> {
    match serde_json::to_value(value) {
        Ok(JsonValue::Object(map)) => Ok(Json(map)),
        Ok(other) => Err(err(format!("Result is not a JSON object: {other}"))),
        Err(e) => Err(err(format!("Failed to serialize result: {e}"))),
    }
}

/// Error text for a module id that has no live instance.
///
/// A spec-only module (its definition is not registered in this build) is
/// still listed by get_patch_spec, so pointing the caller there would send
/// it in circles; name the unregistered definition instead. Only a truly
/// absent id gets the get_patch_spec hint. `role` is the label used for the
/// module in the message ("Module", "Source module", ...).
async fn missing_module_text(ma: &ModularAgent, role: &str, module_id: &str) -> String {
    match ma.find_stored_module_spec(module_id).await {
        Some(spec) => format!(
            "{role} \"{module_id}\" exists in the patch, but its definition \"{}\" is not \
             registered in this build, so this tool cannot operate on it.",
            spec.def_name
        ),
        None => format!("{role} \"{module_id}\" not found. Use get_patch_spec to list module ids."),
    }
}

/// Maps a patch-name error to guidance the calling module can act on.
fn patch_error_text(e: Error) -> String {
    match e {
        Error::PatchNameExists(name) => format!(
            "Patch name \"{name}\" already exists. Use list_patches to see open patches \
             (and their ids), then pick a different name or work with the existing patch."
        ),
        e => e.to_string(),
    }
}

/// Strips `config_specs` (per-config UI metadata) from serialized module
/// specs: it is bulky and irrelevant for external editing modules.
fn strip_config_specs(value: &mut JsonValue) {
    if let Some(obj) = value.as_object_mut() {
        obj.remove("config_specs");
    }
}

fn patch_spec_result(spec: &PatchSpec) -> Result<Json<JsonObject>, CallToolResult> {
    let Json(mut map) = ok_json(spec)?;
    if let Some(modules) = map.get_mut("modules").and_then(|a| a.as_array_mut()) {
        for module in modules {
            strip_config_specs(module);
        }
    }
    Ok(Json(map))
}

/// Truncates long default values so the definition listing stays compact.
fn compact_default(value: &Value) -> String {
    let mut s = serde_json::to_string(value).unwrap_or_else(|_| "?".into());
    if s.chars().count() > 40 {
        s = format!("{}\u{2026}", s.chars().take(40).collect::<String>());
    }
    s
}

fn definition_line(def: &ModuleDefinition) -> String {
    let title = def.title.as_deref().unwrap_or("-");
    let category = def.category.as_deref().unwrap_or("-");
    let description = def
        .description
        .as_deref()
        .and_then(|d| d.lines().next())
        .unwrap_or("")
        .trim();
    let inputs = def
        .inputs
        .as_deref()
        .map(|p| p.join(","))
        .unwrap_or_default();
    let outputs = def
        .outputs
        .as_deref()
        .map(|p| p.join(","))
        .unwrap_or_default();
    let configs = def
        .configs
        .iter()
        .flatten()
        .filter(|(_, spec)| !spec.hidden && !spec.readonly)
        .map(|(key, spec)| {
            format!(
                "{key}:{}={}",
                spec.type_.as_deref().unwrap_or("any"),
                compact_default(&spec.value)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{} | {title} ({category}) | {description} | in: {inputs} | out: {outputs} | configs: {configs}",
        def.name
    )
}

/// Rejects global config keys: secrets live in the application settings and
/// must never be written onto a module instance. Global configs belong to the
/// definition, so this check never needs a live spec.
fn reject_global_config_keys<'a>(
    def: &ModuleDefinition,
    keys: impl Iterator<Item = &'a String>,
) -> Result<(), String> {
    for key in keys {
        if def
            .global_configs
            .as_ref()
            .is_some_and(|g| g.contains_key(key))
        {
            return Err(format!(
                "\"{key}\" is a GLOBAL configuration of {}. Global configs (API keys, tokens, secrets) \
                 are set by the user in the application settings and must never be set on a module instance.",
                def.name
            ));
        }
    }
    Ok(())
}

/// Checks candidate config keys against a module definition and, when the
/// instance already exists, against its live spec.
///
/// Modules such as Switch generate `c0`..`c(n-1)` from their `n` config in
/// `new()` / `configs_changed()`, so the definition alone does not know which
/// keys an instance accepts; `live` is the authority whenever it is
/// available. Keys starting with `_` are the stale keys parked by
/// [`ModuleDefinition::reconcile_spec`] and are never settable.
fn validate_config_keys<'a>(
    def: &ModuleDefinition,
    live: Option<&ModuleSpec>,
    keys: impl Iterator<Item = &'a String>,
) -> Result<(), String> {
    let keys: Vec<&String> = keys.collect();
    reject_global_config_keys(def, keys.iter().copied())?;

    let live_keys: Option<Vec<&str>> = live.and_then(|spec| {
        let config_specs = spec.config_specs.as_ref();
        let configs = spec.configs.as_ref();
        if config_specs.is_none() && configs.is_none() {
            return None;
        }
        let mut merged: Vec<&str> = Vec::new();
        for key in config_specs
            .into_iter()
            .flat_map(|cs| cs.keys())
            .chain(configs.into_iter().flat_map(|c| c.keys()))
        {
            if !merged.contains(&key.as_str()) {
                merged.push(key);
            }
        }
        Some(merged)
    });

    let valid_list = || {
        let valid: Vec<&str> = match &live_keys {
            Some(live_keys) => live_keys.clone(),
            None => def
                .configs
                .iter()
                .flatten()
                .map(|(k, _)| k.as_str())
                .collect(),
        };
        valid
            .into_iter()
            .filter(|k| !k.starts_with('_'))
            .collect::<Vec<_>>()
            .join(", ")
    };

    for key in keys {
        if key.starts_with('_') {
            return Err(format!(
                "Config \"{key}\" of {} is reserved: keys starting with \"_\" hold values parked by a \
                 definition change and cannot be set. Valid configs: [{}]",
                def.name,
                valid_list()
            ));
        }
        let known = match &live_keys {
            Some(live_keys) => live_keys.contains(&key.as_str()),
            None => def.configs.as_ref().is_some_and(|c| c.contains_key(key)),
        };
        if !known {
            return Err(format!(
                "Unknown config \"{key}\" for {}. Valid configs: [{}]",
                def.name,
                valid_list()
            ));
        }
    }
    Ok(())
}

fn json_to_value(key: &str, value: JsonValue) -> Result<Value, String> {
    serde_json::from_value(value).map_err(|e| format!("Invalid value for config \"{key}\": {e}"))
}

// --- Tool parameter types ---

#[derive(Deserialize, JsonSchema)]
struct GetModuleDefinitionParams {
    /// Fully-qualified module definition name (as listed by list_module_definitions).
    def_name: String,
}

#[derive(Deserialize, JsonSchema)]
struct CreatePatchParams {
    /// Patch name; use '/' for folders (e.g. "MyFolder/MyPatch").
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct PatchIdParams {
    /// Patch id (as returned by create_patch / list_patches).
    patch_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct AddModuleParams {
    /// Patch id to add the module to.
    patch_id: String,
    /// Fully-qualified module definition name.
    def_name: String,
    /// Initial config values (key -> value). Only per-instance configs
    /// declared by the definition are allowed; never pass secrets here.
    /// Some modules derive further configs and ports from a config such as
    /// "n" (e.g. Switch); pass that config here and the keys it generates
    /// become settable - the returned spec lists them.
    configs: Option<serde_json::Map<String, JsonValue>>,
    /// Node x position in pixels (grid unit 240).
    x: Option<f64>,
    /// Node y position in pixels (grid unit 240).
    y: Option<f64>,
    /// Node width in pixels. If omitted, the editor sizes the node from the
    /// definition's hints (grid-unit multipliers; usually leave unset).
    /// Definitions with a free_size hint do not follow the 240 grid.
    width: Option<f64>,
    /// Node height in pixels. If omitted, the editor sizes the node from the
    /// definition's hints (grid-unit multipliers; usually leave unset).
    /// Definitions with a free_size hint do not follow the 240 grid.
    height: Option<f64>,
    /// Id of the frame to put the module in (see add_frame). Omit for a
    /// module in no frame.
    frame: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct UpdateModuleSpecParams {
    /// Module id (as shown in get_patch_spec).
    module_id: String,
    /// Partial spec patch. Recognized keys: "configs" (object, merged into
    /// current configs), "disabled" (bool), and layout/extension fields such
    /// as "x", "y", "width", "height", "title". A null extension value
    /// removes that field. "id", "node_id" and "def_name" cannot be changed,
    /// and "frame" is changed with set_module_frame.
    patch: serde_json::Map<String, JsonValue>,
}

#[derive(Deserialize, JsonSchema)]
struct AddFrameParams {
    /// Patch id to add the frame to.
    patch_id: String,
    /// Id of the frame this one is in. A frame inside a frame is not
    /// supported yet, so a parent is rejected.
    parent: Option<String>,
    /// Dot-separated path to the key in a value entering the frame (e.g.
    /// "thread"), which names the instance the value goes to. Omit when the
    /// values carry no key.
    key: Option<String>,
    /// Frame x position in pixels, in the coordinates the modules use.
    x: Option<f64>,
    /// Frame y position in pixels, in the coordinates the modules use.
    y: Option<f64>,
    /// Frame width in pixels.
    width: Option<f64>,
    /// Frame height in pixels.
    height: Option<f64>,
    /// Name shown on the frame.
    title: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct UpdateFrameParams {
    /// Patch id containing the frame.
    patch_id: String,
    /// Frame id (as shown under "frames" in get_patch_spec).
    frame_id: String,
    /// Partial spec patch. Recognized keys: "key" (string), "parent" (frame
    /// id or null), and layout/extension fields such as "x", "y", "width",
    /// "height", "title". A null extension value removes that field. "id"
    /// cannot be changed.
    patch: serde_json::Map<String, JsonValue>,
}

#[derive(Deserialize, JsonSchema)]
struct RemoveFrameParams {
    /// Patch id containing the frame.
    patch_id: String,
    /// Frame id to remove.
    frame_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct SetModuleFrameParams {
    /// Patch id containing the module.
    patch_id: String,
    /// Module id (as shown in get_patch_spec).
    module_id: String,
    /// Id of the frame to put the module in. Omit or pass null to take the
    /// module out of its frame.
    frame: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct SetModuleConfigsParams {
    /// Module id (as shown in get_patch_spec).
    module_id: String,
    /// Config values to set (key -> value); merged into current configs.
    configs: serde_json::Map<String, JsonValue>,
}

#[derive(Deserialize, JsonSchema)]
struct RemoveModuleParams {
    /// Patch id containing the module.
    patch_id: String,
    /// Module id to remove.
    module_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct ConnectionParams {
    /// Patch id containing both modules.
    patch_id: String,
    /// Source module id.
    source: String,
    /// Output port name on the source module (or "err").
    source_handle: String,
    /// Target module id.
    target: String,
    /// Input port name on the target module, or "config:<key>".
    target_handle: String,
}

#[derive(Deserialize, JsonSchema)]
struct AddConnectionParams {
    #[serde(flatten)]
    connection: ConnectionParams,
    /// What happens to a value that arrives while the connection's queue is
    /// full: "wait" (the source module waits for room), "drop_new" (the
    /// arriving value is discarded) or "drop_old" (the oldest queued value
    /// is discarded). Omit to follow the target port's default, which is
    /// "wait" unless the module type says otherwise. "Latest only" is
    /// "drop_old" with capacity 1. No effect on a "config:<key>" target,
    /// which has no queue.
    policy: Option<String>,
    /// Number of values the connection's queue holds, at least 1. Omit to
    /// follow the target port's default, which is 256 unless the module
    /// type says otherwise. No effect on a "config:<key>" target.
    capacity: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct SavePatchParams {
    /// Patch id to save.
    patch_id: String,
    /// Patch name to save as (relative path without extension, '/' for
    /// folders). Defaults to the patch's current name.
    name: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ClearSavedParams {
    /// Patch name (not the id); the patch does not have to be open.
    patch_name: String,
    /// Only the values of the node with this node id (the "node_id" of a
    /// module in get_patch_spec). Not together with frame_id.
    node_id: Option<String>,
    /// Only the values of the nodes now in the frame with this id (as shown
    /// under "frames" in get_patch_spec). The patch has to be open.
    frame_id: Option<String>,
    /// Only the values of the instance with this key. A key names an
    /// instance within one frame, so it needs frame_id or node_id.
    instance_key: Option<String>,
    /// Only the values of the primary instance. Not together with
    /// instance_key.
    primary: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct WriteChannelParams {
    /// Channel name (the name configured on an ExternalChannelInModule in a
    /// running patch).
    channel: String,
    /// JSON value to send into the channel.
    value: JsonValue,
}

#[derive(Deserialize, JsonSchema)]
struct GetModuleErrorsParams {
    /// Only return errors from this patch.
    patch_id: Option<String>,
    /// Poll cursor: only return records with seq greater than this. Use the
    /// latest_seq from a previous call; it equals the seq of the last
    /// record that call returned.
    since_seq: Option<u64>,
    /// Maximum number of records to return, oldest first (default 50).
    limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct GetExternalOutputsParams {
    /// Only return outputs on this channel.
    channel: Option<String>,
    /// Poll cursor: only return records with seq greater than this. Use the
    /// latest_seq from a previous call; it equals the seq of the last
    /// record that call returned.
    since_seq: Option<u64>,
    /// Maximum number of records to return, oldest first (default 50).
    limit: Option<usize>,
}

// --- Tool response types ---
//
// Fixed-shape responses get local structs so the derived output_schema is
// meaningful. Dynamic payloads (definitions, specs) use Json<JsonObject>:
// their shape follows core types that intentionally do not derive JsonSchema,
// while JsonObject still derives `{"type": "object"}`. Json<JsonValue> would
// derive the unconstrained schema (no "type"), which strict clients such as
// Claude Code reject — failing the whole listTools call. For the same reason
// every structured payload must be a JSON object at the top level, never an
// array.

#[derive(Serialize, JsonSchema)]
struct ListPatchesResponse {
    /// Open patches; each entry carries id, name and running state.
    patches: Vec<JsonValue>,
}

#[derive(Serialize, JsonSchema)]
struct CreatePatchResponse {
    /// Id of the created patch, used by all other patch tools.
    patch_id: String,
}

#[derive(Serialize, JsonSchema)]
struct GetPatchInstancesResponse {
    /// Instances of the patch's frames, frame by frame, oldest first. Each
    /// entry carries frame (id of the frame), id (lifetime: "persistent" or
    /// "scoped", and value: the key), stale (the patch changed since, so an
    /// instance made now would differ) and modules (node id -> id of the
    /// instance's copy of that module).
    instances: Vec<JsonValue>,
}

#[derive(Serialize, JsonSchema)]
struct GetModuleErrorsResponse {
    /// Seq of the last record returned; pass it back as since_seq on the
    /// next call to receive only newer records.
    latest_seq: u64,
    /// Number of events lost because the collector fell behind the event
    /// stream.
    dropped: u64,
    /// Captured module errors, oldest first.
    errors: Vec<ErrorRecord>,
}

#[derive(Serialize, JsonSchema)]
struct GetExternalOutputsResponse {
    /// Seq of the last record returned; pass it back as since_seq on the
    /// next call to receive only newer records.
    latest_seq: u64,
    /// Number of events lost because the collector fell behind the event
    /// stream.
    dropped: u64,
    /// Captured external outputs, oldest first. Each record carries seq,
    /// time_ms, channel and value fields.
    outputs: Vec<JsonValue>,
}

// --- Tools ---

#[tool_router]
impl McpServer {
    /// List all available module definitions in a compact one-line-per-module
    /// format. Hidden/readonly configs and global configs are omitted.
    #[tool]
    async fn list_module_definitions(&self) -> Result<CallToolResult, McpError> {
        let defs = self.ma.get_module_definitions();
        let mut lines = vec![
            "Format: def_name | Title (Category) | description | in: input_ports | out: output_ports | configs: key:type=default, ...".to_string(),
            String::new(),
        ];
        lines.extend(defs.values().map(definition_line));
        ok_text(lines.join("\n"))
    }

    /// Get the full JSON definition of a single module (ports, configs with
    /// types/defaults/descriptions, UI hints).
    #[tool]
    async fn get_module_definition(
        &self,
        Parameters(p): Parameters<GetModuleDefinitionParams>,
    ) -> Result<Json<JsonObject>, CallToolResult> {
        match self.ma.get_module_definition(&p.def_name) {
            Some(def) => ok_json(&def),
            None => Err(err(format!(
                "Unknown module definition \"{}\". Use list_module_definitions to see available definitions.",
                p.def_name
            ))),
        }
    }

    /// List all currently open patches (id, name, running state).
    #[tool]
    async fn list_patches(&self) -> Result<Json<ListPatchesResponse>, CallToolResult> {
        let patches = self
            .ma
            .get_patch_infos()
            .await
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|e| err(format!("Failed to serialize result: {e}")))?;
        Ok(Json(ListPatchesResponse { patches }))
    }

    /// Create a new empty patch with the given name. Returns the patch id
    /// used by all other patch tools.
    #[tool]
    async fn create_patch(
        &self,
        Parameters(p): Parameters<CreatePatchParams>,
    ) -> Result<Json<CreatePatchResponse>, CallToolResult> {
        if let Err(e) = validate_patch_name(&p.name) {
            return Err(err(e.to_string()));
        }
        match self.ma.new_patch_with_name(p.name) {
            Ok(id) => Ok(Json(CreatePatchResponse { patch_id: id })),
            Err(e) => Err(err(patch_error_text(e))),
        }
    }

    /// Get the live spec of a patch: all modules (with ids, configs, layout)
    /// and connections. This is the current editor canvas state.
    #[tool]
    async fn get_patch_spec(
        &self,
        Parameters(p): Parameters<PatchIdParams>,
    ) -> Result<Json<JsonObject>, CallToolResult> {
        match self.ma.get_patch_spec(&p.patch_id).await {
            Some(spec) => patch_spec_result(&spec),
            None => Err(err(format!(
                "Patch \"{}\" not found. Use list_patches to see open patches.",
                p.patch_id
            ))),
        }
    }

    /// List the instances the frames of a running patch have. A frame gets
    /// one per key that enters it, and one per call of a Custom Tool whose
    /// tool_in leads into it, for as long as the call runs.
    #[tool]
    async fn get_patch_instances(
        &self,
        Parameters(p): Parameters<PatchIdParams>,
    ) -> Result<Json<GetPatchInstancesResponse>, CallToolResult> {
        let instances = self
            .ma
            .get_patch_instances(&p.patch_id)
            .map_err(|e| err(e.to_string()))?
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|e| err(format!("Failed to serialize result: {e}")))?;
        Ok(Json(GetPatchInstancesResponse { instances }))
    }

    /// Add a module to a patch. Returns the created module spec including
    /// its assigned id (needed for add_connection).
    #[tool]
    async fn add_module(
        &self,
        Parameters(p): Parameters<AddModuleParams>,
    ) -> Result<Json<JsonObject>, CallToolResult> {
        let Some(def) = self.ma.get_module_definition(&p.def_name) else {
            return Err(err(format!(
                "Unknown module definition \"{}\". Use list_module_definitions to see available definitions.",
                p.def_name
            )));
        };
        if let Some(configs) = &p.configs
            && let Err(e) = reject_global_config_keys(&def, configs.keys())
        {
            return Err(err(e));
        }

        // Configs the definition declares go into the spec the module is built
        // from. The rest may still be valid - modules like Switch generate
        // configs from `n` in new() - so they are applied and validated once
        // the instance exists. Values are converted up front either way, so a
        // type error fails before anything is created.
        let mut spec = def.to_spec();
        let mut deferred: Vec<(String, Value)> = Vec::new();
        if let Some(configs) = p.configs {
            for (key, value) in configs {
                let value = match json_to_value(&key, value) {
                    Ok(v) => v,
                    Err(e) => return Err(err(e)),
                };
                match spec.configs.as_mut() {
                    Some(spec_configs) if spec_configs.contains_key(&key) => {
                        spec_configs.set(key, value);
                    }
                    _ => deferred.push((key, value)),
                }
            }
        }
        for (key, value) in [
            ("x", p.x),
            ("y", p.y),
            ("width", p.width),
            ("height", p.height),
        ] {
            if let Some(value) = value {
                spec.extensions.insert(key.into(), serde_json::json!(value));
            }
        }
        spec.frame = p.frame;

        let patch_id = p.patch_id.clone();
        let module_id = match self.ma.add_module(p.patch_id, spec).await {
            Ok(id) => id,
            Err(e) => return Err(err(e.to_string())),
        };

        let mut warning = None;
        if !deferred.is_empty() {
            let constructed = self.ma.get_module_spec(&module_id).await;
            let validated = match &constructed {
                Some(constructed) => validate_config_keys(
                    &def,
                    Some(constructed),
                    deferred.iter().map(|(key, _)| key),
                ),
                None => Err(format!(
                    "Module \"{module_id}\" vanished right after it was added"
                )),
            };
            if let Err(e) = validated {
                let mut message = format!(
                    "{e}\nSome modules derive extra configs and ports from another config (e.g. \"n\"). \
                     Set that config when adding the module, then read the returned spec for the keys \
                     it generated."
                );
                if let Err(rollback) = self.ma.remove_module(&patch_id, &module_id).await {
                    log::warn!("Failed to roll back module {module_id}: {rollback}");
                    message.push_str(&format!(
                        "\nRolling the module back failed, so it remains in the patch as \"{module_id}\": {rollback}"
                    ));
                }
                return Err(err(message));
            }

            let mut merged: ModuleConfigs = constructed
                .and_then(|spec| spec.configs)
                .unwrap_or_default();
            for (key, value) in deferred {
                merged.set(key, value);
            }
            // A config error here is reported by a module that has already
            // committed the new values (an unparsable Switch condition is kept
            // as never-matching), so the module stays and the error is a
            // warning on the created spec.
            if let Err(e) = self.ma.set_module_configs(module_id.clone(), merged).await {
                warning = Some(format!(
                    "Module created, but applying configs reported: {e}"
                ));
            }
        }

        match self.ma.get_module_spec(&module_id).await {
            Some(created) => {
                let mut value = match serde_json::to_value(&created) {
                    Ok(v) => v,
                    Err(e) => return Err(err(format!("Failed to serialize module spec: {e}"))),
                };
                strip_config_specs(&mut value);
                if let Some(warning) = warning
                    && let Some(object) = value.as_object_mut()
                {
                    object.insert("warning".into(), JsonValue::String(warning));
                }
                ok_json(&value)
            }
            None => ok_json(&serde_json::json!({ "module_id": module_id })),
        }
    }

    /// Update a module's spec: configs (merged), disabled flag, or layout /
    /// extension fields (x, y, width, height, title, ...).
    #[tool]
    async fn update_module_spec(
        &self,
        Parameters(p): Parameters<UpdateModuleSpecParams>,
    ) -> Result<CallToolResult, McpError> {
        let patch = p.patch;
        if patch.contains_key("id") || patch.contains_key("def_name") {
            return err_text("\"id\" and \"def_name\" cannot be changed");
        }
        if patch.contains_key("frame") {
            return err_text("\"frame\" is changed with set_module_frame");
        }

        let Some(current) = self.ma.get_module_spec(&p.module_id).await else {
            return err_text(missing_module_text(&self.ma, "Module", &p.module_id).await);
        };
        if let Some(configs_patch) = patch.get("configs") {
            let JsonValue::Object(configs_patch) = configs_patch else {
                return err_text("\"configs\" must be a JSON object");
            };
            if let Some(def) = self.ma.get_module_definition(&current.def_name)
                && let Err(e) = validate_config_keys(&def, Some(&current), configs_patch.keys())
            {
                return err_text(e);
            }
        }

        match self
            .ma
            .update_module_spec(&p.module_id, &JsonValue::Object(patch))
            .await
        {
            Ok(()) => ok_text("Module spec updated"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Set config values on a module (merged into its current configs).
    #[tool]
    async fn set_module_configs(
        &self,
        Parameters(p): Parameters<SetModuleConfigsParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(current) = self.ma.get_module_spec(&p.module_id).await else {
            return err_text(missing_module_text(&self.ma, "Module", &p.module_id).await);
        };
        if let Some(def) = self.ma.get_module_definition(&current.def_name)
            && let Err(e) = validate_config_keys(&def, Some(&current), p.configs.keys())
        {
            return err_text(e);
        }

        let mut merged: ModuleConfigs = current.configs.unwrap_or_default();
        for (key, value) in p.configs {
            let value = match json_to_value(&key, value) {
                Ok(v) => v,
                Err(e) => return err_text(e),
            };
            merged.set(key, value);
        }

        match self.ma.set_module_configs(p.module_id, merged).await {
            Ok(()) => ok_text("Module configs updated"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Remove a module (and all its connections) from a patch.
    #[tool]
    async fn remove_module(
        &self,
        Parameters(p): Parameters<RemoveModuleParams>,
    ) -> Result<CallToolResult, McpError> {
        match self.ma.remove_module(&p.patch_id, &p.module_id).await {
            Ok(()) => ok_text("Module removed"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Connect a source module's output port to a target module's input port
    /// (or "config:<key>" to drive a config value). The optional policy and
    /// capacity say what the connection does when values arrive faster than
    /// the target takes them. To change them on an existing connection,
    /// remove_connection and add it again.
    #[tool]
    async fn add_connection(
        &self,
        Parameters(AddConnectionParams {
            connection: p,
            policy,
            capacity,
        }): Parameters<AddConnectionParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(source_spec) = self.ma.get_module_spec(&p.source).await else {
            return err_text(missing_module_text(&self.ma, "Source module", &p.source).await);
        };
        let Some(target_spec) = self.ma.get_module_spec(&p.target).await else {
            return err_text(missing_module_text(&self.ma, "Target module", &p.target).await);
        };

        let outputs = source_spec.outputs.unwrap_or_default();
        if p.source_handle != "err" && !outputs.contains(&p.source_handle) {
            return err_text(format!(
                "Invalid source_handle \"{}\" for module {} ({}). Valid source handles: [{}] or \"err\".",
                p.source_handle,
                p.source,
                source_spec.def_name,
                outputs.join(", ")
            ));
        }

        let inputs = target_spec.inputs.unwrap_or_default();
        let config_keys: Vec<String> = target_spec
            .configs
            .as_ref()
            .map(|c| c.keys().cloned().collect())
            .unwrap_or_default();
        let target_valid = match p.target_handle.strip_prefix("config:") {
            Some(key) => config_keys.iter().any(|k| k == key),
            None => inputs.contains(&p.target_handle),
        };
        if !target_valid {
            let config_handles = config_keys
                .iter()
                .map(|k| format!("config:{k}"))
                .collect::<Vec<_>>()
                .join(", ");
            return err_text(format!(
                "Invalid target_handle \"{}\" for module {} ({}). Valid target handles: [{}] or [{}].",
                p.target_handle,
                p.target,
                target_spec.def_name,
                inputs.join(", "),
                config_handles
            ));
        }

        let policy = match policy {
            // Read through EdgePolicy's own serde, so the names accepted
            // here are the ones a patch file carries.
            Some(name) => match serde_json::from_value::<EdgePolicy>(JsonValue::String(name)) {
                Ok(policy) => Some(policy),
                Err(e) => return err_text(format!("Invalid policy: {e}.")),
            },
            None => None,
        };
        if capacity == Some(0) {
            return err_text("Invalid capacity 0: a connection's queue holds at least 1 value.");
        }

        let connection = ConnectionSpec {
            source: p.source,
            source_handle: p.source_handle,
            target: p.target,
            target_handle: p.target_handle,
            policy,
            capacity,
        };
        match self.ma.add_connection(&p.patch_id, connection).await {
            Ok(()) => ok_text("Connection added"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Remove a connection from a patch. All four fields must match an
    /// existing connection exactly (see get_patch_spec).
    #[tool]
    async fn remove_connection(
        &self,
        Parameters(p): Parameters<ConnectionParams>,
    ) -> Result<CallToolResult, McpError> {
        let connection = ConnectionSpec {
            source: p.source,
            source_handle: p.source_handle,
            target: p.target,
            target_handle: p.target_handle,
            ..Default::default()
        };
        match self.ma.remove_connection(&p.patch_id, &connection).await {
            Ok(()) => ok_text("Connection removed"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Add a frame to a patch. Returns the created frame spec including its
    /// assigned id (needed for add_module and set_module_frame). The
    /// modules put in a frame are copied for each instance of it, and a
    /// value entering the frame goes to the instance its key names. Leave
    /// modules that start flows from outside events (listeners, External
    /// In) and the Custom Tool itself outside.
    #[tool]
    async fn add_frame(
        &self,
        Parameters(p): Parameters<AddFrameParams>,
    ) -> Result<Json<JsonObject>, CallToolResult> {
        let mut frame = FrameSpec {
            parent: p.parent,
            key: p.key.unwrap_or_default(),
            ..Default::default()
        };
        for (key, value) in [
            ("x", p.x),
            ("y", p.y),
            ("width", p.width),
            ("height", p.height),
        ] {
            if let Some(value) = value {
                frame
                    .extensions
                    .insert(key.into(), serde_json::json!(value));
            }
        }
        if let Some(title) = p.title {
            frame.extensions.insert("title".into(), title.into());
        }

        match self.ma.add_frame(&p.patch_id, frame.clone()).await {
            Ok(id) => ok_json(&FrameSpec { id, ..frame }),
            Err(e) => Err(err(e.to_string())),
        }
    }

    /// Update a frame's spec: its key, or layout / extension fields (x, y,
    /// width, height, title, ...).
    #[tool]
    async fn update_frame(
        &self,
        Parameters(p): Parameters<UpdateFrameParams>,
    ) -> Result<CallToolResult, McpError> {
        match self
            .ma
            .update_frame_spec(&p.patch_id, &p.frame_id, &JsonValue::Object(p.patch))
            .await
        {
            Ok(()) => ok_text("Frame updated"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Remove a frame from a patch. The modules in it stay in the patch, in
    /// no frame.
    #[tool]
    async fn remove_frame(
        &self,
        Parameters(p): Parameters<RemoveFrameParams>,
    ) -> Result<CallToolResult, McpError> {
        match self.ma.remove_frame(&p.patch_id, &p.frame_id).await {
            Ok(()) => ok_text("Frame removed"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Put a module into a frame, or take it out of its frame. A module of a
    /// shared type (its definition has "shared": true) cannot be in a frame.
    #[tool]
    async fn set_module_frame(
        &self,
        Parameters(p): Parameters<SetModuleFrameParams>,
    ) -> Result<CallToolResult, McpError> {
        match self
            .ma
            .set_module_frame(&p.patch_id, &p.module_id, p.frame)
            .await
        {
            Ok(()) => ok_text("Module frame updated"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Save a patch to disk as <patches_dir>/<name>.json.
    #[tool]
    async fn save_patch(
        &self,
        Parameters(p): Parameters<SavePatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(patches_dir) = &self.patches_dir else {
            return err_text(
                "Saving is unavailable: this MCP server was started without a patches directory.",
            );
        };

        let current_name = self
            .ma
            .get_patch_info(&p.patch_id)
            .await
            .and_then(|info| info.name);
        let Some(name) = p.name.or(current_name.clone()) else {
            return err_text("Patch has no name; pass the \"name\" parameter to save it.");
        };
        if let Err(e) = validate_patch_name(&name) {
            return err_text(e.to_string());
        }
        let renamed_from = match &current_name {
            Some(old) if old != &name => Some(old.clone()),
            _ => None,
        };
        if renamed_from.is_some()
            && let Err(e) = self.ma.rename_patch(&p.patch_id, name.clone()).await
        {
            return err_text(patch_error_text(e));
        }

        let path = patches_dir.join(format!("{name}.json"));
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return err_text(format!("Failed to create patch directory: {e}"));
        }
        let path_str = path.to_string_lossy().to_string();
        match self.ma.save_patch(&p.patch_id, &path_str).await {
            Ok(()) => {
                // A rename-on-save is a move: drop the old file so the two
                // names cannot diverge.
                if let Some(old_name) = renamed_from {
                    let old_path = patches_dir.join(format!("{old_name}.json"));
                    if old_path.exists()
                        && let Err(e) = std::fs::remove_file(&old_path)
                    {
                        log::warn!(
                            "Failed to remove old patch file {}: {e}",
                            old_path.display()
                        );
                    }
                }
                ok_text(format!("Saved patch \"{name}\""))
            }
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Start all modules in a patch (run the workflow).
    #[tool]
    async fn start_patch(
        &self,
        Parameters(p): Parameters<PatchIdParams>,
    ) -> Result<CallToolResult, McpError> {
        match self.ma.start_patch(&p.patch_id).await {
            Ok(()) => ok_text("Patch started"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Stop all modules in a patch.
    #[tool]
    async fn stop_patch(
        &self,
        Parameters(p): Parameters<PatchIdParams>,
    ) -> Result<CallToolResult, McpError> {
        match self.ma.stop_patch(&p.patch_id).await {
            Ok(()) => ok_text("Patch stopped"),
            Err(e) => err_text(e.to_string()),
        }
    }

    /// Remove values that modules of a patch have saved (the values a
    /// module keeps across restarts, such as the conversation a Responses
    /// module continues): all of the patch's, or only those of one node or
    /// of the nodes in one frame, of one instance, or both. Use it when a
    /// module fails to start with "Saved value at ... cannot be read",
    /// passing the patch, node and instance the message names; to forget
    /// one instance of a frame, pass frame_id and instance_key. Stop the
    /// patch first: a running module keeps its value and reads the store
    /// only when it starts.
    #[tool]
    async fn clear_saved(
        &self,
        Parameters(p): Parameters<ClearSavedParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.node_id.is_some() && p.frame_id.is_some() {
            return err_text("Pass either node_id or frame_id, not both.");
        }
        if p.instance_key.is_some() && p.node_id.is_none() && p.frame_id.is_none() {
            return err_text(
                "instance_key names an instance within one frame: pass frame_id or node_id with it.",
            );
        }
        let instance = match (p.instance_key, p.primary.unwrap_or(false)) {
            (Some(_), true) => return err_text("Pass either instance_key or primary, not both."),
            (Some(key), false) => Some(SavedInstance::Key(key)),
            (None, true) => Some(SavedInstance::Primary),
            (None, false) => None,
        };
        let nodes: Vec<Option<String>> = match &p.frame_id {
            None => vec![p.node_id],
            // Saved values are kept by node, and which nodes a frame has is
            // in the spec of the loaded patch only.
            Some(frame_id) => {
                let spec = match self.ma.find_patch_id_by_name(&p.patch_name) {
                    Some(patch_id) => self.ma.get_patch_spec(&patch_id).await,
                    None => None,
                };
                let Some(spec) = spec else {
                    return err_text(format!(
                        "Patch \"{}\" is not open, so the nodes of its frames are not known. Open it, or pass node_id.",
                        p.patch_name
                    ));
                };
                if !spec.frames.iter().any(|frame| &frame.id == frame_id) {
                    return err_text(Error::FrameNotFound(frame_id.clone()).to_string());
                }
                spec.modules
                    .into_iter()
                    .filter(|module| module.frame.as_ref() == Some(frame_id))
                    .map(|module| Some(module.node_id))
                    .collect()
            }
        };
        for node in &nodes {
            if let Err(e) = self
                .ma
                .clear_saved(&p.patch_name, node.as_deref(), instance.as_ref())
            {
                return err_text(e.to_string());
            }
        }
        ok_text("Saved values removed")
    }

    /// Write a test value to a channel that an ExternalChannelInModule of a
    /// running patch listens to. Use get_external_outputs /
    /// get_module_errors afterwards to observe the result.
    #[tool]
    async fn write_channel(
        &self,
        Parameters(p): Parameters<WriteChannelParams>,
    ) -> Result<CallToolResult, McpError> {
        let value: Value = match serde_json::from_value(p.value) {
            Ok(v) => v,
            Err(e) => return err_text(format!("Invalid value: {e}")),
        };
        self.ma
            .write_channel(&ChannelKey::global(p.channel), ModuleContext::new(), value)
            .await;
        ok_text("Input written")
    }

    /// Get recent module errors (from running patches). Poll with since_seq
    /// set to the previous latest_seq to receive only new records; dropped
    /// counts events lost when the collector fell behind the event stream.
    #[tool]
    async fn get_module_errors(
        &self,
        Parameters(p): Parameters<GetModuleErrorsParams>,
    ) -> Result<Json<GetModuleErrorsResponse>, CallToolResult> {
        let since_seq = p.since_seq.unwrap_or(0);
        let errors = self.ring.collect_errors(
            p.patch_id.as_deref(),
            since_seq,
            p.limit.unwrap_or(DEFAULT_POLL_LIMIT),
        );
        // The cursor is the seq of the last record actually returned, not
        // a global counter read: a record whose seq is already allocated
        // but not yet pushed would otherwise be skipped forever by the
        // next poll.
        let latest_seq = errors.last().map_or(since_seq, |r| r.seq);
        Ok(Json(GetModuleErrorsResponse {
            latest_seq,
            dropped: self.ring.dropped(),
            errors,
        }))
    }

    /// Get recent external output values (from running patches). Poll with
    /// since_seq set to the previous latest_seq to receive only new records;
    /// dropped counts events lost when the collector fell behind the event
    /// stream.
    #[tool]
    async fn get_external_outputs(
        &self,
        Parameters(p): Parameters<GetExternalOutputsParams>,
    ) -> Result<Json<GetExternalOutputsResponse>, CallToolResult> {
        let since_seq = p.since_seq.unwrap_or(0);
        let outputs = self.ring.collect_outputs(
            p.channel.as_deref(),
            since_seq,
            p.limit.unwrap_or(DEFAULT_POLL_LIMIT),
        );
        let latest_seq = outputs.last().map_or(since_seq, |r| r.seq);
        // OutputRecord carries an Value, which has no JsonSchema, so
        // records are pre-serialized and typed as plain JSON in the schema.
        let outputs = outputs
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| err(format!("Failed to serialize output record: {e}")))?;
        Ok(Json(GetExternalOutputsResponse {
            latest_seq,
            dropped: self.ring.dropped(),
            outputs,
        }))
    }
}

#[tool_handler]
impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("modular-agent", env!("CARGO_PKG_VERSION"))
                    .with_title("Modular Agent"),
            )
            .with_instructions(SERVER_INSTRUCTIONS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_key_validation_rejects_global_and_unknown_keys() {
        let def = ModuleDefinition::new("test", "t", None)
            .string_config("channel", "")
            .string_global_config("slack_bot_token", "");

        assert!(validate_config_keys(&def, None, ["channel".to_string()].iter()).is_ok());

        let err = validate_config_keys(&def, None, ["slack_bot_token".to_string()].iter())
            .expect_err("global key must be rejected");
        assert!(err.contains("GLOBAL"));

        let err = validate_config_keys(&def, None, ["nope".to_string()].iter())
            .expect_err("unknown key must be rejected");
        assert!(err.contains("channel"));
    }

    /// A definition of a Switch-like module plus the spec of an instance that
    /// generated `c2` (value only), `c3` (spec only) and parked a stale
    /// `_c9`.
    fn numbered_def_and_live_spec() -> (ModuleDefinition, ModuleSpec) {
        use crate::definition::ModuleConfigSpec;

        let def = ModuleDefinition::new("test", "t", None)
            .integer_config("n", 2)
            .string_config("c0", "")
            .string_config("c1", "")
            .string_global_config("api_key", "");

        let mut live = def.to_spec();
        let mut configs = live.configs.take().unwrap_or_default();
        configs.set("c2".into(), Value::string(""));
        configs.set("_c9".into(), Value::string("stale"));
        live.configs = Some(configs);
        let mut config_specs = live.config_specs.take().unwrap_or_default();
        config_specs.insert("c3".into(), ModuleConfigSpec::default());
        live.config_specs = Some(config_specs);

        (def, live)
    }

    #[test]
    fn config_key_validation_accepts_live_generated_keys() {
        let (def, live) = numbered_def_and_live_spec();

        // Generated on the instance only: known through the live spec, from
        // its configs (c2) as well as its config_specs (c3).
        assert!(validate_config_keys(&def, Some(&live), ["c2".to_string()].iter()).is_ok());
        assert!(validate_config_keys(&def, Some(&live), ["c3".to_string()].iter()).is_ok());
        assert!(validate_config_keys(&def, Some(&live), ["n".to_string()].iter()).is_ok());
    }

    #[test]
    fn config_key_validation_lists_live_keys_for_unknown_key() {
        let (def, live) = numbered_def_and_live_spec();

        let err = validate_config_keys(&def, Some(&live), ["c7".to_string()].iter())
            .expect_err("unknown key must be rejected");
        assert!(err.contains("c2"), "live keys must be listed: {err}");
        assert!(err.contains("c3"), "live keys must be listed: {err}");
        assert!(!err.contains("_c9"), "stale keys must not be listed: {err}");
    }

    #[test]
    fn config_key_validation_rejects_global_key_with_live_spec() {
        let (def, live) = numbered_def_and_live_spec();

        let err = validate_config_keys(&def, Some(&live), ["api_key".to_string()].iter())
            .expect_err("global key must be rejected");
        assert!(err.contains("GLOBAL"));
    }

    #[test]
    fn config_key_validation_rejects_stale_underscore_key() {
        let (def, live) = numbered_def_and_live_spec();

        let err = validate_config_keys(&def, Some(&live), ["_c9".to_string()].iter())
            .expect_err("stale key must be rejected even though it is present");
        assert!(err.contains("reserved"), "{err}");
    }

    #[test]
    fn config_key_validation_falls_back_to_definition_without_live_spec() {
        let (def, live) = numbered_def_and_live_spec();

        let err = validate_config_keys(&def, None, ["c2".to_string()].iter())
            .expect_err("without a live spec only declared keys are valid");
        assert!(err.contains("c0, c1"), "{err}");

        // A spec carrying neither configs nor config_specs falls back too.
        let empty = ModuleSpec {
            def_name: live.def_name.clone(),
            ..Default::default()
        };
        assert!(validate_config_keys(&def, Some(&empty), ["c2".to_string()].iter()).is_err());
        assert!(validate_config_keys(&def, Some(&empty), ["c0".to_string()].iter()).is_ok());
    }

    #[test]
    fn constant_time_eq_matches_exactly() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret2"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    struct RawResponse {
        status: u16,
        head: String,
    }

    /// Sends a raw HTTP/1.1 initialize POST to /mcp and returns the status
    /// line and headers. Raw TCP keeps the test free of HTTP client deps.
    async fn initialize_request(port: u16, host: &str, auth: Option<&str>) -> RawResponse {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0.0.0"}}}"#;
        let auth_line = auth
            .map(|a| format!("Authorization: {a}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "POST /mcp HTTP/1.1\r\n\
             Host: {host}\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             {auth_line}Content-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();

        // Read until the header block is complete; the body is irrelevant.
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n =
                tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut chunk))
                    .await
                    .expect("timed out reading MCP server response")
                    .unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let head = String::from_utf8_lossy(&buf).to_lowercase();
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("malformed response: {head:?}"));
        RawResponse { status, head }
    }

    /// Serves `router` on an ephemeral loopback port.
    async fn serve(router: axum::Router) -> (u16, CancellationToken, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = CancellationToken::new();
        let server = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown.cancelled_owned())
                    .await
                    .unwrap();
            }
        });
        (port, shutdown, server)
    }

    #[tokio::test]
    async fn bearer_middleware_guards_the_endpoint() {
        let ma = ModularAgent::init().unwrap();
        ma.ready().await.unwrap();

        let (router, handle) = mcp_router(
            ma.clone(),
            McpServerConfig {
                token: Some("test-token".into()),
                ..Default::default()
            },
        );
        let (port, shutdown, server) = serve(router).await;
        let host = format!("127.0.0.1:{port}");

        let response = initialize_request(port, &host, None).await;
        assert_eq!(response.status, 401, "missing token must be rejected");
        assert!(
            response.head.contains("www-authenticate: bearer"),
            "401 must carry a WWW-Authenticate: Bearer challenge: {}",
            response.head
        );

        let response = initialize_request(port, &host, Some("Bearer wrong-token")).await;
        assert_eq!(response.status, 401, "wrong token must be rejected");

        let response = initialize_request(port, &host, Some("Bearer test-token")).await;
        assert_eq!(
            response.status, 200,
            "correct token must pass: {}",
            response.head
        );

        handle.stop().await;
        shutdown.cancel();
        server.await.unwrap();
        ma.quit();
    }

    #[tokio::test]
    async fn allowed_hosts_extend_the_loopback_defaults() {
        let ma = ModularAgent::init().unwrap();
        ma.ready().await.unwrap();

        let (router, handle) = mcp_router(
            ma.clone(),
            McpServerConfig {
                allowed_hosts: vec!["ma.example.com".into()],
                ..Default::default()
            },
        );
        let (port, shutdown, server) = serve(router).await;

        for host in ["ma.example.com".to_string(), format!("localhost:{port}")] {
            let response = initialize_request(port, &host, None).await;
            assert_eq!(response.status, 200, "{host} must pass: {}", response.head);
        }
        let response = initialize_request(port, "other.example.com", None).await;
        assert_ne!(
            response.status, 200,
            "unlisted host must be rejected: {}",
            response.head
        );

        handle.stop().await;
        shutdown.cancel();
        server.await.unwrap();
        ma.quit();
    }

    #[test]
    fn event_ring_caps_and_pages() {
        let ring = EventRing::new();
        for i in 0..(RING_CAPACITY + 10) {
            ring.push_error(0, Some("p1".into()), format!("a{i}"), "boom".into());
        }
        assert_eq!(ring.errors.lock().len(), RING_CAPACITY);

        // Oldest surviving record has seq 11; paging resumes after a cursor.
        let page = ring.collect_errors(None, 0, 5);
        assert_eq!(page.len(), 5);
        assert_eq!(page[0].seq, 11);
        assert_eq!(page[4].seq, 15);
        let next = ring.collect_errors(None, page[4].seq, 5);
        assert_eq!(next[0].seq, page[4].seq + 1);

        // Patch filter drops non-matching records.
        assert!(ring.collect_errors(Some("other"), 0, 10).is_empty());
    }

    #[tokio::test]
    async fn collector_records_only_process_wide_channels() {
        let ma = ModularAgent::init().unwrap();
        let ring = Arc::new(EventRing::new());
        let cancel = CancellationToken::new();
        let collector = tokio::spawn(run_event_collector(
            ma.clone(),
            ring.clone(),
            cancel.clone(),
        ));
        // Let the collector subscribe before anything is written.
        tokio::task::yield_now().await;

        let patch_id = ma.new_patch().unwrap();
        ma.write_channel(
            &ChannelKey::patch(&patch_id, "x"),
            ModuleContext::new(),
            Value::integer(1),
        )
        .await;
        ma.write_channel(
            &ChannelKey::global("x"),
            ModuleContext::new(),
            Value::integer(2),
        )
        .await;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        while ring.outputs.lock().is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "nothing recorded");
            tokio::task::yield_now().await;
        }
        let outputs = ring.collect_outputs(None, 0, 10);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].channel, "x");
        assert_eq!(outputs[0].value, Value::integer(2));

        cancel.cancel();
        collector.await.unwrap();
    }

    /// Drives the tool handlers directly against a Switch-like module whose
    /// live spec - not its definition - knows the generated config keys.
    mod tool_tests {
        use async_trait::async_trait;
        use modular_agent_macros::modular_agent;
        use rmcp::handler::server::tool::IntoCallToolResult;
        use rmcp::model::CallToolResponse;

        use super::*;
        use crate::definition::{ModuleConfigSpec, ModuleConfigSpecs};
        use crate::module::{AsModule, ModuleData};
        use crate::output::ModuleOutput;

        /// A condition value the double rejects AFTER committing it, the way
        /// Switch keeps an unparsable condition as never-matching.
        const INVALID_CONDITION: &str = "#err";

        /// Switch-like double: rebuilds `c0`..`c(n-1)` and the numbered
        /// output ports from `n` in new() and configs_changed().
        #[modular_agent(
            title = "MCP Numbered",
            category = "Test",
            inputs = ["in"],
            outputs = ["0", "1"],
            integer_config(name = "n", default = 2),
            string_config(name = "c0"),
            string_config(name = "c1"),
        )]
        struct McpNumberedModule {
            data: ModuleData,
        }

        fn rebuild_numbered(spec: &mut ModuleSpec) -> Result<()> {
            let n = spec
                .configs
                .as_ref()
                .map(|configs| configs.get_integer_or("n", 2))
                .unwrap_or(2)
                .clamp(1, 16) as usize;

            let mut configs = ModuleConfigs::new();
            let mut config_specs = ModuleConfigSpecs::default();
            configs.set("n".to_string(), Value::integer(n as i64));
            if let Some(n_spec) = spec
                .config_specs
                .as_ref()
                .and_then(|specs| specs.get("n"))
                .cloned()
            {
                config_specs.insert("n".to_string(), n_spec);
            }
            for i in 0..n {
                let name = format!("c{}", i);
                let value = spec
                    .configs
                    .as_ref()
                    .map(|cfg| cfg.get_string_or(&name, ""))
                    .unwrap_or_default();
                configs.set(name.clone(), Value::string(value));
                config_specs.insert(
                    name,
                    ModuleConfigSpec {
                        value: Value::string_default(),
                        type_: Some("string".to_string()),
                        ..Default::default()
                    },
                );
            }
            spec.configs = Some(configs);
            spec.config_specs = Some(config_specs);
            spec.outputs = Some((0..n).map(|i| i.to_string()).collect());

            // Reported after the commit above, like Switch keeping an
            // unparsable condition as never-matching.
            if let Some(configs) = &spec.configs {
                for i in 0..n {
                    if configs.get_string_or(&format!("c{}", i), "") == INVALID_CONDITION {
                        return Err(Error::InvalidConfig(format!(
                            "condition c{} is not parsable",
                            i
                        )));
                    }
                }
            }
            Ok(())
        }

        #[async_trait]
        impl AsModule for McpNumberedModule {
            fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
                rebuild_numbered(&mut spec)?;
                Ok(Self {
                    data: ModuleData::new(ma, id, spec),
                })
            }

            fn configs_changed(&mut self) -> Result<()> {
                rebuild_numbered(&mut self.data.spec)?;
                self.emit_module_spec_updated();
                Ok(())
            }
        }

        async fn setup() -> (ModularAgent, McpServer, String) {
            let ma = ModularAgent::init().expect("init");
            ma.ready().await.expect("ready");
            let patch_id = ma.new_patch().expect("patch");
            let server = McpServer::new(ma.clone(), None, Arc::new(EventRing::new()));
            (ma, server, patch_id)
        }

        /// Applies the same conversion the rmcp tool router applies to a
        /// tool method's return value, so assertions see the wire-level
        /// CallToolResult (text fallback, structured_content, is_error).
        fn complete(result: impl IntoCallToolResult) -> CallToolResult {
            match result.into_call_tool_result().expect("tool result") {
                CallToolResponse::Complete(result) => result,
                other => panic!("expected a complete result, got {other:?}"),
            }
        }

        fn result_text(result: &CallToolResult) -> &str {
            match &result.content[0] {
                ContentBlock::Text(text) => &text.text,
                other => panic!("expected text content, got {other:?}"),
            }
        }

        fn result_json(result: &CallToolResult) -> JsonValue {
            serde_json::from_str(result_text(result)).expect("tool result must be JSON")
        }

        fn is_error(result: &CallToolResult) -> bool {
            result.is_error == Some(true)
        }

        async fn add_numbered(
            server: &McpServer,
            patch_id: &str,
            configs: serde_json::Map<String, JsonValue>,
        ) -> CallToolResult {
            complete(
                server
                    .add_module(Parameters(AddModuleParams {
                        patch_id: patch_id.to_string(),
                        def_name: McpNumberedModule::DEF_NAME.to_string(),
                        configs: Some(configs),
                        x: None,
                        y: None,
                        width: None,
                        height: None,
                        frame: None,
                    }))
                    .await,
            )
        }

        fn json_map(value: JsonValue) -> serde_json::Map<String, JsonValue> {
            match value {
                JsonValue::Object(map) => map,
                _ => unreachable!(),
            }
        }

        #[tokio::test]
        async fn add_module_applies_deferred_generated_configs() {
            let (ma, server, patch_id) = setup().await;

            let result = add_numbered(
                &server,
                &patch_id,
                json_map(serde_json::json!({ "n": 3, "c2": "hello" })),
            )
            .await;
            assert!(!is_error(&result), "{}", result_text(&result));

            // The returned spec reflects the deferred key and the ports that
            // n=3 generated, and carries no warning.
            let created = result_json(&result);
            assert_eq!(created["configs"]["c2"], "hello");
            let outputs = created["outputs"].as_array().unwrap();
            assert!(outputs.contains(&JsonValue::String("2".into())));
            assert!(created.get("warning").is_none());

            ma.quit();
        }

        #[tokio::test]
        async fn add_module_rolls_back_when_deferred_key_is_invalid() {
            let (ma, server, patch_id) = setup().await;

            let result = add_numbered(
                &server,
                &patch_id,
                json_map(serde_json::json!({ "n": 3, "c9": "x" })),
            )
            .await;
            assert!(is_error(&result));
            let text = result_text(&result);
            assert!(text.contains("c9"), "{text}");
            assert!(text.contains("c2"), "valid keys must be listed: {text}");

            // The half-created module must not survive the failure.
            let spec = ma.get_patch_spec(&patch_id).await.unwrap();
            assert!(spec.modules.is_empty(), "rollback must remove the module");

            ma.quit();
        }

        #[tokio::test]
        async fn add_module_keeps_module_and_warns_when_configs_error_after_commit() {
            let (ma, server, patch_id) = setup().await;

            let result = add_numbered(
                &server,
                &patch_id,
                json_map(serde_json::json!({ "n": 3, "c2": INVALID_CONDITION })),
            )
            .await;
            assert!(!is_error(&result), "{}", result_text(&result));

            // The module committed the condition before reporting it, so it
            // stays, the value is kept and the error surfaces as a warning.
            let created = result_json(&result);
            assert_eq!(created["configs"]["c2"], INVALID_CONDITION);
            let warning = created["warning"].as_str().unwrap();
            assert!(warning.contains("c2"), "{warning}");

            ma.quit();
        }

        #[tokio::test]
        async fn set_module_configs_tool_accepts_generated_key() {
            let (ma, server, patch_id) = setup().await;

            let result =
                add_numbered(&server, &patch_id, json_map(serde_json::json!({ "n": 3 }))).await;
            let module_id = result_json(&result)["id"].as_str().unwrap().to_string();

            let result = server
                .set_module_configs(Parameters(SetModuleConfigsParams {
                    module_id: module_id.clone(),
                    configs: json_map(serde_json::json!({ "c2": "hello" })),
                }))
                .await
                .unwrap();
            assert!(!is_error(&result), "{}", result_text(&result));
            let spec = ma.get_module_spec(&module_id).await.unwrap();
            assert_eq!(
                spec.configs.unwrap().get_string_or("c2", ""),
                "hello",
                "the generated key must be settable through the tool"
            );

            let result = server
                .set_module_configs(Parameters(SetModuleConfigsParams {
                    module_id,
                    configs: json_map(serde_json::json!({ "c9": "x" })),
                }))
                .await
                .unwrap();
            assert!(is_error(&result));
            assert!(result_text(&result).contains("c2"), "live keys listed");

            ma.quit();
        }

        #[tokio::test]
        async fn update_module_spec_tool_accepts_generated_key() {
            let (ma, server, patch_id) = setup().await;

            let result =
                add_numbered(&server, &patch_id, json_map(serde_json::json!({ "n": 3 }))).await;
            let module_id = result_json(&result)["id"].as_str().unwrap().to_string();

            let result = server
                .update_module_spec(Parameters(UpdateModuleSpecParams {
                    module_id: module_id.clone(),
                    patch: json_map(serde_json::json!({ "configs": { "c2": "v" } })),
                }))
                .await
                .unwrap();
            assert!(!is_error(&result), "{}", result_text(&result));

            // The partial patch must merge: n and the other conditions
            // survive, so configs_changed keeps all three ports.
            let spec = ma.get_module_spec(&module_id).await.unwrap();
            let configs = spec.configs.unwrap();
            assert_eq!(configs.get_string_or("c2", ""), "v");
            assert_eq!(configs.get_integer_or("n", 0), 3);
            assert!(spec.outputs.unwrap().iter().any(|p| p == "2"));

            ma.quit();
        }

        #[tokio::test]
        async fn update_module_spec_tool_reports_committed_config_error() {
            let (ma, server, patch_id) = setup().await;

            let result =
                add_numbered(&server, &patch_id, json_map(serde_json::json!({ "n": 3 }))).await;
            let module_id = result_json(&result)["id"].as_str().unwrap().to_string();

            let result = server
                .update_module_spec(Parameters(UpdateModuleSpecParams {
                    module_id: module_id.clone(),
                    patch: json_map(serde_json::json!({ "configs": { "c2": INVALID_CONDITION } })),
                }))
                .await
                .unwrap();

            // configs_changed rejected the committed value: the error must
            // reach the caller while the spec keeps what the module stored.
            assert!(is_error(&result));
            let spec = ma.get_module_spec(&module_id).await.unwrap();
            assert_eq!(
                spec.configs.unwrap().get_string_or("c2", ""),
                INVALID_CONDITION
            );

            ma.quit();
        }

        #[tokio::test]
        async fn converted_tool_returns_structured_content() {
            let (ma, server, patch_id) = setup().await;

            let result = complete(server.list_patches().await);
            assert!(!is_error(&result), "{}", result_text(&result));
            let structured = result
                .structured_content
                .clone()
                .expect("structured_content must be set");
            let infos = structured["patches"]
                .as_array()
                .expect("list_patches must return a patches array");
            assert!(
                infos.iter().any(|info| info["id"] == patch_id.as_str()),
                "the open patch must be listed: {structured}"
            );
            // The text fallback carries the same JSON payload.
            assert_eq!(result_json(&result), structured);

            // A fixed-shape response is structured too.
            let result = complete(
                server
                    .create_patch(Parameters(CreatePatchParams { name: "P2".into() }))
                    .await,
            );
            let structured = result
                .structured_content
                .expect("structured_content must be set");
            assert!(structured["patch_id"].is_string(), "{structured}");

            // The Err branch keeps the plain-text is_error semantics.
            let result = complete(
                server
                    .get_patch_spec(Parameters(PatchIdParams {
                        patch_id: "no-such-patch".into(),
                    }))
                    .await,
            );
            assert!(is_error(&result));
            assert!(result_text(&result).contains("not found"));
            assert!(result.structured_content.is_none());

            ma.quit();
        }

        #[tokio::test]
        async fn clear_saved_removes_what_its_arguments_select() {
            use crate::saved::{InMemorySavedStore, SavedAddress, SavedStore};

            let (ma, server, _patch_id) = setup().await;
            let store = Arc::new(InMemorySavedStore::new());
            ma.set_saved_store(store.clone());
            let address = |instance: SavedInstance| SavedAddress {
                patch: "P".into(),
                node: "n1".into(),
                instance,
                field: "count".into(),
            };
            let primary = address(SavedInstance::Primary);
            let keyed = address(SavedInstance::Key("k".into()));
            store.write(&primary, &serde_json::json!(1)).unwrap();
            store.write(&keyed, &serde_json::json!(2)).unwrap();
            let clear = |instance_key: Option<&str>, primary: Option<bool>| {
                server.clear_saved(Parameters(ClearSavedParams {
                    patch_name: "P".into(),
                    node_id: Some("n1".into()),
                    frame_id: None,
                    instance_key: instance_key.map(str::to_string),
                    primary,
                }))
            };

            let result = complete(clear(Some("k"), Some(true)).await);
            assert!(is_error(&result));
            assert!(store.read(&keyed).unwrap().is_some());

            let result = complete(clear(Some("k"), None).await);
            assert!(!is_error(&result), "{}", result_text(&result));
            assert!(store.read(&keyed).unwrap().is_none());
            assert!(store.read(&primary).unwrap().is_some());

            let result = complete(clear(None, Some(true)).await);
            assert!(!is_error(&result), "{}", result_text(&result));
            assert!(store.read(&primary).unwrap().is_none());

            ma.quit();
        }

        #[tokio::test]
        async fn clear_saved_with_a_frame_removes_the_values_of_its_nodes() {
            use crate::saved::{InMemorySavedStore, SavedAddress, SavedStore};

            let (ma, server, _) = setup().await;
            let store = Arc::new(InMemorySavedStore::new());
            ma.set_saved_store(store.clone());
            let patch_id = ma.new_patch_with_name("P".to_string()).unwrap();
            let frame =
                result_json(&add_frame(&server, serde_json::json!({ "patch_id": patch_id })).await);
            let frame_id = frame["id"].as_str().unwrap();
            let def_name = McpNumberedModule::DEF_NAME;
            let result = add_module_in_frame(&server, &patch_id, def_name, frame_id).await;
            assert!(!is_error(&result), "{}", result_text(&result));
            add_numbered(&server, &patch_id, serde_json::Map::new()).await;
            let spec = ma.get_patch_spec(&patch_id).await.unwrap();
            let node_id = |framed: bool| {
                let module = spec.modules.iter().find(|m| m.frame.is_some() == framed);
                module.unwrap().node_id.clone()
            };
            let (inside, outside) = (node_id(true), node_id(false));

            let address = |node: &str, key: &str| SavedAddress {
                patch: "P".into(),
                node: node.into(),
                instance: SavedInstance::Key(key.into()),
                field: "count".into(),
            };
            let inside_a = address(&inside, "a");
            let inside_b = address(&inside, "b");
            let outside_a = address(&outside, "a");
            for address in [&inside_a, &inside_b, &outside_a] {
                store.write(address, &serde_json::json!(1)).unwrap();
            }
            let saved = |address: &SavedAddress| store.read(address).unwrap().is_some();
            let clear = async |patch_name: &str,
                               node_id: Option<&str>,
                               frame_id: Option<&str>,
                               instance_key: Option<&str>| {
                let params = ClearSavedParams {
                    patch_name: patch_name.into(),
                    node_id: node_id.map(str::to_string),
                    frame_id: frame_id.map(str::to_string),
                    instance_key: instance_key.map(str::to_string),
                    primary: None,
                };
                complete(server.clear_saved(Parameters(params)).await)
            };

            for (result, text) in [
                // A key names an instance within a frame only.
                (
                    clear("P", None, None, Some("a")).await,
                    "frame_id or node_id",
                ),
                (
                    clear("P", Some(&inside), Some(frame_id), None).await,
                    "not both",
                ),
                (
                    clear("P", None, Some("missing"), None).await,
                    "Frame missing not found",
                ),
                // The nodes of a frame are known for a loaded patch only.
                (
                    clear("Closed", None, Some(frame_id), None).await,
                    "not open",
                ),
            ] {
                assert!(is_error(&result), "{}", result_text(&result));
                assert!(
                    result_text(&result).contains(text),
                    "{}",
                    result_text(&result)
                );
            }
            assert!(saved(&inside_a) && saved(&inside_b) && saved(&outside_a));

            let result = clear("P", None, Some(frame_id), Some("a")).await;
            assert!(!is_error(&result), "{}", result_text(&result));
            assert!(!saved(&inside_a));
            assert!(saved(&inside_b) && saved(&outside_a));

            let result = clear("P", None, Some(frame_id), None).await;
            assert!(!is_error(&result), "{}", result_text(&result));
            assert!(!saved(&inside_b));
            assert!(saved(&outside_a));

            ma.quit();
        }

        /// Adds two modules and returns the arguments of an add_connection
        /// call between them, built as JSON the way a client sends them.
        async fn connection_args(server: &McpServer, patch_id: &str) -> JsonValue {
            let mut ids = Vec::new();
            for _ in 0..2 {
                let result = add_numbered(server, patch_id, serde_json::Map::new()).await;
                ids.push(result_json(&result)["id"].clone());
            }
            serde_json::json!({
                "patch_id": patch_id,
                "source": ids[0],
                "source_handle": "0",
                "target": ids[1],
                "target_handle": "in",
            })
        }

        async fn add_connection(server: &McpServer, args: JsonValue) -> CallToolResult {
            let params = serde_json::from_value(args).expect("add_connection arguments");
            server.add_connection(Parameters(params)).await.unwrap()
        }

        async fn patch_spec_json(server: &McpServer, patch_id: &str) -> JsonValue {
            let result = complete(
                server
                    .get_patch_spec(Parameters(PatchIdParams {
                        patch_id: patch_id.to_string(),
                    }))
                    .await,
            );
            result_json(&result)
        }

        #[tokio::test]
        async fn add_connection_stores_policy_and_capacity() {
            let (ma, _, patch_id) = setup().await;
            let dir = tempfile::tempdir().unwrap();
            let server = McpServer::new(
                ma.clone(),
                Some(dir.path().to_path_buf()),
                Arc::new(EventRing::new()),
            );

            let mut args = connection_args(&server, &patch_id).await;
            args["policy"] = "drop_old".into();
            args["capacity"] = 1.into();
            let result = add_connection(&server, args).await;
            assert!(!is_error(&result), "{}", result_text(&result));

            let connection = &patch_spec_json(&server, &patch_id).await["connections"][0];
            assert_eq!(connection["policy"], "drop_old");
            assert_eq!(connection["capacity"], 1);

            let result = server
                .save_patch(Parameters(SavePatchParams {
                    patch_id: patch_id.clone(),
                    name: Some("latest".into()),
                }))
                .await
                .unwrap();
            assert!(!is_error(&result), "{}", result_text(&result));
            let saved = std::fs::read_to_string(dir.path().join("latest.json")).unwrap();
            let saved: JsonValue = serde_json::from_str(&saved).unwrap();
            assert_eq!(saved["connections"][0]["policy"], "drop_old");
            assert_eq!(saved["connections"][0]["capacity"], 1);

            ma.quit();
        }

        #[tokio::test]
        async fn add_connection_without_policy_and_capacity_sets_neither() {
            let (ma, server, patch_id) = setup().await;

            let args = connection_args(&server, &patch_id).await;
            let result = add_connection(&server, args).await;
            assert!(!is_error(&result), "{}", result_text(&result));

            let connection = &patch_spec_json(&server, &patch_id).await["connections"][0];
            assert_eq!(connection["target_handle"], "in");
            assert!(connection.get("policy").is_none(), "{connection}");
            assert!(connection.get("capacity").is_none(), "{connection}");

            ma.quit();
        }

        #[tokio::test]
        async fn add_connection_rejects_unknown_policy_and_zero_capacity() {
            let (ma, server, patch_id) = setup().await;
            let args = connection_args(&server, &patch_id).await;

            let mut unknown_policy = args.clone();
            unknown_policy["policy"] = "latest".into();
            let result = add_connection(&server, unknown_policy).await;
            assert!(is_error(&result));
            let text = result_text(&result);
            assert!(text.contains("latest"), "{text}");
            assert!(
                text.contains("drop_old"),
                "valid names must be listed: {text}"
            );

            let mut zero_capacity = args;
            zero_capacity["capacity"] = 0.into();
            let result = add_connection(&server, zero_capacity).await;
            assert!(is_error(&result));
            assert!(result_text(&result).contains("at least 1"));

            let spec = ma.get_patch_spec(&patch_id).await.unwrap();
            assert!(spec.connections.is_empty(), "nothing must be connected");

            ma.quit();
        }

        #[test]
        fn add_connection_input_schema_lists_endpoints_with_policy_and_capacity() {
            let tools = McpServer::tool_router().list_all();
            let tool = tools.iter().find(|t| t.name == "add_connection").unwrap();
            let properties = &tool.input_schema["properties"];
            for name in ["patch_id", "source", "target_handle", "policy", "capacity"] {
                assert!(properties[name].is_object(), "{name}: {properties:?}");
            }
        }

        const SHARED_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";

        async fn add_frame(server: &McpServer, args: JsonValue) -> CallToolResult {
            let params = serde_json::from_value(args).expect("frame args");
            complete(server.add_frame(Parameters(params)).await)
        }

        async fn add_module_in_frame(
            server: &McpServer,
            patch_id: &str,
            def_name: &str,
            frame: &str,
        ) -> CallToolResult {
            complete(
                server
                    .add_module(Parameters(AddModuleParams {
                        patch_id: patch_id.to_string(),
                        def_name: def_name.to_string(),
                        configs: None,
                        x: None,
                        y: None,
                        width: None,
                        height: None,
                        frame: Some(frame.to_string()),
                    }))
                    .await,
            )
        }

        async fn set_module_frame(
            server: &McpServer,
            patch_id: &str,
            module_id: &str,
            frame: Option<&str>,
        ) -> CallToolResult {
            server
                .set_module_frame(Parameters(SetModuleFrameParams {
                    patch_id: patch_id.to_string(),
                    module_id: module_id.to_string(),
                    frame: frame.map(str::to_string),
                }))
                .await
                .unwrap()
        }

        async fn update_frame(
            server: &McpServer,
            patch_id: &str,
            frame_id: &str,
            patch: JsonValue,
        ) -> CallToolResult {
            server
                .update_frame(Parameters(UpdateFrameParams {
                    patch_id: patch_id.to_string(),
                    frame_id: frame_id.to_string(),
                    patch: json_map(patch),
                }))
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn frame_tools_edit_the_frames_of_a_patch() {
            let (_, server, patch_id) = setup().await;

            let result = add_frame(
                &server,
                serde_json::json!({ "patch_id": patch_id, "key": "thread", "x": 240, "title": "Chat" }),
            )
            .await;
            assert!(!is_error(&result), "{}", result_text(&result));
            let frame = result_json(&result);
            assert_eq!(frame["key"], "thread");
            assert_eq!(frame["x"], 240.0);
            assert_eq!(frame["title"], "Chat");
            let frame_id = frame["id"].as_str().unwrap().to_string();

            let result =
                add_module_in_frame(&server, &patch_id, McpNumberedModule::DEF_NAME, &frame_id)
                    .await;
            assert!(!is_error(&result), "{}", result_text(&result));
            let module = result_json(&result);
            assert_eq!(module["frame"], frame_id.as_str());
            let module_id = module["id"].as_str().unwrap().to_string();

            let result = set_module_frame(&server, &patch_id, &module_id, None).await;
            assert!(!is_error(&result), "{}", result_text(&result));
            let spec = patch_spec_json(&server, &patch_id).await;
            assert!(spec["modules"][0].get("frame").is_none());

            let result = set_module_frame(&server, &patch_id, &module_id, Some(&frame_id)).await;
            assert!(!is_error(&result), "{}", result_text(&result));
            let result = update_frame(
                &server,
                &patch_id,
                &frame_id,
                serde_json::json!({ "key": "user", "title": null }),
            )
            .await;
            assert!(!is_error(&result), "{}", result_text(&result));
            let spec = patch_spec_json(&server, &patch_id).await;
            assert_eq!(spec["modules"][0]["frame"], frame_id.as_str());
            assert_eq!(spec["frames"][0]["key"], "user");
            assert!(spec["frames"][0].get("title").is_none());

            let result = server
                .remove_frame(Parameters(RemoveFrameParams {
                    patch_id: patch_id.clone(),
                    frame_id,
                }))
                .await
                .unwrap();
            assert!(!is_error(&result), "{}", result_text(&result));
            let spec = patch_spec_json(&server, &patch_id).await;
            assert!(spec.get("frames").is_none());
            assert!(spec["modules"][0].get("frame").is_none());
        }

        #[tokio::test]
        async fn frame_tools_reject_what_a_patch_cannot_have() {
            let (_, server, patch_id) = setup().await;
            let rejected = |result: &CallToolResult, text: &str| {
                assert!(is_error(result), "{}", result_text(result));
                assert!(
                    result_text(result).contains(text),
                    "{}",
                    result_text(result)
                );
            };
            let frame =
                result_json(&add_frame(&server, serde_json::json!({ "patch_id": patch_id })).await);
            let frame_id = frame["id"].as_str().unwrap();

            // A parent that does not exist, and one that does.
            let result = add_frame(
                &server,
                serde_json::json!({ "patch_id": patch_id, "parent": "missing" }),
            )
            .await;
            rejected(&result, "Frame missing not found");
            let result = add_frame(
                &server,
                serde_json::json!({ "patch_id": patch_id, "parent": frame_id }),
            )
            .await;
            rejected(&result, "not supported");

            // A frame inside itself.
            let result = update_frame(
                &server,
                &patch_id,
                frame_id,
                serde_json::json!({ "parent": frame_id }),
            )
            .await;
            rejected(&result, "inside itself");

            // A module in a frame the patch does not have.
            let result =
                add_module_in_frame(&server, &patch_id, McpNumberedModule::DEF_NAME, "missing")
                    .await;
            rejected(&result, "Frame missing not found");

            // A module of a shared type in a frame, added there or moved there.
            let result = add_module_in_frame(&server, &patch_id, SHARED_DEF, frame_id).await;
            rejected(&result, "cannot be in a frame");
            assert_eq!(
                patch_spec_json(&server, &patch_id).await["modules"],
                serde_json::json!([])
            );
            let shared = AddModuleParams {
                patch_id: patch_id.clone(),
                def_name: SHARED_DEF.to_string(),
                configs: None,
                x: None,
                y: None,
                width: None,
                height: None,
                frame: None,
            };
            let added = result_json(&complete(server.add_module(Parameters(shared)).await));
            let shared_id = added["id"].as_str().unwrap();
            let result = set_module_frame(&server, &patch_id, shared_id, Some(frame_id)).await;
            rejected(&result, "cannot be in a frame");

            // The frame of a module is not a field update_module_spec changes.
            let result = server
                .update_module_spec(Parameters(UpdateModuleSpecParams {
                    module_id: shared_id.to_string(),
                    patch: json_map(serde_json::json!({ "frame": frame_id })),
                }))
                .await
                .unwrap();
            rejected(&result, "set_module_frame");

            let spec = patch_spec_json(&server, &patch_id).await;
            assert_eq!(spec["frames"].as_array().unwrap().len(), 1);
            assert!(spec["frames"][0].get("parent").is_none());
            assert!(spec["modules"][0].get("frame").is_none());
        }

        #[test]
        fn list_tools_carries_output_schema_for_converted_tools() {
            let tools = McpServer::tool_router().list_all();
            let tool = |name: &str| {
                tools
                    .iter()
                    .find(|t| t.name == name)
                    .unwrap_or_else(|| panic!("tool {name} not found"))
            };
            for name in [
                "get_module_definition",
                "list_patches",
                "create_patch",
                "get_patch_spec",
                "get_patch_instances",
                "add_module",
                "add_frame",
                "get_module_errors",
                "get_external_outputs",
            ] {
                let schema = tool(name)
                    .output_schema
                    .clone()
                    .unwrap_or_else(|| panic!("{name} must declare an output schema"));
                // Strict clients (Claude Code) validate outputSchema.type ==
                // "object" and fail the whole listTools call otherwise, so an
                // unconstrained schema here breaks every tool of the server.
                assert_eq!(schema["type"], "object", "{name}: {schema:?}");
            }
            // Fixed-shape responses expose their fields in the schema.
            let schema = tool("create_patch").output_schema.clone().unwrap();
            assert!(schema["properties"]["patch_id"].is_object(), "{schema:?}");
            // Text-ack tools stay schema-less.
            assert!(tool("list_module_definitions").output_schema.is_none());
            assert!(tool("start_patch").output_schema.is_none());
        }
    }
}
