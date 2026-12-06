//! Model Context Protocol (MCP) integration for external tool servers.
//!
//! This module provides integration with MCP-compliant tool servers, allowing
//! external tools to be registered and called through the standard tool registry.
//!
//! MCP is a protocol for connecting LLM applications with external tool providers.
//! This module supports loading MCP server configurations from JSON files
//! (compatible with Claude Desktop format) and keeps one connection per
//! server, shared by the server's tools.
//!
//! # Features
//!
//! - Load MCP server configurations from JSON files
//! - One connection per MCP server, made on first use
//! - Register MCP tools with the global tool registry
//! - Connections closed by [`ModularAgent::shutdown`]
//!
//! # Example
//!
//! ```no_run
//! use modular_agent_core::ModularAgent;
//! use modular_agent_core::mcp::register_tools_from_mcp_json;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let ma = ModularAgent::init()?;
//!
//!     // Load and register tools from MCP configuration
//!     let tools = register_tools_from_mcp_json(&ma, "mcp.json").await?;
//!     println!("Registered {} MCP tools", tools.len());
//!
//!     // ... use tools ...
//!
//!     // Closes the connections and stops the server processes
//!     ma.shutdown(std::time::Duration::from_secs(5)).await?;
//!     Ok(())
//! }
//! ```

#![cfg(feature = "mcp")]

use crate::error::Result;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hasher;
use std::path::Path;
use std::time::Duration;

use modular_agent_core::{
    Error, ModularAgent, ModuleContext, Resource, ResourceOptions, Value, async_trait,
};
use rmcp::{
    model::{CallToolRequestParams, CallToolResult},
    service::ServiceExt,
    transport::{ConfigureCommandExt, TokioChildProcess},
};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;

#[cfg(feature = "mcp-http-client")]
use rmcp::transport::{
    StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
};

use crate::tool::{Tool, ToolInfo, register_tool};

/// Tool implementation that delegates to an MCP server.
struct MCPTool {
    /// Holds the connection to the server.
    ma: ModularAgent,
    /// Name of the MCP server this tool belongs to.
    server_name: String,
    /// Configuration for connecting to the MCP server.
    server_config: MCPServerConfig,
    /// The underlying MCP tool definition.
    tool: rmcp::model::Tool,
    /// Tool metadata for registration.
    info: ToolInfo,
}

impl MCPTool {
    /// Creates a new MCPTool from server configuration and tool definition.
    ///
    /// # Arguments
    ///
    /// * `ma` - Where the connection to the server is held
    /// * `name` - The registered tool name (see [`mcp_tool_name`])
    /// * `server_name` - Name of the MCP server
    /// * `server_config` - Configuration for the MCP server
    /// * `tool` - The MCP tool definition
    fn new(
        ma: ModularAgent,
        name: String,
        server_name: String,
        server_config: MCPServerConfig,
        tool: rmcp::model::Tool,
    ) -> Self {
        let info = ToolInfo::new(
            name,
            tool.description.clone().unwrap_or_default().into_owned(),
            serde_json::to_value(&tool.input_schema).ok(),
        );
        Self {
            ma,
            server_name,
            server_config,
            tool,
            info,
        }
    }

    /// Invokes the tool on the MCP server.
    ///
    /// Calls the tool on the server's connection. A transport-level failure
    /// retires the connection, reconnects, and retries the call exactly once.
    async fn tool_call(&self, _ctx: ModuleContext, value: Value) -> Result<Value> {
        let arguments = value.as_object().map(|obj| {
            obj.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        serde_json::to_value(v).unwrap_or(serde_json::Value::Null),
                    )
                })
                .collect::<serde_json::Map<String, serde_json::Value>>()
        });

        let conn = connection(&self.ma, &self.server_name, &self.server_config).await?;

        let tool_result = match self.call_once(&conn, arguments.clone()).await {
            Ok(result) => result,
            Err(e) => {
                log::warn!(
                    "MCP tool call '{}' failed ({}); reconnecting to server '{}' and retrying",
                    self.tool.name,
                    e,
                    self.server_name
                );
                conn.retire();
                let conn = connection(&self.ma, &self.server_name, &self.server_config).await?;
                // Retire the replacement too so the next caller reconnects
                // immediately instead of paying a guaranteed-failed call first.
                self.call_once(&conn, arguments)
                    .await
                    .inspect_err(|_| conn.retire())?
            }
        };

        call_tool_result_to_value(tool_result)
    }

    /// Performs a single tool call on the given connection.
    ///
    /// Returns `Err` only for transport/protocol-level failures (an `Err`
    /// from the rmcp call); tool-level failures arrive as `Ok` with
    /// `is_error` set and must not trigger a reconnect.
    async fn call_once(
        &self,
        conn: &MCPConnection,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<CallToolResult> {
        let service = conn.service.lock().await;
        let mut params = CallToolRequestParams::new(self.tool.name.clone());
        if let Some(arguments) = arguments {
            params = params.with_arguments(arguments);
        }
        service
            .call_tool(params)
            .await
            .map_err(|e| Error::Other(format!("Failed to call MCP tool '{}': {e}", self.info.name)))
    }
}

#[async_trait]
impl Tool for MCPTool {
    fn info(&self) -> &ToolInfo {
        &self.info
    }

    async fn call(&self, ctx: ModuleContext, args: Value) -> Result<Value> {
        self.tool_call(ctx, args).await
    }
}

/// Root configuration structure for MCP servers.
///
/// Compatible with the Claude Desktop MCP configuration format (`mcp.json`).
///
/// # Example JSON
///
/// ```json
/// {
///   "mcpServers": {
///     "filesystem": {
///       "command": "npx",
///       "args": ["-y", "@anthropic/mcp-server-filesystem", "/path/to/dir"]
///     },
///     "remote": {
///       "url": "https://example.com/mcp",
///       "headers": { "Authorization": "Bearer <token>" }
///     }
///   }
/// }
/// ```
#[derive(Debug, Deserialize)]
pub struct MCPConfig {
    /// Map of server names to their configurations.
    #[serde(rename = "mcpServers")]
    pub mcp_servers: HashMap<String, MCPServerConfig>,
}

/// Configuration for a single MCP server.
///
/// Either a local server spawned as a child process (`command`) or a remote
/// streamable HTTP server (`url`). Untagged: extra fields such as
/// `"type": "http"` in Claude Code style configs are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(untagged)]
pub enum MCPServerConfig {
    /// Remote MCP server reached over streamable HTTP.
    Http {
        /// The server endpoint URL (e.g., "https://example.com/mcp").
        url: String,

        /// Optional headers sent with every request (e.g., Authorization).
        #[serde(default)]
        headers: Option<BTreeMap<String, String>>,
    },
    /// Local MCP server spawned as a child process.
    Stdio {
        /// The command to execute (e.g., "npx", "node", "python").
        command: String,

        /// Arguments to pass to the command.
        #[serde(default)]
        args: Vec<String>,

        /// Optional environment variables for the process.
        #[serde(default)]
        env: Option<BTreeMap<String, String>>,
    },
}

impl MCPServerConfig {
    /// Connection target (command or URL) for log messages.
    fn endpoint(&self) -> &str {
        match self {
            MCPServerConfig::Http { url, .. } => url,
            MCPServerConfig::Stdio { command, .. } => command,
        }
    }
}

/// Type alias for a running MCP service connection.
type MCPService = rmcp::service::RunningService<rmcp::service::RoleClient, ()>;

/// A connection to an MCP server.
struct MCPConnection {
    // Held for the length of a call, so the calls to a server go one at a time.
    service: AsyncMutex<MCPService>,
}

/// The connection to a server, made on first use and shared by the server's
/// tools.
///
/// It stays open while no call is under way: a local server is a process that
/// may keep state from one call to the next. A server whose config has changed
/// gets another connection.
async fn connection(
    ma: &ModularAgent,
    server_name: &str,
    config: &MCPServerConfig,
) -> Result<Resource<MCPConnection>> {
    let name = server_name.to_string();
    let options = ResourceOptions::new().idle(Duration::MAX).close(
        move |connection: MCPConnection| async move {
            log::debug!("Closing MCP connection for '{name}'");
            if let Err(e) = connection.service.into_inner().cancel().await {
                log::warn!("Failed to cancel MCP service '{name}': {e}");
            }
        },
    );
    ma.resource_with((server_name.to_string(), config.clone()), options, || {
        connect(server_name, config)
    })
    .await
}

/// Starts the server's process, or reaches the server over HTTP, and
/// initializes MCP on the transport.
async fn connect(server_name: &str, config: &MCPServerConfig) -> Result<MCPConnection> {
    log::info!(
        "Starting MCP server '{}' ({})",
        server_name,
        config.endpoint()
    );

    // Start new MCP service. Both transports produce the same
    // RunningService and InitializeError types, so the serve error is
    // mapped once after the match.
    let service = match config {
        MCPServerConfig::Stdio { command, args, env } => {
            let transport = TokioChildProcess::new(Command::new(command).configure(|cmd| {
                for arg in args {
                    cmd.arg(arg);
                }
                if let Some(env) = env {
                    for (key, value) in env {
                        cmd.env(key, value);
                    }
                }
            }))
            .map_err(|e| {
                log::error!("Failed to start MCP process for '{}': {}", server_name, e);
                Error::Other(format!(
                    "Failed to start MCP process for '{}': {e}",
                    server_name
                ))
            })?;
            ().serve(transport).await
        }
        #[cfg(feature = "mcp-http-client")]
        MCPServerConfig::Http { url, headers } => {
            let mut transport_config = StreamableHttpClientTransportConfig::with_uri(url.clone());
            if let Some(headers) = headers {
                let mut header_map = HashMap::new();
                for (name, value) in headers {
                    let header_name =
                        http::HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                            Error::Other(format!(
                                "Invalid header name '{}' for MCP server '{}': {e}",
                                name, server_name
                            ))
                        })?;
                    let header_value = http::HeaderValue::from_str(value).map_err(|e| {
                        Error::Other(format!(
                            "Invalid value for header '{}' of MCP server '{}': {e}",
                            name, server_name
                        ))
                    })?;
                    header_map.insert(header_name, header_value);
                }
                transport_config = transport_config.custom_headers(header_map);
            }
            ().serve(StreamableHttpClientTransport::from_config(transport_config))
                .await
        }
        #[cfg(not(feature = "mcp-http-client"))]
        MCPServerConfig::Http { .. } => {
            return Err(Error::Other(format!(
                "MCP server '{}' is configured with a URL, but this build lacks \
                 the mcp-http-client feature",
                server_name
            )));
        }
    };
    let service = service.map_err(|e| {
        log::error!("Failed to start MCP service for '{}': {}", server_name, e);
        Error::Other(format!(
            "Failed to start MCP service for '{}': {e}",
            server_name
        ))
    })?;

    log::info!("Successfully started MCP server '{}'", server_name);

    Ok(MCPConnection {
        service: AsyncMutex::new(service),
    })
}

/// Longest tool name the OpenAI and Anthropic APIs accept
/// (`^[a-zA-Z0-9_-]{1,64}$`).
const MAX_TOOL_NAME_LEN: usize = 64;

/// Returns the registry name of an MCP tool: `<server>__<tool>`, with every
/// character the LLM APIs reject replaced by `_`.
///
/// The registry key is the name sent to the API, so a tool call comes back
/// under the same key and needs no reverse mapping. A name over
/// [`MAX_TOOL_NAME_LEN`] is cut short and suffixed with a hash of the
/// unsanitized name, so long names that share a prefix stay distinct.
fn mcp_tool_name(server_name: &str, tool_name: &str) -> String {
    let raw = format!("{server_name}__{tool_name}");
    let name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.len() <= MAX_TOOL_NAME_LEN {
        return name;
    }
    let mut hasher = fnv::FnvHasher::default();
    hasher.write(raw.as_bytes());
    let suffix = format!("_{:08x}", hasher.finish() as u32);
    // name is ASCII after sanitizing, so byte slicing stays on char boundaries.
    format!("{}{suffix}", &name[..MAX_TOOL_NAME_LEN - suffix.len()])
}

/// Registers all tools from a single MCP server.
///
/// Connects to the MCP server, lists its available tools, and registers
/// each one with the global tool registry under [`mcp_tool_name`].
///
/// # Arguments
///
/// * `ma` - Where the connection to the server is held
/// * `server_name` - Name of the MCP server
/// * `server_config` - Configuration for the MCP server
/// * `seen` - Names registered so far in this load, mapped to their
///   `server/tool` origin, to reject two tools sanitized to one name
///
/// # Returns
///
/// A vector of registered tool names.
async fn register_tools_from_server(
    ma: &ModularAgent,
    server_name: String,
    server_config: MCPServerConfig,
    seen: &mut HashMap<String, String>,
) -> Result<Vec<String>> {
    log::debug!("Registering tools from MCP server '{}'", server_name);

    let conn = connection(ma, &server_name, &server_config).await?;

    // List all available tools from this server. list_all_tools follows
    // nextCursor pagination, so servers with more tools than one page are
    // fully enumerated.
    log::debug!("Listing tools from MCP server '{}'", server_name);
    let tools = {
        let service = conn.service.lock().await;
        service.list_all_tools().await.map_err(|e| {
            log::error!("Failed to list MCP tools for '{}': {}", server_name, e);
            Error::Other(format!(
                "Failed to list MCP tools for '{}': {e}",
                server_name
            ))
        })?
    };

    let mut registered_tool_names = Vec::new();

    for tool_info in tools {
        let mcp_tool_name = mcp_tool_name(&server_name, &tool_info.name);
        let origin = format!("{}/{}", server_name, tool_info.name);
        if let Some(other) = seen.get(&mcp_tool_name) {
            return Err(Error::Other(format!(
                "MCP tools '{other}' and '{origin}' both map to the tool name \
                 '{mcp_tool_name}'; rename one of the servers in mcp.json"
            )));
        }
        seen.insert(mcp_tool_name.clone(), origin);
        registered_tool_names.push(mcp_tool_name.clone());

        register_tool(MCPTool::new(
            // base(): the tool outlives this call.
            ma.base(),
            mcp_tool_name.clone(),
            server_name.clone(),
            server_config.clone(),
            tool_info,
        ));
        log::debug!("Registered MCP tool '{}'", mcp_tool_name);
    }

    log::info!(
        "Registered {} tools from MCP server '{}'",
        registered_tool_names.len(),
        server_name
    );

    Ok(registered_tool_names)
}

/// Loads MCP configuration from a JSON file and registers all tools
///
/// # Arguments
/// * `ma` - Holds the connections to the servers; its
///   [`shutdown`](ModularAgent::shutdown) closes them
/// * `json_path` - Path to the mcp.json file
///
/// # Returns
/// A vector of registered tool names (`<server>__<tool>`, sanitized for the
/// LLM APIs' tool-name rules)
///
/// # Example
/// ```no_run
/// use modular_agent_core::ModularAgent;
/// use modular_agent_core::mcp::register_tools_from_mcp_json;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let ma = ModularAgent::init()?;
///     let tool_names = register_tools_from_mcp_json(&ma, "mcp.json").await?;
///     println!("Registered {} tools", tool_names.len());
///     Ok(())
/// }
/// ```
pub async fn register_tools_from_mcp_json<P: AsRef<Path>>(
    ma: &ModularAgent,
    json_path: P,
) -> Result<Vec<String>> {
    let path = json_path.as_ref();
    log::info!("Loading MCP configuration from: {}", path.display());

    // Read the JSON file
    let json_content = std::fs::read_to_string(path).map_err(|e| {
        log::error!("Failed to read MCP config file '{}': {}", path.display(), e);
        Error::Other(format!("Failed to read MCP config file: {e}"))
    })?;

    // Parse the JSON
    let config: MCPConfig = serde_json::from_str(&json_content).map_err(|e| {
        log::error!("Failed to parse MCP config JSON: {}", e);
        Error::Other(format!("Failed to parse MCP config JSON: {e}"))
    })?;

    log::info!("Found {} MCP servers in config", config.mcp_servers.len());

    let mut registered_tool_names = Vec::new();
    let mut seen = HashMap::new();

    // Iterate through each MCP server
    for (server_name, server_config) in config.mcp_servers {
        let tools = register_tools_from_server(ma, server_name, server_config, &mut seen).await?;
        registered_tool_names.extend(tools);
    }

    log::info!(
        "Successfully registered {} MCP tools total",
        registered_tool_names.len()
    );

    Ok(registered_tool_names)
}

/// Converts an MCP tool call result to an Value.
///
/// Prefers the structured payload (`structuredContent`) when the server
/// provides one; otherwise extracts text content from the result and returns
/// it as an array. If the result indicates an error, returns an Error
/// instead, built the same way.
fn call_tool_result_to_value(result: CallToolResult) -> Result<Value> {
    if result.is_error == Some(true) {
        let message = match &result.structured_content {
            Some(v) => v.to_string(),
            None => serde_json::to_string(&text_contents(&result))
                .map_err(|e| Error::InvalidValue(e.to_string()))?,
        };
        return Err(Error::Other(message));
    }
    if let Some(v) = result.structured_content {
        return Value::from_json(v);
    }
    Ok(text_contents(&result))
}

/// Collects the text blocks of a tool result into an Value array.
fn text_contents(result: &CallToolResult) -> Value {
    let contents: Vec<Value> = result
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| Value::string(t.text.clone())))
        .collect();
    Value::array(contents.into())
}

#[cfg(test)]
mod tests {
    use rmcp::model::ContentBlock;
    use serde_json::json;

    use super::*;

    #[test]
    fn call_result_prefers_structured_content() {
        // CallToolResult::structured adds a text fallback alongside
        // structuredContent; the structured payload must win over it.
        let result = CallToolResult::structured(json!({"a": 1}));
        let value = call_tool_result_to_value(result).unwrap();
        let obj = value.as_object().unwrap();
        assert_eq!(obj.get("a"), Some(&Value::integer(1)));
    }

    #[test]
    fn call_result_without_structured_content_collects_text() {
        let result = CallToolResult::success(vec![
            ContentBlock::text("hello"),
            ContentBlock::text("world"),
        ]);
        let value = call_tool_result_to_value(result).unwrap();
        let expected = Value::array(vec![Value::string("hello"), Value::string("world")].into());
        assert_eq!(value, expected);
    }

    #[test]
    fn call_result_error_prefers_structured_content() {
        let result = CallToolResult::structured_error(json!({"reason": "bad input"}));
        let err = call_tool_result_to_value(result).unwrap_err();
        match err {
            Error::Other(message) => assert_eq!(message, r#"{"reason":"bad input"}"#),
            other => panic!("expected Error::Other, got {:?}", other),
        }
    }

    #[test]
    fn call_result_error_without_structured_content_serializes_text() {
        let result = CallToolResult::error(vec![ContentBlock::text("boom")]);
        let err = call_tool_result_to_value(result).unwrap_err();
        match err {
            Error::Other(message) => assert_eq!(message, r#"["boom"]"#),
            other => panic!("expected Error::Other, got {:?}", other),
        }
    }

    #[test]
    fn tool_name_joins_server_and_tool() {
        assert_eq!(mcp_tool_name("fs", "read_file"), "fs__read_file");
        assert_eq!(mcp_tool_name("my-srv", "get-item"), "my-srv__get-item");
    }

    #[test]
    fn tool_name_replaces_rejected_characters() {
        let name = mcp_tool_name("my.server", "ns:tool name/é");
        assert_eq!(name, "my_server__ns_tool_name__");
        assert!(crate::tool::is_valid_tool_name(&name));
    }

    #[test]
    fn tool_name_over_limit_is_truncated_with_hash() {
        let long_tool = "t".repeat(80);
        let a = mcp_tool_name("server", &format!("{long_tool}_a"));
        let b = mcp_tool_name("server", &format!("{long_tool}_b"));
        assert_eq!(a.len(), MAX_TOOL_NAME_LEN);
        assert!(crate::tool::is_valid_tool_name(&a));
        assert!(a.starts_with("server__ttt"));
        assert_ne!(a, b);
        assert_eq!(a, mcp_tool_name("server", &format!("{long_tool}_a")));
    }

    #[test]
    fn tool_name_at_limit_is_kept() {
        let tool = "t".repeat(MAX_TOOL_NAME_LEN - "s__".len());
        assert_eq!(mcp_tool_name("s", &tool), format!("s__{tool}"));
    }

    #[test]
    fn config_deserializes_stdio_form() {
        let json = r#"{
            "mcpServers": {
                "fs": {
                    "command": "npx",
                    "args": ["-y", "pkg"],
                    "env": { "KEY": "VALUE" }
                }
            }
        }"#;
        let config: MCPConfig = serde_json::from_str(json).unwrap();
        match &config.mcp_servers["fs"] {
            MCPServerConfig::Stdio { command, args, env } => {
                assert_eq!(command, "npx");
                assert_eq!(args, &["-y", "pkg"]);
                assert_eq!(env.as_ref().unwrap()["KEY"], "VALUE");
            }
            other => panic!("expected stdio config, got {:?}", other),
        }
    }

    #[test]
    fn config_deserializes_url_form() {
        // "type" is an extra field in Claude Code style configs; untagged
        // deserialization must ignore it.
        let json = r#"{
            "mcpServers": {
                "remote": { "type": "http", "url": "https://example.com/mcp" }
            }
        }"#;
        let config: MCPConfig = serde_json::from_str(json).unwrap();
        match &config.mcp_servers["remote"] {
            MCPServerConfig::Http { url, headers } => {
                assert_eq!(url, "https://example.com/mcp");
                assert!(headers.is_none());
            }
            other => panic!("expected http config, got {:?}", other),
        }
    }

    #[test]
    fn config_deserializes_url_form_with_headers() {
        let json = r#"{
            "mcpServers": {
                "remote": {
                    "url": "https://example.com/mcp",
                    "headers": { "Authorization": "Bearer token" }
                }
            }
        }"#;
        let config: MCPConfig = serde_json::from_str(json).unwrap();
        match &config.mcp_servers["remote"] {
            MCPServerConfig::Http { url, headers } => {
                assert_eq!(url, "https://example.com/mcp");
                assert_eq!(headers.as_ref().unwrap()["Authorization"], "Bearer token");
            }
            other => panic!("expected http config, got {:?}", other),
        }
    }
}
