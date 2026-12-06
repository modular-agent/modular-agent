use modular_agent_core::tool;
use modular_agent_core::{
    ContentBlock, Error, Message, MessageContent, ModularAgent, Resource, ResourceOptions, Result,
    ToolCall, ToolCallFunction, Usage, Value, ValueMap,
};

use crate::models_config::Provider;
use crate::provider::{CLIENT_IDLE, CacheRetention, ClientKey};
const ANTHROPIC_VERSION: &str = "2023-06-01";

// ============================================================================
// Client management
// ============================================================================

pub(crate) struct ClaudeClient {
    http: reqwest::Client,
    /// `None`: requests carry no `x-api-key` header.
    api_key: Option<String>,
    api_base: String,
}

/// The client for a provider's connection settings, shared by the modules
/// that use them and built on first use.
pub(crate) async fn get_client(
    ma: &ModularAgent,
    provider: &Provider,
) -> Result<Resource<ClaudeClient>> {
    let key = ClientKey::of(provider)?;
    ma.resource_with(
        key.clone(),
        ResourceOptions::new().idle(CLIENT_IDLE),
        || async move {
            // Timeouts keep a hung server from blocking process() forever;
            // read_timeout is idle time between reads, so streaming is safe.
            let http = reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .read_timeout(std::time::Duration::from_secs(120))
                .build()
                .map_err(|e| Error::IoError(format!("Claude client build error: {}", e)))?;
            Ok(ClaudeClient {
                http,
                api_key: key.api_key,
                api_base: key.base_url,
            })
        },
    )
    .await
}

// ============================================================================
// HTTP request methods
// ============================================================================

impl ClaudeClient {
    fn messages_url(&self) -> String {
        format!("{}/v1/messages", self.api_base.trim_end_matches('/'))
    }

    fn authorized(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => builder.header("x-api-key", key),
            None => builder,
        }
    }

    pub(crate) async fn create_message(&self, request: &ClaudeRequest) -> Result<ClaudeResponse> {
        let resp = self
            .authorized(self.http.post(self.messages_url()))
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .json(request)
            .send()
            .await
            .map_err(|e| crate::http_error::map_reqwest_error("Claude request error", e))?;

        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            let retry_after = crate::http_error::parse_retry_after(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            return Err(map_http_error(status, &body, retry_after));
        }

        let response: ClaudeResponse = resp
            .json()
            .await
            .map_err(|e| crate::http_error::map_reqwest_error("Claude response parse error", e))?;

        Ok(response)
    }

    pub(crate) async fn create_message_stream(
        &self,
        request: &ClaudeRequest,
    ) -> Result<impl futures::Stream<Item = Result<ClaudeStreamEvent>>> {
        use eventsource_stream::Eventsource;
        use futures::StreamExt;

        let resp = self
            .authorized(self.http.post(self.messages_url()))
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .json(request)
            .send()
            .await
            .map_err(|e| crate::http_error::map_reqwest_error("Claude stream request error", e))?;

        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            let retry_after = crate::http_error::parse_retry_after(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            return Err(map_http_error(status, &body, retry_after));
        }

        let stream = resp
            .bytes_stream()
            .eventsource()
            .map(|result| match result {
                Ok(event) => {
                    if event.data == "[DONE]" {
                        return Ok(ClaudeStreamEvent::MessageStop {});
                    }
                    serde_json::from_str::<ClaudeStreamEvent>(&event.data)
                        .map_err(|e| Error::IoError(format!("Claude stream parse error: {}", e)))
                }
                Err(e) => Err(Error::IoError(format!("Claude stream error: {}", e))),
            });

        Ok(stream)
    }
}

fn map_http_error(status: u16, body: &str, retry_after: Option<std::time::Duration>) -> Error {
    // 429 takes precedence over overflow detection so throttling responses
    // whose body happens to mention prompt size stay retryable.
    if status == 429 {
        let lower = body.to_lowercase();
        if crate::http_error::mentions_quota_exhausted(&lower) {
            return Error::InvalidConfig(format!("Claude quota exhausted: {}", body));
        }
        return Error::RateLimited {
            message: format!("Claude rate limited: {}", body),
            retry_after,
        };
    }
    if is_context_overflow(status, body) {
        return Error::ContextOverflow(format!("Claude context overflow: {}", body));
    }
    match status {
        401 => Error::InvalidConfig(format!("Invalid Claude API key: {}", body)),
        400 => Error::InvalidValue(format!("Claude Bad Request: {}", body)),
        500..=599 => Error::Overloaded(format!("Claude API Error ({}): {}", status, body)),
        _ => Error::IoError(format!("Claude API Error ({}): {}", status, body)),
    }
}

fn is_context_overflow(status: u16, body: &str) -> bool {
    // 413 unambiguously means the request was too large
    if status == 413 {
        return true;
    }
    let lower = body.to_lowercase();
    if crate::http_error::mentions_rate_limit(&lower) {
        return false;
    }
    lower.contains("prompt is too long") || lower.contains("request_too_large")
}

// ============================================================================
// Serde type definitions
// ============================================================================

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ClaudeRequest {
    pub model: String,
    pub max_tokens: u32,
    pub messages: Vec<ClaudeMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<ClaudeContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ClaudeTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ClaudeThinkingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<ClaudeOutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub(crate) struct ClaudeMessage {
    pub role: String,
    pub content: ClaudeContent,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(untagged)]
pub(crate) enum ClaudeContent {
    Text(String),
    Blocks(Vec<ClaudeContentBlock>),
}

// cache_control is only declared on the variants that can be the tail of a
// system or user message; assistant-only blocks are never cache anchors.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(tag = "type")]
pub(crate) enum ClaudeContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "image")]
    Image {
        source: ClaudeImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: ClaudeToolResultContent,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "thinking")]
    Thinking { thinking: String, signature: String },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
}

/// `tool_result.content` accepts either a plain string or an array of
/// text/image blocks. The string form is kept for text-only results so the
/// wire format stays identical to what older releases sent.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(untagged)]
pub(crate) enum ClaudeToolResultContent {
    Text(String),
    Blocks(Vec<ClaudeContentBlock>),
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub(crate) struct CacheControl {
    #[serde(rename = "type")]
    pub control_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub(crate) struct ClaudeImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub media_type: String,
    pub data: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ClaudeTool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "type")]
pub(crate) enum ClaudeThinkingConfig {
    #[serde(rename = "enabled")]
    Enabled { budget_tokens: u32 },
    #[serde(rename = "adaptive")]
    Adaptive {},
    #[serde(rename = "disabled")]
    Disabled {},
}

/// Output-level controls. `effort` steers adaptive-thinking depth
/// (low/medium/high) on models that take `thinking: {"type": "adaptive"}`;
/// `format` is the structured-output format, passed through from the
/// `options` config as written.
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(crate) struct ClaudeOutputConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<serde_json::Value>,
}

/// Anthropic's minimum accepted `thinking.budget_tokens`.
pub(crate) const MIN_THINKING_BUDGET_TOKENS: u32 = 1024;

/// Thinking token budget per level for Claude models on the `budget_tokens`
/// mechanism. Values follow pi-module's per-level budgets; the API
/// minimum is 1024.
pub(crate) fn thinking_budget_tokens(level: crate::capabilities::ThinkingLevel) -> u32 {
    use crate::capabilities::ThinkingLevel::*;
    match level {
        Minimal => MIN_THINKING_BUDGET_TOKENS,
        Low => 2048,
        Medium => 8192,
        High => 16384,
        // Budget models default to minimal..high and any level mapped in
        // models.json carries an effort string (the adaptive path), so these
        // only keep the scale doubling.
        XHigh => 32768,
        Max => 65536,
    }
}

// Response types

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ClaudeResponse {
    pub id: String,
    pub content: Vec<ClaudeResponseBlock>,
    pub stop_reason: Option<String>,
    pub usage: ClaudeUsage,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(tag = "type")]
pub(crate) enum ClaudeResponseBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "thinking")]
    Thinking { thinking: String, signature: String },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
}

// Every field is defaulted because message_delta events may carry only
// output_tokens; the cache fields are absent entirely on older responses.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub(crate) struct ClaudeUsage {
    #[serde(default)]
    pub input_tokens: u32,
    #[serde(default)]
    pub output_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
}

// Streaming types

#[derive(serde::Deserialize)]
#[serde(tag = "type")]
pub(crate) enum ClaudeStreamEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: ClaudeStreamMessageStart },
    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        index: usize,
        content_block: ClaudeResponseBlock,
    },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta { index: usize, delta: ClaudeDelta },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop {
        #[allow(dead_code)]
        index: usize,
    },
    #[serde(rename = "message_delta")]
    MessageDelta {
        delta: ClaudeMessageDelta,
        #[serde(default)]
        usage: Option<ClaudeUsage>,
    },
    #[serde(rename = "message_stop")]
    MessageStop {},
    #[serde(rename = "ping")]
    Ping {},
    #[serde(rename = "error")]
    Error { error: ClaudeApiError },
}

#[derive(serde::Deserialize)]
#[serde(tag = "type")]
#[allow(clippy::enum_variant_names)]
pub(crate) enum ClaudeDelta {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "input_json_delta")]
    InputJsonDelta { partial_json: String },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta { thinking: String },
    #[serde(rename = "signature_delta")]
    SignatureDelta { signature: String },
}

/// Subset of the message_start payload; only usage is consumed.
#[derive(serde::Deserialize)]
pub(crate) struct ClaudeStreamMessageStart {
    #[serde(default)]
    pub usage: Option<ClaudeUsage>,
}

#[derive(serde::Deserialize)]
pub(crate) struct ClaudeMessageDelta {
    pub stop_reason: Option<String>,
}

#[derive(serde::Deserialize)]
pub(crate) struct ClaudeApiError {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    pub error_type: String,
    pub message: String,
}

// ============================================================================
// Message conversion functions
// ============================================================================

/// Convert internal messages to Claude API format.
///
/// Returns (system_prompt, messages) where system messages are extracted
/// as a separate top-level field (Claude API requirement).
pub(crate) fn messages_to_claude(
    messages: &im::Vector<Value>,
) -> (Option<String>, Vec<ClaudeMessage>) {
    let mut system_parts: Vec<String> = Vec::new();
    let mut claude_messages: Vec<ClaudeMessage> = Vec::new();

    for msg_value in messages.iter() {
        let Some(msg) = msg_value.as_message() else {
            continue;
        };

        match msg.role.as_str() {
            "system" => {
                let text = msg.text();
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            "user" => {
                let content = build_user_content(msg);
                claude_messages.push(ClaudeMessage {
                    role: "user".to_string(),
                    content,
                });
            }
            "assistant" => {
                let content = build_assistant_content(msg);
                claude_messages.push(ClaudeMessage {
                    role: "assistant".to_string(),
                    content,
                });
            }
            "tool" => {
                let tool_use_id = msg
                    .id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                // Claude only expects is_error when true; omit it otherwise to
                // avoid sending a redundant `false`.
                let is_error = if msg.is_error == Some(true) {
                    Some(true)
                } else {
                    None
                };
                claude_messages.push(ClaudeMessage {
                    role: "user".to_string(),
                    content: ClaudeContent::Blocks(vec![ClaudeContentBlock::ToolResult {
                        tool_use_id,
                        content: build_tool_result_content(msg),
                        is_error,
                        cache_control: None,
                    }]),
                });
            }
            _ => {
                // Treat unknown roles as user messages
                claude_messages.push(ClaudeMessage {
                    role: "user".to_string(),
                    content: ClaudeContent::Text(msg.text()),
                });
            }
        }
    }

    let system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };

    (system, claude_messages)
}

/// Build `tool_result.content` from a tool-role message. Block content maps
/// to Claude's text/image blocks so tool results carrying images reach the
/// model instead of being flattened to text (which drops them); anything
/// else keeps the legacy plain-string form.
fn build_tool_result_content(msg: &Message) -> ClaudeToolResultContent {
    let MessageContent::Blocks(content_blocks) = &msg.content else {
        return ClaudeToolResultContent::Text(msg.text());
    };
    let mut blocks: Vec<ClaudeContentBlock> = Vec::new();
    for block in content_blocks {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                blocks.push(ClaudeContentBlock::Text {
                    text: text.clone(),
                    cache_control: None,
                });
            }
            ContentBlock::Image { data, mime_type } => {
                blocks.push(ClaudeContentBlock::Image {
                    source: ClaudeImageSource {
                        source_type: "base64".to_string(),
                        media_type: mime_type.clone(),
                        data: data.clone(),
                    },
                    cache_control: None,
                });
            }
            // Thinking cannot legitimately appear in a tool result.
            _ => {}
        }
    }
    if blocks.is_empty() {
        return ClaudeToolResultContent::Text(msg.text());
    }
    ClaudeToolResultContent::Blocks(blocks)
}

fn build_user_content(msg: &Message) -> ClaudeContent {
    let mut blocks: Vec<ClaudeContentBlock> = Vec::new();

    #[cfg(feature = "image")]
    if let Some(image) = &msg.image {
        let base64_str = image.get_base64();
        if let Some((media_type, data)) = parse_base64_image(&base64_str) {
            blocks.push(ClaudeContentBlock::Image {
                source: ClaudeImageSource {
                    source_type: "base64".to_string(),
                    media_type,
                    data,
                },
                cache_control: None,
            });
        }
    }

    match &msg.content {
        MessageContent::Text(text) => {
            if blocks.is_empty() {
                return ClaudeContent::Text(text.clone());
            }
            if !text.is_empty() {
                blocks.push(ClaudeContentBlock::Text {
                    text: text.clone(),
                    cache_control: None,
                });
            }
        }
        MessageContent::Blocks(content_blocks) => {
            for block in content_blocks {
                match block {
                    ContentBlock::Text { text } if !text.is_empty() => {
                        blocks.push(ClaudeContentBlock::Text {
                            text: text.clone(),
                            cache_control: None,
                        });
                    }
                    ContentBlock::Image { data, mime_type } => {
                        blocks.push(ClaudeContentBlock::Image {
                            source: ClaudeImageSource {
                                source_type: "base64".to_string(),
                                media_type: mime_type.clone(),
                                data: data.clone(),
                            },
                            cache_control: None,
                        });
                    }
                    // Thinking has no user-side representation.
                    _ => {}
                }
            }
            if blocks.is_empty() {
                return ClaudeContent::Text(msg.text());
            }
        }
    }
    ClaudeContent::Blocks(blocks)
}

fn build_assistant_content(msg: &Message) -> ClaudeContent {
    // The plain-text fast path keeps the legacy request shape for the
    // common case of a text-only turn without tool calls.
    if msg.tool_calls.is_none()
        && let MessageContent::Text(text) = &msg.content
    {
        return ClaudeContent::Text(text.clone());
    }

    let mut blocks: Vec<ClaudeContentBlock> = Vec::new();
    match &msg.content {
        MessageContent::Text(text) => {
            if !text.is_empty() {
                blocks.push(ClaudeContentBlock::Text {
                    text: text.clone(),
                    cache_control: None,
                });
            }
        }
        MessageContent::Blocks(content_blocks) => {
            // Replay blocks in provider order: Claude requires the signed
            // thinking / redacted_thinking blocks of the previous assistant
            // turn to come back verbatim (and before text/tool_use) when
            // extended thinking is combined with tool use.
            for block in content_blocks {
                match block {
                    ContentBlock::Text { text } if !text.is_empty() => {
                        blocks.push(ClaudeContentBlock::Text {
                            text: text.clone(),
                            cache_control: None,
                        });
                    }
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                        redacted,
                    } => {
                        if *redacted {
                            blocks.push(ClaudeContentBlock::RedactedThinking {
                                data: thinking.clone(),
                            });
                        } else if let Some(signature) = signature {
                            blocks.push(ClaudeContentBlock::Thinking {
                                thinking: thinking.clone(),
                                signature: signature.clone(),
                            });
                        }
                        // Unsigned thinking (another provider's trace or a
                        // legacy top-level thinking field) cannot pass
                        // Claude's signature verification; skip it.
                    }
                    // Other block kinds (e.g. images) have no assistant-side
                    // representation in the Claude request format.
                    _ => {}
                }
            }
        }
    }
    if let Some(tool_calls) = &msg.tool_calls {
        for call in tool_calls.iter() {
            let id = call
                .function
                .id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            blocks.push(ClaudeContentBlock::ToolUse {
                id,
                name: call.function.name.clone(),
                input: call.function.parameters.clone(),
            });
        }
    }
    if blocks.is_empty() {
        // Nothing replayable (e.g. only unsigned thinking): fall back to
        // the flattened text so the turn is still represented.
        return ClaudeContent::Text(msg.text());
    }
    ClaudeContent::Blocks(blocks)
}

/// Remove thinking / redacted_thinking blocks from a built request's
/// messages.
///
/// Applied when the outgoing request does not enable extended thinking:
/// Anthropic rejects thinking blocks in input unless thinking is on, so a
/// history recorded while thinking was enabled must degrade to its text
/// form once the option is removed. (Signatures are also model-bound, so
/// they could not be validated across such a config change anyway.)
pub(crate) fn strip_thinking_blocks(messages: &mut [ClaudeMessage]) {
    for msg in messages {
        let ClaudeContent::Blocks(blocks) = &mut msg.content else {
            continue;
        };
        blocks.retain(|b| {
            !matches!(
                b,
                ClaudeContentBlock::Thinking { .. } | ClaudeContentBlock::RedactedThinking { .. }
            )
        });
        if blocks.is_empty() {
            // Same shape a thinking-only turn produced before content
            // blocks existed: empty text content.
            msg.content = ClaudeContent::Text(String::new());
        }
    }
}

/// Parse a data URI (e.g., `data:image/png;base64,<data>`) into (media_type, data).
/// Only reachable from the `image` feature's attachment path in non-test builds.
#[cfg_attr(not(feature = "image"), allow(dead_code))]
pub(crate) fn parse_base64_image(data_uri: &str) -> Option<(String, String)> {
    let stripped = data_uri.strip_prefix("data:")?;
    let (header, data) = stripped.split_once(",")?;
    let media_type = header.strip_suffix(";base64")?.to_string();
    Some((media_type, data.to_string()))
}

/// Convert a Claude API response to an internal Message.
///
/// Thinking blocks keep their signature and redacted_thinking keeps its
/// encrypted payload (as a redacted Thinking block), in provider order, so
/// the assistant turn can be replayed verbatim on the next request.
pub(crate) fn message_from_claude_response(response: &ClaudeResponse) -> Message {
    let mut blocks: Vec<ContentBlock> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();

    for block in &response.content {
        match block {
            ClaudeResponseBlock::Text { text } => {
                blocks.push(ContentBlock::Text { text: text.clone() });
            }
            ClaudeResponseBlock::ToolUse { id, name, input } => {
                tool_calls.push(ToolCall {
                    function: ToolCallFunction {
                        id: Some(id.clone()),
                        name: name.clone(),
                        parameters: input.clone(),
                        parse_error: None,
                    },
                });
            }
            ClaudeResponseBlock::Thinking {
                thinking,
                signature,
            } => {
                blocks.push(ContentBlock::Thinking {
                    thinking: thinking.clone(),
                    signature: (!signature.is_empty()).then(|| signature.clone()),
                    redacted: false,
                });
            }
            ClaudeResponseBlock::RedactedThinking { data } => {
                blocks.push(ContentBlock::Thinking {
                    thinking: data.clone(),
                    signature: None,
                    redacted: true,
                });
            }
        }
    }

    let mut message = Message::assistant(String::new());
    message.content = crate::content::content_from_blocks(&blocks);
    if !tool_calls.is_empty() {
        message.tool_calls = Some(tool_calls.into());
    }
    message.stop_reason = response.stop_reason.as_deref().map(normalize_stop_reason);
    message.usage = Some(usage_from_claude(&response.usage));

    message
}

/// Convert Claude usage to the framework `Usage`. Claude already reports
/// `input_tokens` exclusive of cache reads/writes, so fields map directly.
pub(crate) fn usage_from_claude(usage: &ClaudeUsage) -> Usage {
    Usage {
        input_tokens: u64::from(usage.input_tokens),
        output_tokens: u64::from(usage.output_tokens),
        cache_read_tokens: usage.cache_read_input_tokens.unwrap_or(0),
        cache_write_tokens: usage.cache_creation_input_tokens.unwrap_or(0),
    }
}

/// Normalize a Claude `stop_reason` to the framework stop_reason vocabulary.
/// Unknown provider values pass through unchanged.
pub(crate) fn normalize_stop_reason(raw: &str) -> String {
    match raw {
        "end_turn" | "stop_sequence" => "stop",
        "tool_use" => "tool_use",
        "max_tokens" => "length",
        other => other,
    }
    .to_string()
}

/// Convert a framework ToolInfo to a Claude Tool definition.
pub(crate) fn tool_info_to_claude_tool(info: tool::ToolInfo) -> ClaudeTool {
    let input_schema = info.parameters;
    ClaudeTool {
        name: info.name,
        description: if info.description.is_empty() {
            None
        } else {
            Some(info.description)
        },
        input_schema,
        cache_control: None,
    }
}

// ============================================================================
// Prompt caching
// ============================================================================

/// Attach `cache_control` markers to a built request: system tail, last tool
/// definition, and the last content block of the last user message.
pub(crate) fn apply_cache_control(request: &mut ClaudeRequest, retention: CacheRetention) {
    let Some(marker) = cache_marker(retention) else {
        return;
    };

    // Cache writes are billed at 1.25x, so skip single-shot requests (one
    // message, no tools) where a later cache hit can never occur.
    let has_tools = request.tools.as_ref().is_some_and(|t| !t.is_empty());
    if !has_tools && request.messages.len() <= 1 {
        return;
    }

    if let Some(system) = request.system.as_mut() {
        attach_marker_to_content(system, &marker);
    }
    if let Some(tool) = request.tools.as_mut().and_then(|tools| tools.last_mut()) {
        tool.cache_control = Some(marker.clone());
    }
    if let Some(msg) = request.messages.iter_mut().rev().find(|m| m.role == "user") {
        attach_marker_to_content(&mut msg.content, &marker);
    }
}

fn cache_marker(retention: CacheRetention) -> Option<CacheControl> {
    let ttl = match retention {
        CacheRetention::None => return None,
        CacheRetention::Short => None,
        CacheRetention::Long => Some("1h".to_string()),
    };
    Some(CacheControl {
        control_type: "ephemeral".to_string(),
        ttl,
    })
}

fn attach_marker_to_content(content: &mut ClaudeContent, marker: &CacheControl) {
    match content {
        ClaudeContent::Text(text) => {
            // cache_control can only live on a block, so promote the plain
            // string form. Leave empty text alone: the API rejects empty
            // text blocks.
            if text.is_empty() {
                return;
            }
            let text = std::mem::take(text);
            *content = ClaudeContent::Blocks(vec![ClaudeContentBlock::Text {
                text,
                cache_control: Some(marker.clone()),
            }]);
        }
        ClaudeContent::Blocks(blocks) => {
            if let Some(
                ClaudeContentBlock::Text { cache_control, .. }
                | ClaudeContentBlock::Image { cache_control, .. }
                | ClaudeContentBlock::ToolResult { cache_control, .. },
            ) = blocks.last_mut()
            {
                *cache_control = Some(marker.clone());
            }
        }
    }
}

/// Merge user options JSON into a request. The merged JSON is read back into
/// [`ClaudeRequest`], so only the keys that struct models reach the API.
pub(crate) fn merge_options(
    request: &mut ClaudeRequest,
    config_options: &ValueMap<String, Value>,
) -> Result<()> {
    if config_options.is_empty() {
        return Ok(());
    }
    let options_json = serde_json::to_value(config_options)
        .map_err(|e| Error::InvalidValue(format!("Invalid JSON in options: {}", e)))?;
    let mut request_json = serde_json::to_value(&*request)
        .map_err(|e| Error::InvalidValue(format!("Serialization error: {}", e)))?;
    if let (Some(request_obj), Some(options_obj)) =
        (request_json.as_object_mut(), options_json.as_object())
    {
        for (key, value) in options_obj {
            request_obj.insert(key.clone(), value.clone());
        }
    }
    *request = serde_json::from_value(request_json)
        .map_err(|e| Error::InvalidValue(format!("Deserialization error: {}", e)))?;
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use im::vector;

    #[test]
    fn test_messages_to_claude_system_separation() {
        let messages = vector![
            Value::from(Message::system("You are helpful.".to_string())),
            Value::from(Message::user("Hello".to_string())),
        ];

        let (system, msgs) = messages_to_claude(&messages);
        assert_eq!(system, Some("You are helpful.".to_string()));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, "user");
    }

    #[test]
    fn test_messages_to_claude_multiple_system() {
        let messages = vector![
            Value::from(Message::system("System 1".to_string())),
            Value::from(Message::system("System 2".to_string())),
            Value::from(Message::user("Hello".to_string())),
        ];

        let (system, msgs) = messages_to_claude(&messages);
        assert_eq!(system, Some("System 1\n\nSystem 2".to_string()));
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn test_messages_to_claude_no_system() {
        let messages = vector![Value::from(Message::user("Hello".to_string())),];

        let (system, msgs) = messages_to_claude(&messages);
        assert!(system.is_none());
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn test_messages_to_claude_tool_result() {
        let mut tool_msg = Message::tool("my_tool".to_string(), r#"{"result": "ok"}"#.to_string());
        tool_msg.id = Some("toolu_123".to_string());

        let messages = vector![Value::from(tool_msg),];

        let (_, msgs) = messages_to_claude(&messages);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, "user");
        if let ClaudeContent::Blocks(blocks) = &msgs[0].content {
            assert_eq!(blocks.len(), 1);
            if let ClaudeContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } = &blocks[0]
            {
                assert_eq!(tool_use_id, "toolu_123");
                assert!(
                    matches!(content, ClaudeToolResultContent::Text(s) if s == r#"{"result": "ok"}"#)
                );
                assert_eq!(is_error, &None);
            } else {
                panic!("Expected ToolResult block");
            }
        } else {
            panic!("Expected Blocks content");
        }
    }

    #[test]
    fn test_messages_to_claude_tool_result_no_id() {
        let tool_msg = Message::tool("my_tool".to_string(), "result".to_string());

        let messages = vector![Value::from(tool_msg),];

        let (_, msgs) = messages_to_claude(&messages);
        if let ClaudeContent::Blocks(blocks) = &msgs[0].content {
            if let ClaudeContentBlock::ToolResult { tool_use_id, .. } = &blocks[0] {
                // Should have generated a UUID
                assert!(!tool_use_id.is_empty());
            } else {
                panic!("Expected ToolResult block");
            }
        } else {
            panic!("Expected Blocks content");
        }
    }

    #[test]
    fn test_messages_to_claude_tool_result_block_content() {
        let mut tool_msg = Message::tool_with_content(
            "my_tool".to_string(),
            MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: "caption".to_string(),
                },
                ContentBlock::Image {
                    data: "iVBORw0KGgo=".to_string(),
                    mime_type: "image/png".to_string(),
                },
            ]),
        );
        tool_msg.id = Some("toolu_img".to_string());

        let messages = vector![Value::from(tool_msg)];
        let (_, msgs) = messages_to_claude(&messages);

        let json = serde_json::to_value(&msgs[0]).unwrap();
        assert_eq!(
            json["content"][0]["content"],
            serde_json::json!([
                {"type": "text", "text": "caption"},
                {"type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
            ]),
            "json was: {json}"
        );
    }

    #[test]
    fn test_messages_to_claude_tool_result_text_stays_string() {
        let mut tool_msg = Message::tool("my_tool".to_string(), "plain result".to_string());
        tool_msg.id = Some("toolu_txt".to_string());

        let messages = vector![Value::from(tool_msg)];
        let (_, msgs) = messages_to_claude(&messages);

        // Lock the wire format: text-only results keep the plain-string form.
        let json = serde_json::to_value(&msgs[0]).unwrap();
        assert_eq!(json["content"][0]["content"], "plain result");
    }

    #[test]
    fn test_messages_to_claude_tool_result_is_error_serializes() {
        let mut tool_msg = Message::tool("my_tool".to_string(), "boom".to_string());
        tool_msg.id = Some("toolu_err".to_string());
        tool_msg.is_error = Some(true);

        let messages = vector![Value::from(tool_msg)];
        let (_, msgs) = messages_to_claude(&messages);

        let json = serde_json::to_string(&msgs[0]).unwrap();
        assert!(json.contains(r#""is_error":true"#), "json was: {json}");
    }

    #[test]
    fn test_messages_to_claude_tool_result_no_error_omits_key() {
        let mut tool_msg = Message::tool("my_tool".to_string(), "ok".to_string());
        tool_msg.id = Some("toolu_ok".to_string());

        let messages = vector![Value::from(tool_msg)];
        let (_, msgs) = messages_to_claude(&messages);

        let json = serde_json::to_string(&msgs[0]).unwrap();
        assert!(!json.contains("is_error"), "json was: {json}");
    }

    #[test]
    fn test_messages_to_claude_assistant_with_tool_calls() {
        let mut assistant_msg = Message::assistant("Let me check.".to_string());
        assistant_msg.tool_calls = Some(
            vec![ToolCall {
                function: ToolCallFunction {
                    id: Some("toolu_abc".to_string()),
                    name: "get_weather".to_string(),
                    parameters: serde_json::json!({"location": "Tokyo"}),
                    parse_error: None,
                },
            }]
            .into(),
        );

        let messages = vector![Value::from(assistant_msg),];

        let (_, msgs) = messages_to_claude(&messages);
        assert_eq!(msgs[0].role, "assistant");
        if let ClaudeContent::Blocks(blocks) = &msgs[0].content {
            assert_eq!(blocks.len(), 2);
            assert!(
                matches!(&blocks[0], ClaudeContentBlock::Text { text, .. } if text == "Let me check.")
            );
            assert!(
                matches!(&blocks[1], ClaudeContentBlock::ToolUse { id, name, .. } if id == "toolu_abc" && name == "get_weather")
            );
        } else {
            panic!("Expected Blocks content");
        }
    }

    #[test]
    fn test_message_from_claude_response_text() {
        let response = ClaudeResponse {
            id: "msg_123".to_string(),
            content: vec![ClaudeResponseBlock::Text {
                text: "Hello!".to_string(),
            }],
            stop_reason: Some("end_turn".to_string()),
            usage: ClaudeUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let msg = message_from_claude_response(&response);
        assert_eq!(msg.text(), "Hello!");
        // Text-only responses keep the legacy plain-text content form.
        assert!(matches!(&msg.content, MessageContent::Text(_)));
        assert!(msg.tool_calls.is_none());
        assert!(msg.thinking().is_none());
        assert_eq!(msg.stop_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn test_message_from_claude_response_tool_use() {
        let response = ClaudeResponse {
            id: "msg_123".to_string(),
            content: vec![
                ClaudeResponseBlock::Text {
                    text: "I'll check the weather.".to_string(),
                },
                ClaudeResponseBlock::ToolUse {
                    id: "toolu_abc".to_string(),
                    name: "get_weather".to_string(),
                    input: serde_json::json!({"location": "Tokyo"}),
                },
            ],
            stop_reason: Some("tool_use".to_string()),
            usage: ClaudeUsage {
                input_tokens: 20,
                output_tokens: 15,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let msg = message_from_claude_response(&response);
        assert_eq!(msg.text(), "I'll check the weather.");
        let tool_calls = msg.tool_calls.unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].function.name, "get_weather");
        assert_eq!(tool_calls[0].function.id, Some("toolu_abc".to_string()));
        assert_eq!(msg.stop_reason.as_deref(), Some("tool_use"));
    }

    #[test]
    fn test_message_from_claude_response_max_tokens() {
        let response = ClaudeResponse {
            id: "msg_123".to_string(),
            content: vec![ClaudeResponseBlock::Text {
                text: "Truncated...".to_string(),
            }],
            stop_reason: Some("max_tokens".to_string()),
            usage: ClaudeUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let msg = message_from_claude_response(&response);
        assert_eq!(msg.stop_reason.as_deref(), Some("length"));
    }

    #[test]
    fn test_message_from_claude_response_populates_usage() {
        let response = ClaudeResponse {
            id: "msg_123".to_string(),
            content: vec![ClaudeResponseBlock::Text {
                text: "Hi".to_string(),
            }],
            stop_reason: Some("end_turn".to_string()),
            usage: ClaudeUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: Some(3),
                cache_read_input_tokens: Some(7),
            },
        };

        let msg = message_from_claude_response(&response);
        assert_eq!(
            msg.usage,
            Some(Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 7,
                cache_write_tokens: 3,
            })
        );
    }

    #[test]
    fn test_serde_usage_with_cache_fields() {
        let json = r#"{
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_creation_input_tokens": 3,
            "cache_read_input_tokens": 7
        }"#;
        let usage: ClaudeUsage = serde_json::from_str(json).unwrap();
        assert_eq!(
            usage_from_claude(&usage),
            Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 7,
                cache_write_tokens: 3,
            }
        );
    }

    #[test]
    fn test_serde_message_delta_usage_output_only() {
        // Real message_delta events may report only cumulative output_tokens.
        let json =
            r#"{"type":"message_delta","delta":{"stop_reason":null},"usage":{"output_tokens":42}}"#;
        let event: ClaudeStreamEvent = serde_json::from_str(json).unwrap();
        let ClaudeStreamEvent::MessageDelta { usage, .. } = event else {
            panic!("Expected MessageDelta event");
        };
        let usage = usage.unwrap();
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.output_tokens, 42);
        assert_eq!(usage.cache_creation_input_tokens, None);
        assert_eq!(usage.cache_read_input_tokens, None);
    }

    #[test]
    fn test_serde_message_start_carries_usage() {
        let json = r#"{"type":"message_start","message":{"id":"msg_1","role":"assistant","usage":{"input_tokens":25,"output_tokens":1,"cache_read_input_tokens":100}}}"#;
        let event: ClaudeStreamEvent = serde_json::from_str(json).unwrap();
        let ClaudeStreamEvent::MessageStart { message } = event else {
            panic!("Expected MessageStart event");
        };
        let usage = message.usage.unwrap();
        assert_eq!(usage.input_tokens, 25);
        assert_eq!(usage.cache_read_input_tokens, Some(100));
    }

    #[test]
    fn test_normalize_stop_reason() {
        assert_eq!(normalize_stop_reason("end_turn"), "stop");
        assert_eq!(normalize_stop_reason("stop_sequence"), "stop");
        assert_eq!(normalize_stop_reason("tool_use"), "tool_use");
        assert_eq!(normalize_stop_reason("max_tokens"), "length");
        // Unknown provider values pass through unchanged
        assert_eq!(normalize_stop_reason("pause_turn"), "pause_turn");
    }

    #[test]
    fn test_message_from_claude_response_thinking() {
        let response = ClaudeResponse {
            id: "msg_123".to_string(),
            content: vec![
                ClaudeResponseBlock::Thinking {
                    thinking: "Let me think...".to_string(),
                    signature: "sig123".to_string(),
                },
                ClaudeResponseBlock::Text {
                    text: "The answer is 42.".to_string(),
                },
            ],
            stop_reason: Some("end_turn".to_string()),
            usage: ClaudeUsage {
                input_tokens: 30,
                output_tokens: 20,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let msg = message_from_claude_response(&response);
        assert_eq!(msg.text(), "The answer is 42.");
        assert_eq!(msg.thinking(), Some("Let me think...".to_string()));
        // The signature must be preserved for replay, in provider order.
        assert_eq!(
            msg.content,
            MessageContent::Blocks(vec![
                ContentBlock::Thinking {
                    thinking: "Let me think...".to_string(),
                    signature: Some("sig123".to_string()),
                    redacted: false,
                },
                ContentBlock::Text {
                    text: "The answer is 42.".to_string(),
                },
            ])
        );
    }

    #[test]
    fn test_message_from_claude_response_redacted_thinking() {
        let response = ClaudeResponse {
            id: "msg_123".to_string(),
            content: vec![
                ClaudeResponseBlock::RedactedThinking {
                    data: "encrypted_data".to_string(),
                },
                ClaudeResponseBlock::Text {
                    text: "Result.".to_string(),
                },
            ],
            stop_reason: Some("end_turn".to_string()),
            usage: ClaudeUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let msg = message_from_claude_response(&response);
        assert_eq!(msg.text(), "Result.");
        // The encrypted payload is preserved verbatim as a redacted block.
        assert_eq!(
            msg.content,
            MessageContent::Blocks(vec![
                ContentBlock::Thinking {
                    thinking: "encrypted_data".to_string(),
                    signature: None,
                    redacted: true,
                },
                ContentBlock::Text {
                    text: "Result.".to_string(),
                },
            ])
        );
        // The accessor must not leak the ciphertext to consumers.
        assert_eq!(msg.thinking().as_deref(), Some("[redacted]"));
    }

    #[test]
    fn test_build_assistant_content_replays_thinking_blocks() {
        // Full round trip of the extended thinking + tool use continuation:
        // response → Message → serde (history persistence) → request.
        let response = ClaudeResponse {
            id: "msg_123".to_string(),
            content: vec![
                ClaudeResponseBlock::Thinking {
                    thinking: "Let me think...".to_string(),
                    signature: "sig123".to_string(),
                },
                ClaudeResponseBlock::RedactedThinking {
                    data: "encrypted_data".to_string(),
                },
                ClaudeResponseBlock::Text {
                    text: "Checking.".to_string(),
                },
                ClaudeResponseBlock::ToolUse {
                    id: "toolu_abc".to_string(),
                    name: "get_weather".to_string(),
                    input: serde_json::json!({"location": "Tokyo"}),
                },
            ],
            stop_reason: Some("tool_use".to_string()),
            usage: ClaudeUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let msg = message_from_claude_response(&response);
        let json = serde_json::to_value(&msg).unwrap();
        let msg: Message = serde_json::from_value(json).unwrap();

        let content = build_assistant_content(&msg);
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {"type": "thinking", "thinking": "Let me think...", "signature": "sig123"},
                {"type": "redacted_thinking", "data": "encrypted_data"},
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "toolu_abc", "name": "get_weather",
                 "input": {"location": "Tokyo"}},
            ])
        );
    }

    #[test]
    fn test_build_assistant_content_skips_unsigned_thinking() {
        // Legacy top-level thinking (or another provider's trace) has no
        // signature and must not be replayed as a thinking block.
        let json = serde_json::json!({
            "role": "assistant",
            "content": "Answer.",
            "thinking": "old trace",
        });
        let msg: Message = serde_json::from_value(json).unwrap();

        let content = build_assistant_content(&msg);
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(
            json,
            serde_json::json!([{"type": "text", "text": "Answer."}])
        );
    }

    #[test]
    fn test_build_user_content_image_blocks_in_order() {
        let mut msg = Message::user(String::new());
        msg.content = modular_agent_core::MessageContent::Blocks(vec![
            ContentBlock::Image {
                data: "iVBORw0KGgo=".to_string(),
                mime_type: "image/png".to_string(),
            },
            ContentBlock::Text {
                text: "what is this?".to_string(),
            },
        ]);

        let content = build_user_content(&msg);
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {"type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
                {"type": "text", "text": "what is this?"},
            ])
        );
    }

    #[test]
    fn test_strip_thinking_blocks_degrades_to_replayable_content() {
        // A history recorded with thinking enabled must still be sendable
        // after the option is removed: the API rejects thinking blocks in
        // input when thinking is off.
        let mut messages = vec![ClaudeMessage {
            role: "assistant".to_string(),
            content: ClaudeContent::Blocks(vec![
                ClaudeContentBlock::Thinking {
                    thinking: "Let me think...".to_string(),
                    signature: "sig123".to_string(),
                },
                ClaudeContentBlock::RedactedThinking {
                    data: "encrypted_data".to_string(),
                },
                ClaudeContentBlock::Text {
                    text: "Checking.".to_string(),
                    cache_control: None,
                },
                ClaudeContentBlock::ToolUse {
                    id: "toolu_abc".to_string(),
                    name: "get_weather".to_string(),
                    input: serde_json::json!({}),
                },
            ]),
        }];

        strip_thinking_blocks(&mut messages);
        let json = serde_json::to_value(&messages[0].content).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "toolu_abc", "name": "get_weather", "input": {}},
            ])
        );
    }

    #[test]
    fn test_strip_thinking_blocks_thinking_only_becomes_empty_text() {
        let mut messages = vec![ClaudeMessage {
            role: "assistant".to_string(),
            content: ClaudeContent::Blocks(vec![ClaudeContentBlock::Thinking {
                thinking: "only thinking".to_string(),
                signature: "sig".to_string(),
            }]),
        }];

        strip_thinking_blocks(&mut messages);
        // Same shape a thinking-only turn produced before content blocks
        // existed.
        assert!(matches!(
            &messages[0].content,
            ClaudeContent::Text(text) if text.is_empty()
        ));
    }

    #[test]
    fn test_tool_info_to_claude_tool() {
        let info = tool::ToolInfo::new(
            "get_weather",
            "Get current weather",
            Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "location": { "type": "string" }
                },
                "required": ["location"]
            })),
        );

        let tool = tool_info_to_claude_tool(info);
        assert_eq!(tool.name, "get_weather");
        assert_eq!(tool.description, Some("Get current weather".to_string()));
        assert_eq!(tool.input_schema["type"], serde_json::json!("object"));
    }

    #[test]
    fn test_tool_info_to_claude_tool_no_params() {
        let info = tool::ToolInfo::new("list_items", "", None);

        let tool = tool_info_to_claude_tool(info);
        assert_eq!(tool.name, "list_items");
        assert!(tool.description.is_none());
        assert_eq!(
            tool.input_schema,
            serde_json::json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn test_parse_base64_image_png() {
        let uri = "data:image/png;base64,iVBORw0KGgo=";
        let (media_type, data) = parse_base64_image(uri).unwrap();
        assert_eq!(media_type, "image/png");
        assert_eq!(data, "iVBORw0KGgo=");
    }

    #[test]
    fn test_parse_base64_image_jpeg() {
        let uri = "data:image/jpeg;base64,/9j/4AAQ";
        let (media_type, data) = parse_base64_image(uri).unwrap();
        assert_eq!(media_type, "image/jpeg");
        assert_eq!(data, "/9j/4AAQ");
    }

    #[test]
    fn test_parse_base64_image_gif() {
        let uri = "data:image/gif;base64,R0lGODlh";
        let (media_type, data) = parse_base64_image(uri).unwrap();
        assert_eq!(media_type, "image/gif");
        assert_eq!(data, "R0lGODlh");
    }

    #[test]
    fn test_parse_base64_image_webp() {
        let uri = "data:image/webp;base64,UklGR";
        let (media_type, data) = parse_base64_image(uri).unwrap();
        assert_eq!(media_type, "image/webp");
        assert_eq!(data, "UklGR");
    }

    #[test]
    fn test_parse_base64_image_invalid() {
        assert!(parse_base64_image("not-a-data-uri").is_none());
        assert!(parse_base64_image("data:image/png,nobase64").is_none());
    }

    #[test]
    fn test_serde_roundtrip_request() {
        let request = ClaudeRequest {
            model: "claude-sonnet-4-5-20250514".to_string(),
            max_tokens: 1024,
            messages: vec![ClaudeMessage {
                role: "user".to_string(),
                content: ClaudeContent::Text("Hello".to_string()),
            }],
            system: Some(ClaudeContent::Text("Be helpful.".to_string())),
            stream: None,
            tools: None,
            thinking: None,
            output_config: None,
            temperature: None,
            top_p: None,
        };

        let json = serde_json::to_string(&request).unwrap();
        let parsed: ClaudeRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.model, "claude-sonnet-4-5-20250514");
        assert_eq!(parsed.max_tokens, 1024);
        assert!(matches!(&parsed.system, Some(ClaudeContent::Text(text)) if text == "Be helpful."));
    }

    #[test]
    fn test_merge_options_passes_structured_output_format() {
        let mut request = ClaudeRequest {
            model: "claude-sonnet-4-5-20250514".to_string(),
            max_tokens: 1024,
            messages: vec![],
            system: None,
            stream: None,
            tools: None,
            thinking: None,
            output_config: None,
            temperature: None,
            top_p: None,
        };
        let output_config = serde_json::json!({
            "format": {
                "type": "json_schema",
                "schema": {
                    "type": "object",
                    "properties": { "answer": { "type": "string" } },
                    "required": ["answer"],
                    "additionalProperties": false
                }
            }
        });
        let mut options: ValueMap<String, Value> = ValueMap::new();
        options.insert(
            "output_config".into(),
            Value::from_json(output_config.clone()).unwrap(),
        );
        merge_options(&mut request, &options).unwrap();

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["output_config"], output_config);
    }

    #[test]
    fn test_serde_request_skips_none() {
        let request = ClaudeRequest {
            model: "claude-sonnet-4-5-20250514".to_string(),
            max_tokens: 1024,
            messages: vec![],
            system: None,
            stream: None,
            tools: None,
            thinking: None,
            output_config: None,
            temperature: None,
            top_p: None,
        };

        let json = serde_json::to_value(&request).unwrap();
        assert!(!json.as_object().unwrap().contains_key("system"));
        assert!(!json.as_object().unwrap().contains_key("stream"));
        assert!(!json.as_object().unwrap().contains_key("tools"));
        assert!(!json.as_object().unwrap().contains_key("thinking"));
        assert!(!json.as_object().unwrap().contains_key("output_config"));
        assert!(!json.as_object().unwrap().contains_key("temperature"));
        assert!(!json.as_object().unwrap().contains_key("top_p"));
    }

    #[test]
    fn test_serde_response_parse() {
        let json = r#"{
            "id": "msg_123",
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "Hello!"},
                {"type": "tool_use", "id": "toolu_1", "name": "calc", "input": {"x": 1}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 20}
        }"#;

        let response: ClaudeResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.id, "msg_123");
        assert_eq!(response.content.len(), 2);
        assert!(
            matches!(&response.content[0], ClaudeResponseBlock::Text { text } if text == "Hello!")
        );
        assert!(
            matches!(&response.content[1], ClaudeResponseBlock::ToolUse { name, .. } if name == "calc")
        );
    }

    #[test]
    fn test_serde_stream_event_text_delta() {
        let json = r#"{"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}"#;
        let event: ClaudeStreamEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(
            event,
            ClaudeStreamEvent::ContentBlockDelta {
                index: 0,
                delta: ClaudeDelta::TextDelta { .. }
            }
        ));
    }

    #[test]
    fn test_serde_stream_event_thinking_delta() {
        let json = r#"{"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hmm..."}}"#;
        let event: ClaudeStreamEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(
            event,
            ClaudeStreamEvent::ContentBlockDelta {
                delta: ClaudeDelta::ThinkingDelta { .. },
                ..
            }
        ));
    }

    #[test]
    fn test_serde_stream_event_input_json_delta() {
        let json = r#"{"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"loc"}}"#;
        let event: ClaudeStreamEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(
            event,
            ClaudeStreamEvent::ContentBlockDelta {
                index: 1,
                delta: ClaudeDelta::InputJsonDelta { .. }
            }
        ));
    }

    #[test]
    fn test_serde_stream_event_content_block_start() {
        let json = r#"{"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}"#;
        let event: ClaudeStreamEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(
            event,
            ClaudeStreamEvent::ContentBlockStart { index: 0, .. }
        ));
    }

    #[test]
    fn test_serde_stream_event_error() {
        let json = r#"{"type": "error", "error": {"type": "overloaded_error", "message": "Server overloaded"}}"#;
        let event: ClaudeStreamEvent = serde_json::from_str(json).unwrap();
        if let ClaudeStreamEvent::Error { error } = event {
            assert_eq!(error.message, "Server overloaded");
        } else {
            panic!("Expected Error event");
        }
    }

    #[tokio::test]
    async fn test_get_client_is_shared() {
        let config = crate::models_config::test_support::config_from_json(
            r#"{ "providers": { "claude-shared-client-test": {
                "baseUrl": "http://localhost:1", "api": "anthropic-messages"
            } } }"#,
        );
        let provider = config.provider("claude-shared-client-test").unwrap();
        let ma = ModularAgent::new();

        // No module owns its client, so a module created later gets the one
        // an earlier module made.
        let first = get_client(&ma, provider).await.unwrap();
        let second = get_client(&ma, provider).await.unwrap();
        assert!(std::ptr::eq(&*first, &*second));
    }

    #[test]
    fn test_map_http_error() {
        assert!(matches!(
            map_http_error(401, "Unauthorized", None),
            Error::InvalidConfig(_)
        ));
        assert!(matches!(
            map_http_error(400, "Bad request", None),
            Error::InvalidValue(_)
        ));
        assert!(matches!(
            map_http_error(418, "I'm a teapot", None),
            Error::IoError(_)
        ));
    }

    #[test]
    fn test_map_http_error_rate_limited() {
        let err = map_http_error(429, "Rate limited", None);
        assert!(matches!(
            err,
            Error::RateLimited {
                retry_after: None,
                ..
            }
        ));

        let retry_after = Some(std::time::Duration::from_secs(10));
        let err = map_http_error(429, "Rate limited", retry_after);
        assert!(
            matches!(err, Error::RateLimited { retry_after: Some(d), .. } if d.as_secs() == 10)
        );
    }

    #[test]
    fn test_map_http_error_quota_exhausted_not_retryable() {
        let err = map_http_error(
            429,
            "You exceeded your current quota, please check your plan and billing details.",
            None,
        );
        assert!(matches!(err, Error::InvalidConfig(_)));
        assert!(!err.is_retryable());
    }

    #[test]
    fn test_map_http_error_overloaded() {
        assert!(matches!(
            map_http_error(529, "Overloaded", None),
            Error::Overloaded(_)
        ));
        assert!(matches!(
            map_http_error(500, "Server error", None),
            Error::Overloaded(_)
        ));
        let err = map_http_error(529, "Overloaded", None);
        if let Error::Overloaded(msg) = err {
            assert!(msg.contains("529"), "msg was: {msg}");
            assert!(msg.contains("Claude"), "msg was: {msg}");
        } else {
            panic!("Expected Overloaded");
        }
    }

    #[test]
    fn test_map_http_error_context_overflow() {
        assert!(matches!(
            map_http_error(
                400,
                "prompt is too long: 250000 tokens > 200000 maximum",
                None
            ),
            Error::ContextOverflow(_)
        ));
        assert!(matches!(
            map_http_error(400, r#"{"error":{"type":"request_too_large"}}"#, None),
            Error::ContextOverflow(_)
        ));
        // 413 is overflow by status alone
        assert!(matches!(
            map_http_error(413, "Payload Too Large", None),
            Error::ContextOverflow(_)
        ));
    }

    fn cache_test_request(
        system: Option<&str>,
        tools: Option<Vec<ClaudeTool>>,
        messages: Vec<ClaudeMessage>,
    ) -> ClaudeRequest {
        ClaudeRequest {
            model: "claude-sonnet-4-5-20250514".to_string(),
            max_tokens: 1024,
            messages,
            system: system.map(|s| ClaudeContent::Text(s.to_string())),
            stream: None,
            tools,
            thinking: None,
            output_config: None,
            temperature: None,
            top_p: None,
        }
    }

    fn user_text(text: &str) -> ClaudeMessage {
        ClaudeMessage {
            role: "user".to_string(),
            content: ClaudeContent::Text(text.to_string()),
        }
    }

    fn assistant_text(text: &str) -> ClaudeMessage {
        ClaudeMessage {
            role: "assistant".to_string(),
            content: ClaudeContent::Text(text.to_string()),
        }
    }

    fn test_tool(name: &str) -> ClaudeTool {
        ClaudeTool {
            name: name.to_string(),
            description: None,
            input_schema: serde_json::json!({"type": "object"}),
            cache_control: None,
        }
    }

    #[test]
    fn test_apply_cache_control_short_marker_placement() {
        let mut request = cache_test_request(
            Some("Be helpful."),
            Some(vec![test_tool("tool_a"), test_tool("tool_b")]),
            vec![user_text("first"), assistant_text("hi"), user_text("last")],
        );

        apply_cache_control(&mut request, CacheRetention::Short);
        let json = serde_json::to_value(&request).unwrap();

        assert_eq!(
            json["system"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
        assert!(json["tools"][0].get("cache_control").is_none());
        assert_eq!(
            json["tools"][1]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
        // Only the last user message is promoted to blocks and marked
        assert_eq!(json["messages"][0]["content"], serde_json::json!("first"));
        assert_eq!(
            json["messages"][2]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn test_apply_cache_control_long_ttl() {
        let mut request = cache_test_request(
            Some("Be helpful."),
            Some(vec![test_tool("tool_a")]),
            vec![user_text("hello")],
        );

        apply_cache_control(&mut request, CacheRetention::Long);
        let json = serde_json::to_value(&request).unwrap();

        let expected = serde_json::json!({"type": "ephemeral", "ttl": "1h"});
        assert_eq!(json["system"][0]["cache_control"], expected);
        assert_eq!(json["tools"][0]["cache_control"], expected);
        assert_eq!(json["messages"][0]["content"][0]["cache_control"], expected);
    }

    #[test]
    fn test_apply_cache_control_none_no_markers() {
        let mut request = cache_test_request(
            Some("Be helpful."),
            Some(vec![test_tool("tool_a")]),
            vec![user_text("first"), assistant_text("hi"), user_text("last")],
        );

        apply_cache_control(&mut request, CacheRetention::None);
        let json = serde_json::to_string(&request).unwrap();

        assert!(!json.contains("cache_control"), "json was: {json}");
        // system stays in the plain string form when no marker is attached
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["system"], serde_json::json!("Be helpful."));
    }

    #[test]
    fn test_apply_cache_control_single_shot_guard() {
        let mut request = cache_test_request(Some("Be helpful."), None, vec![user_text("hello")]);

        apply_cache_control(&mut request, CacheRetention::Short);
        let json = serde_json::to_string(&request).unwrap();

        assert!(!json.contains("cache_control"), "json was: {json}");
    }

    #[test]
    fn test_apply_cache_control_tools_override_guard() {
        let mut request = cache_test_request(
            None,
            Some(vec![test_tool("tool_a")]),
            vec![user_text("hello")],
        );

        apply_cache_control(&mut request, CacheRetention::Short);
        let json = serde_json::to_value(&request).unwrap();

        assert_eq!(
            json["tools"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
        assert_eq!(
            json["messages"][0]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn test_apply_cache_control_multi_turn_without_tools() {
        let mut request = cache_test_request(
            None,
            None,
            vec![user_text("first"), assistant_text("hi"), user_text("last")],
        );

        apply_cache_control(&mut request, CacheRetention::Short);
        let json = serde_json::to_value(&request).unwrap();

        assert_eq!(
            json["messages"][2]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn test_apply_cache_control_converts_final_user_text_to_blocks() {
        let mut request = cache_test_request(
            None,
            None,
            vec![user_text("first"), assistant_text("hi"), user_text("last")],
        );

        apply_cache_control(&mut request, CacheRetention::Short);

        if let ClaudeContent::Blocks(blocks) = &request.messages[2].content {
            assert_eq!(blocks.len(), 1);
            assert!(matches!(
                &blocks[0],
                ClaudeContentBlock::Text { text, cache_control: Some(_) } if text == "last"
            ));
        } else {
            panic!("Expected final user message to be converted to Blocks");
        }
        // Earlier user message keeps the plain string form
        assert!(matches!(
            &request.messages[0].content,
            ClaudeContent::Text(text) if text == "first"
        ));
    }

    #[test]
    fn test_apply_cache_control_marks_tool_result_tail() {
        let tool_result = ClaudeMessage {
            role: "user".to_string(),
            content: ClaudeContent::Blocks(vec![ClaudeContentBlock::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: ClaudeToolResultContent::Text("ok".to_string()),
                is_error: None,
                cache_control: None,
            }]),
        };
        let mut request = cache_test_request(
            None,
            None,
            vec![user_text("hello"), assistant_text("calling"), tool_result],
        );

        apply_cache_control(&mut request, CacheRetention::Short);
        let json = serde_json::to_value(&request).unwrap();

        assert_eq!(
            json["messages"][2]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn test_map_http_error_rate_limit_wording_excluded_from_overflow() {
        // A 429 whose body mentions prompt size must stay RateLimited
        assert!(matches!(
            map_http_error(429, "prompt is too long, rate limit", None),
            Error::RateLimited { .. }
        ));
        // A 400 mentioning both overflow and rate limit wording is not overflow
        assert!(matches!(
            map_http_error(400, "prompt is too long; rate_limit_error", None),
            Error::InvalidValue(_)
        ));
    }
}
