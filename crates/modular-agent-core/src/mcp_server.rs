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
use tokio_util::task::TaskTracker;

use crate::channel::ChannelScope;
use crate::error::Result;
use crate::modular_agent::{ModularAgent, ModularAgentEvent};
use crate::value::Value;

const SERVER_INSTRUCTIONS: &str = r#"Modular Agent flow editor.

FLOW MODEL
- A patch is a workflow graph: modules (nodes) connected by directed edges.
- Each module is an instance of a module definition, identified by def_name
  (a fully-qualified Rust path, e.g. "modular_agent_std::utils::CounterModule").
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
- Some modules generate additional configs and ports from a config value.
  The definition only lists the initial ones. The keys valid
  right now are the "configs" of the live module spec, as returned by
  add_module and get_patch_spec.

SECRETS AND GLOBAL CONFIGS
- API keys and tokens are global configurations attached to a module
  definition. The user sets them in the
  application settings. They are not settable through this server and must
  NEVER be written into a module instance's configs.

TYPICAL WORKFLOW
1. list_module_definitions to discover modules (get_module_definition for
   details on one).
2. create_patch, then add_module per node and add_connection per edge.
3. save_patch to persist, start_patch / stop_patch to run.

VERIFYING A FLOW
1. Check get_module_errors for config_errors by module id, then start_patch.
   The config_errors snapshot includes stopped modules and ignores since_seq.
2. write_channel to feed a test value into a channel (an
   ExternalChannelInModule's configured name).
3. Poll get_external_outputs and get_module_errors. Both return latest_seq;
   pass it back as since_seq on the next call to receive only new records.
   dropped > 0 means the collector fell behind the event stream and some
   records were lost before capture.
4. stop_patch when done.

WORKED EXAMPLE - echo an input:
  A: modular_agent_core::channel_module::ExternalChannelInModule at x=0, y=0
     configs: {"name": "in"}
  B: modular_agent_core::channel_module::ExternalChannelOutModule at x=240, y=0
     configs: {"name": "out"}
Connect A.value -> B.value. Start the patch and write to "in".
Read "out" with get_external_outputs.

JAVASCRIPT
Use run_script with the built-in ma object. Example source with input {"name":"Demo"}:
{ const p = await ma.create_patch(x.name);
  const prefix = "modular_agent_core::channel_module::";
  const a = await p.add_module(prefix+"ExternalChannelInModule", {name: p.id+"-in"});
  const b = await p.add_module(prefix+"ExternalChannelOutModule", {name: p.id+"-out"}, {x: 240});
  await p.connect(a, "value", b, "value");
  await p.start();
  try {
    await ma.write_channel(p.id+"-in", "hello");
    return (await ma.wait_external_output(p.id+"-out")).value;
  } finally { await p.stop(); } }
Use ma.list_patches() or ma.get_patch(id) for existing patches. Await all operations.
Patch methods: get_spec(), get_modules(), add_module(def_name, configs?, layout?),
connect(source, output, target, input), disconnect(same arguments), start(), stop(),
save(name?), get_errors(options?). Check (await patch.get_errors()).config_errors by module id
before sending inputs. A partial add returns a handle with spec.warning.
Module handles have id, spec, update(patch),
set_configs(configs), remove(). Use the exact def_name from ma.list_module_definitions().
ma.wait_external_output(channel, {timeout_ms, since_seq}?) reads successive records
in call order per channel from the start of this invocation (since_seq omitted or null).
A numeric since_seq reads the first retained record with seq > since_seq independently,
without moving the cursor. timeout_ms includes queue time (default 3000 ms). Use unique channels.
Calls reject on error. Completed changes remain. Check operations in the report.

Inside a patch, the Script module takes JavaScript instance methods as its source:
async process(port, value) { await this.output("value", value); }
Optional start() and stop() share this with process(). Only run_script provides ma."#;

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
    controls: TaskTracker,
}

impl McpServerHandle {
    /// Cancels active MCP sessions and waits for Control and the collector to
    /// finish. Call this before shutting down the HTTP server: an open
    /// session's SSE stream otherwise keeps a graceful shutdown waiting.
    pub async fn stop(self) {
        self.cancel.cancel();
        self.controls.close();
        self.controls.wait().await;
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
    // Subscribe before spawning so an immediate write is captured.
    let collector = tokio::spawn(run_event_collector(
        ma.subscribe(),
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

    let server = McpServer::new(ma, config.patches_dir, ring, cancel.clone());
    let controls = server.controls.clone();
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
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

    (
        router,
        McpServerHandle {
            cancel,
            collector,
            controls,
        },
    )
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
    output_ready: tokio::sync::Notify,
}

impl EventRing {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            errors: Mutex::new(VecDeque::new()),
            outputs: Mutex::new(VecDeque::new()),
            output_ready: tokio::sync::Notify::new(),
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
        drop(outputs);
        self.output_ready.notify_waiters();
    }

    async fn next_output(&self, channel: &str, since_seq: u64) -> OutputRecord {
        loop {
            // Register before checking history to close the check/sleep race.
            let ready = self.output_ready.notified();
            if let Some(output) = self
                .outputs
                .lock()
                .iter()
                .find(|r| r.seq > since_seq && r.channel == channel)
                .cloned()
            {
                return output;
            }
            ready.await;
        }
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
        outputs
            .iter()
            .filter(|r| r.seq > since_seq)
            .filter(|r| channel.is_none_or(|c| r.channel == c))
            .take(limit)
            .cloned()
            .collect()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn run_event_collector(
    mut rx: broadcast::Receiver<crate::EventEnvelope>,
    ma: ModularAgent,
    ring: Arc<EventRing>,
    cancel: CancellationToken,
) {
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

mod control;
mod operations;
use control::{ControlParams, ControlReport};
use operations::Operations;

#[derive(Clone)]
struct McpServer {
    ops: Arc<Operations>,
    controls: TaskTracker,
    shutdown: CancellationToken,
}

impl McpServer {
    fn new(
        ma: ModularAgent,
        patches_dir: Option<PathBuf>,
        ring: Arc<EventRing>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            ops: Arc::new(Operations {
                ma,
                patches_dir,
                ring,
            }),
            shutdown,
            controls: TaskTracker::new(),
        }
    }
}

// Keep the individual tools' original wire shapes. Json<T> lets rmcp
// derive an output schema and supply a text fallback for older clients.
// Validation failures are tool errors that the agent can correct.
fn err(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text)])
}

fn text_result(
    result: Result<String, operations::OperationError>,
) -> Result<CallToolResult, McpError> {
    Ok(match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(e) if e.partial => err(format!("Partial change: {}", e.message)),
        Err(e) => err(e.message),
    })
}

fn json_result<T>(
    result: Result<T, operations::OperationError>,
) -> Result<Json<T>, CallToolResult> {
    result.map(Json).map_err(|e| err(e.message))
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
    /// "n". Pass that config here and the keys it generates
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
}

#[derive(Deserialize, JsonSchema)]
struct UpdateModuleSpecParams {
    /// Module id (as shown in get_patch_spec).
    module_id: String,
    /// Partial spec patch. Recognized keys: "configs" (object, merged into
    /// current configs), "disabled" (bool), and layout/extension fields
    /// such as "x", "y", "width", "height", "title". A null extension
    /// value removes that field. "id", "node_id" and "def_name" are fixed.
    patch: serde_json::Map<String, JsonValue>,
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
struct SavePatchParams {
    /// Patch id to save.
    patch_id: String,
    /// Patch name to save as (relative path without extension, '/' for
    /// folders). Defaults to the patch's current name.
    name: Option<String>,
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
struct GetModuleErrorsResponse {
    /// Current configuration failures by module id, unaffected by the cursor.
    config_errors: std::collections::HashMap<String, String>,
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
    // Keep the MCP schema open while retaining native values until serialization.
    #[schemars(with = "Vec<JsonValue>")]
    outputs: Vec<OutputRecord>,
}

// --- Tools ---

#[tool_router]
impl McpServer {
    /// Run JavaScript to inspect, edit and test patches in one request.
    /// Use x for input and the built-in ma object, e.g. await ma.create_patch("Demo").
    /// Has the same access as the individual patch tools. Return a JSON value.
    /// Changes survive errors. Await every operation, including patch.stop().
    #[tool]
    async fn run_script(
        &self,
        Parameters(p): Parameters<ControlParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<Json<ControlReport>, CallToolResult> {
        let _session = self.controls.token();
        let report = control::run(self.ops.clone(), p, context.ct, &self.shutdown).await;
        if report.error.is_some() {
            return Err(CallToolResult::structured_error(
                serde_json::to_value(report).map_err(|e| err(e.to_string()))?,
            ));
        }
        Ok(Json(report))
    }

    /// List all available module definitions in a compact one-line-per-module
    /// format. Hidden/readonly configs and global configs are omitted.
    #[tool]
    async fn list_module_definitions(&self) -> Result<CallToolResult, McpError> {
        text_result(self.ops.list_module_definitions().await)
    }

    /// Get the full JSON definition of a single module (ports, configs with
    /// types/defaults/descriptions, UI hints).
    #[tool]
    async fn get_module_definition(
        &self,
        Parameters(p): Parameters<GetModuleDefinitionParams>,
    ) -> Result<Json<JsonObject>, CallToolResult> {
        json_result(self.ops.get_module_definition(p).await)
    }

    /// List all currently open patches (id, name, running state).
    #[tool]
    async fn list_patches(&self) -> Result<Json<ListPatchesResponse>, CallToolResult> {
        json_result(self.ops.list_patches().await)
    }

    /// Create a new empty patch with the given name. Returns the patch id
    /// used by all other patch tools.
    #[tool]
    async fn create_patch(
        &self,
        Parameters(p): Parameters<CreatePatchParams>,
    ) -> Result<Json<CreatePatchResponse>, CallToolResult> {
        json_result(self.ops.create_patch(p).await)
    }

    /// Get the live spec of a patch: all modules (with ids, configs, layout)
    /// and connections. This is the current editor canvas state.
    #[tool]
    async fn get_patch_spec(
        &self,
        Parameters(p): Parameters<PatchIdParams>,
    ) -> Result<Json<JsonObject>, CallToolResult> {
        json_result(self.ops.get_patch_spec(p).await)
    }

    /// Add a module to a patch. Returns the created module spec including
    /// its assigned id (needed for add_connection). A warning means the
    /// module was added but its configuration needs repair.
    #[tool]
    async fn add_module(
        &self,
        Parameters(p): Parameters<AddModuleParams>,
    ) -> Result<Json<JsonObject>, CallToolResult> {
        json_result(self.ops.add_module(p).await)
    }

    /// Update a module's spec: configs (merged), disabled flag,
    /// or layout / extension fields (x, y, width, height, title, ...).
    #[tool]
    async fn update_module_spec(
        &self,
        Parameters(p): Parameters<UpdateModuleSpecParams>,
    ) -> Result<CallToolResult, McpError> {
        text_result(self.ops.update_module_spec(p).await)
    }

    /// Set config values on a module (merged into its current configs).
    #[tool]
    async fn set_module_configs(
        &self,
        Parameters(p): Parameters<SetModuleConfigsParams>,
    ) -> Result<CallToolResult, McpError> {
        text_result(self.ops.set_module_configs(p).await)
    }

    /// Remove a module (and all its connections) from a patch.
    #[tool]
    async fn remove_module(
        &self,
        Parameters(p): Parameters<RemoveModuleParams>,
    ) -> Result<CallToolResult, McpError> {
        text_result(self.ops.remove_module(p).await)
    }

    /// Connect a source module's output port to a target module's input port
    /// (or "config:<key>" to drive a config value).
    #[tool]
    async fn add_connection(
        &self,
        Parameters(p): Parameters<ConnectionParams>,
    ) -> Result<CallToolResult, McpError> {
        text_result(self.ops.add_connection(p).await)
    }

    /// Remove a connection from a patch. All four fields must match an
    /// existing connection exactly (see get_patch_spec).
    #[tool]
    async fn remove_connection(
        &self,
        Parameters(p): Parameters<ConnectionParams>,
    ) -> Result<CallToolResult, McpError> {
        text_result(self.ops.remove_connection(p).await)
    }

    /// Save a patch to disk as <patches_dir>/<name>.json.
    #[tool]
    async fn save_patch(
        &self,
        Parameters(p): Parameters<SavePatchParams>,
    ) -> Result<CallToolResult, McpError> {
        text_result(self.ops.save_patch(p).await)
    }

    /// Start all modules in a patch (run the workflow).
    #[tool]
    async fn start_patch(
        &self,
        Parameters(p): Parameters<PatchIdParams>,
    ) -> Result<CallToolResult, McpError> {
        text_result(self.ops.start_patch(p).await)
    }

    /// Stop all modules in a patch.
    #[tool]
    async fn stop_patch(
        &self,
        Parameters(p): Parameters<PatchIdParams>,
    ) -> Result<CallToolResult, McpError> {
        text_result(self.ops.stop_patch(p).await)
    }

    /// Write a test value to a channel that an ExternalChannelInModule of a
    /// running patch listens to. Use get_external_outputs /
    /// get_module_errors afterwards to observe the result.
    #[tool]
    async fn write_channel(
        &self,
        Parameters(p): Parameters<WriteChannelParams>,
    ) -> Result<CallToolResult, McpError> {
        let value = match serde_json::from_value(p.value) {
            Ok(value) => value,
            Err(e) => return Ok(err(format!("Invalid value: {e}"))),
        };
        text_result(self.ops.write_channel(p.channel, value).await)
    }

    /// Get current config_errors by module id (also before starting) and
    /// recent runtime errors. Poll with since_seq
    /// set to the previous latest_seq to receive only new records; dropped
    /// counts events lost when the collector fell behind the event stream.
    #[tool]
    async fn get_module_errors(
        &self,
        Parameters(p): Parameters<GetModuleErrorsParams>,
    ) -> Result<Json<GetModuleErrorsResponse>, CallToolResult> {
        json_result(self.ops.get_module_errors(p).await)
    }

    /// Get recent external output values (from running patches). Poll with
    /// since_seq set to the previous latest_seq to receive only new records;
    /// dropped counts events lost when the collector fell behind the event
    /// stream.
    #[tool]
    async fn get_external_outputs(
        &self,
        Parameters(p): Parameters<GetExternalOutputsParams>,
    ) -> Json<GetExternalOutputsResponse> {
        Json(self.ops.get_external_outputs(p))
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
    use crate::{ChannelKey, Error, ModuleConfigs, ModuleContext, ModuleDefinition, ModuleSpec};
    use operations::validate_config_keys;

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

    /// A definition of a module with dynamic ports plus the spec of an instance that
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
            ma.subscribe(),
            ma.clone(),
            ring.clone(),
            cancel.clone(),
        ));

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

    /// Drives the tool handlers directly against a module with dynamic ports whose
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

        /// A condition value the double rejects AFTER committing it.
        const INVALID_CONDITION: &str = "#err";

        /// This test module rebuilds `c0`..`c(n-1)` and the numbered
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

            // Report the error after storing the updated config.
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
            let server = McpServer::new(
                ma.clone(),
                None,
                Arc::new(EventRing::new()),
                CancellationToken::new(),
            );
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
        async fn shared_edit_distinguishes_validation_errors_from_committed_changes() {
            let (ma, server, patch_id) = setup().await;
            let result =
                add_numbered(&server, &patch_id, json_map(serde_json::json!({"n": 3}))).await;
            let module_id = result_json(&result)["id"].as_str().unwrap().to_owned();
            // Reapplying an invalid condition is still a committed edit.
            for (key, partial) in [("missing", false), ("c2", true), ("c2", true)] {
                let edit = server
                    .ops
                    .set_module_configs(SetModuleConfigsParams {
                        module_id: module_id.clone(),
                        configs: json_map(serde_json::json!({(key): INVALID_CONDITION})),
                    })
                    .await;
                assert_eq!(edit.unwrap_err().partial, partial);
            }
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

        #[test]
        fn list_tools_carries_output_schema_for_converted_tools() {
            let tools = McpServer::tool_router().list_all();
            assert!(!tools.iter().any(|t| t.name == "run_control"));
            let tool = |name: &str| {
                tools
                    .iter()
                    .find(|t| t.name == name)
                    .unwrap_or_else(|| panic!("tool {name} not found"))
            };
            for name in [
                "run_script",
                "get_module_definition",
                "list_patches",
                "create_patch",
                "get_patch_spec",
                "add_module",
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
            let schema = tool("get_external_outputs").output_schema.clone().unwrap();
            let outputs = &schema["properties"]["outputs"];
            assert_eq!(outputs["type"], "array");
            assert!(outputs.get("items").is_none_or(|items| items == true));
            // Text-ack tools stay schema-less.
            assert!(tool("list_module_definitions").output_schema.is_none());
            assert!(tool("start_patch").output_schema.is_none());
            assert!(tool("write_channel").output_schema.is_none());
        }
    }
}
