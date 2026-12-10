//! OpenAI-compatible Chat Completions endpoint: a patch as the engine behind
//! a chat UI.
//!
//! `POST /v1/chat/completions` sends the request's messages out of the
//! Chat Completions Listener that publishes the requested model, in a flow of
//! its own. Chat Completions Reply returns what it receives in that flow to
//! the request, so the flow is what ties a reply to its request and a patch
//! carries no request id.

use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use modular_agent_core::http::HttpRoutes;
use modular_agent_core::{
    AsModule, CancellationToken, ContentBlock, Error, Message, MessageContent, ModularAgent,
    Module, ModuleContext, ModuleData, ModuleSpec, ModuleStatus, Resource, Result, ToolCall,
    ToolCallFunction, Usage, Value, async_trait, modular_agent,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const CATEGORY: &str = "LLM/Server";

const PORT_MESSAGES: &str = "messages";
const PORT_MESSAGE: &str = "message";

const CONFIG_MODEL: &str = "model";

/// A conversation is sent whole with every request and may hold images, so
/// axum's 2 MiB default is too small.
const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;

/// Replies a request has not written to its client yet. Beyond it the Reply
/// module waits, which paces the modules that feed it.
const REPLY_BUFFER: usize = 32;

// --- What the modules and the routes share ---

#[derive(Clone, PartialEq, Eq, Hash)]
struct ServerKey;

#[derive(Default)]
struct Server {
    /// Published model name → module id of the Listener that serves it.
    models: Mutex<BTreeMap<String, String>>,
    /// Flow id → the request waiting for that flow's reply.
    pending: Mutex<HashMap<usize, PendingReply>>,
}

struct PendingReply {
    model: String,
    tx: mpsc::Sender<Reply>,
}

enum Reply {
    Message(std::sync::Arc<Message>),
    Error(String),
}

async fn server(ma: &ModularAgent) -> Result<Resource<Server>> {
    ma.resource(ServerKey, || async { Ok(Server::default()) })
        .await
}

impl Server {
    fn publish(&self, model: &str, module_id: &str) -> Result<()> {
        if model.is_empty() {
            return Err(Error::InvalidConfig("model is not set".into()));
        }
        let mut models = self.models.lock();
        match models.get(model) {
            Some(owner) if owner != module_id => Err(Error::InvalidConfig(format!(
                "model {model} is already published by another Chat Completions Listener"
            ))),
            _ => {
                models.insert(model.to_string(), module_id.to_string());
                Ok(())
            }
        }
    }

    /// Takes the model off the list and ends the requests waiting on it:
    /// nothing answers them once their Listener is gone.
    fn withdraw(&self, model: &str) {
        self.models.lock().remove(model);
        self.pending.lock().retain(|_, reply| reply.model != model);
    }
}

// --- Modules ---

/// Publishes the patch as a model of the OpenAI-compatible Chat Completions API.
///
/// A chat UI or any OpenAI client that points at this application
/// (`http://<host>:<port>/v1`) finds the model under the name set here and
/// sends its conversation to it. Each request leaves `messages` as an array of
/// messages, ready for `Chat`. Send the response to `Chat Completions Reply`,
/// which returns it to the request.
///
/// The client keeps the conversation and sends all of it with every request,
/// so the patch needs no `Messages` module. Of a request, only `model`,
/// `messages`, `stream` and `stream_options.include_usage` are read; sampling
/// parameters and tools are set on the modules of the patch.
///
/// The endpoint is served while the application's HTTP server is on: `ma serve
/// --listen`, or the MCP server setting of the desktop app. The API key is the
/// server's bearer token.
///
/// A request waits until a reply arrives or its client gives up; when the
/// client disconnects, the flow of the request is cancelled. Connections from
/// `messages` must not lead into a frame that reads a key.
///
/// # Ports
/// - Output `messages`: The messages of one request, as an array
///
/// # Configuration
/// - `model`: Name the patch is published under. Must be unique among the running
///   Chat Completions Listeners
#[modular_agent(
    title = "Chat Completions Listener",
    category = CATEGORY,
    shared,
    outputs = [PORT_MESSAGES],
    string_config(name = CONFIG_MODEL),
)]
struct ChatCompletionsListenerModule {
    data: ModuleData,
    server: Option<Resource<Server>>,
    published: String,
}

#[async_trait]
impl AsModule for ChatCompletionsListenerModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            server: None,
            published: String::new(),
        })
    }

    async fn start(&mut self) -> Result<()> {
        let server = server(self.ma()).await?;
        let model = self.configs()?.get_string_or_default(CONFIG_MODEL);
        server.publish(&model, self.id())?;
        self.published = model;
        self.server = Some(server);
        Ok(())
    }

    fn configs_changed(&mut self) -> Result<()> {
        if *self.status() != ModuleStatus::Start {
            return Ok(());
        }
        let Some(server) = &self.server else {
            return Ok(());
        };
        let model = self.configs()?.get_string_or_default(CONFIG_MODEL);
        if model != self.published {
            // The new name first: when it is refused, the old one stays.
            server.publish(&model, self.id())?;
            server.withdraw(&self.published);
            self.published = model;
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        if let Some(server) = self.server.take() {
            server.withdraw(&self.published);
        }
        Ok(())
    }
}

/// Returns a response to the Chat Completions request it belongs to.
///
/// Connect the `message` output of `Chat` here. Partial messages are streamed
/// to the client as they grow, and the response ends with the first finished
/// assistant message that calls no tool. A message that calls tools keeps the
/// response open, so a tool loop in the patch is answered by the message that
/// follows it.
///
/// Connect the `err` port of `Chat` here as well: an error ends the request with
/// an error response. Without it, a request whose `Chat` fails waits until the
/// client gives up.
///
/// The request is the one whose flow the value arrives in. Values of other flows
/// and values that are neither assistant messages nor errors are ignored.
///
/// # Ports
/// - Input `message`: Assistant message (partial or finished), or an error
#[modular_agent(
    title = "Chat Completions Reply",
    category = CATEGORY,
    inputs = [PORT_MESSAGE],
)]
struct ChatCompletionsReplyModule {
    data: ModuleData,
    server: Option<Resource<Server>>,
}

#[async_trait]
impl AsModule for ChatCompletionsReplyModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            server: None,
        })
    }

    async fn start(&mut self) -> Result<()> {
        self.server = Some(server(self.ma()).await?);
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        self.server = None;
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let reply = match value {
            Value::Message(message) if message.role == "assistant" => Reply::Message(message),
            Value::Error(error) => Reply::Error(error.to_string()),
            _ => return Ok(()),
        };
        let Some(server) = &self.server else {
            return Ok(());
        };
        let tx = server
            .pending
            .lock()
            .get(&ctx.id())
            .map(|reply| reply.tx.clone());
        if let Some(tx) = tx {
            // A closed channel is a request that has ended: nothing to tell.
            let _ = tx.send(reply).await;
        }
        Ok(())
    }
}

// --- Routes ---

modular_agent_core::inventory::submit! {
    HttpRoutes { build: router }
}

#[derive(Clone)]
struct Endpoint {
    ma: ModularAgent,
    /// Cancelled when the host's server is going down.
    shutdown: CancellationToken,
}

fn router(ma: ModularAgent, shutdown: CancellationToken) -> Router {
    Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(Endpoint { ma, shutdown })
}

/// The next reply of a request. A server going down ends the request like an
/// error, so that its open response does not hold the shutdown up.
async fn next_reply(rx: &mut mpsc::Receiver<Reply>, shutdown: &CancellationToken) -> Option<Reply> {
    tokio::select! {
        reply = rx.recv() => reply,
        _ = shutdown.cancelled() => Some(Reply::Error("The server is shutting down".into())),
    }
}

fn error_response(
    status: StatusCode,
    kind: &str,
    code: Option<&str>,
    message: impl Into<String>,
) -> Response {
    (status, Json(error_body(kind, code, message))).into_response()
}

fn error_body(kind: &str, code: Option<&str>, message: impl Into<String>) -> serde_json::Value {
    json!({
        "error": {
            "message": message.into(),
            "type": kind,
            "param": null,
            "code": code,
        }
    })
}

fn bad_request(message: impl Into<String>) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        None,
        message,
    )
}

fn server_error(message: impl Into<String>) -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        None,
        message,
    )
}

async fn list_models(State(endpoint): State<Endpoint>) -> Response {
    let server = match server(&endpoint.ma).await {
        Ok(server) => server,
        Err(e) => return server_error(e.to_string()),
    };
    let data: Vec<serde_json::Value> = server
        .models
        .lock()
        .keys()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": 0,
                "owned_by": "modular-agent",
            })
        })
        .collect();
    Json(json!({ "object": "list", "data": data })).into_response()
}

#[derive(Deserialize)]
struct ChatRequest {
    model: String,
    messages: Vec<serde_json::Value>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    stream_options: Option<StreamOptions>,
}

#[derive(Deserialize)]
struct StreamOptions {
    #[serde(default)]
    include_usage: bool,
}

/// One request's place in `Server::pending`, taken back when the request
/// ends. A request that ends before its reply does — the client went away —
/// cancels its flow.
struct Pending {
    server: Resource<Server>,
    flow: usize,
    cancel: CancellationToken,
    replied: bool,
}

impl Pending {
    /// Ends the request with its flow left to run: it has replied, or has
    /// nothing under way.
    fn finish(mut self) {
        self.replied = true;
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.server.pending.lock().remove(&self.flow);
        if !self.replied {
            self.cancel.cancel();
        }
    }
}

async fn chat_completions(State(endpoint): State<Endpoint>, body: Bytes) -> Response {
    let Endpoint { ma, shutdown } = endpoint;
    let request: ChatRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(e) => return bad_request(format!("Invalid request body: {e}")),
    };
    let messages = match messages_from_request(&request.messages) {
        Ok(messages) => messages,
        Err(e) => return bad_request(e),
    };
    let server = match server(&ma).await {
        Ok(server) => server,
        Err(e) => return server_error(e.to_string()),
    };
    let Some(listener) = server.models.lock().get(&request.model).cloned() else {
        return error_response(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            Some("model_not_found"),
            format!("The model `{}` does not exist", request.model),
        );
    };

    let cancel = CancellationToken::new();
    let ctx = ModuleContext::new().with_cancel_token(cancel.clone());
    let (tx, mut rx) = mpsc::channel(REPLY_BUFFER);
    server.pending.lock().insert(
        ctx.id(),
        PendingReply {
            model: request.model.clone(),
            tx,
        },
    );
    let pending = Pending {
        server,
        flow: ctx.id(),
        cancel,
        replied: false,
    };

    let messages: im::Vector<Value> = messages.into_iter().map(Value::message).collect();
    if let Err(e) = ma
        .send_module_out(listener, ctx, PORT_MESSAGES.into(), Value::array(messages))
        .await
    {
        pending.finish();
        return server_error(e.to_string());
    }

    let mut response = ResponseState::new(request.model);
    if !request.stream {
        loop {
            match response.step(next_reply(&mut rx, &shutdown).await) {
                Step::Continue => {}
                Step::Finished(finish_reason) => {
                    pending.finish();
                    return Json(response.completion(finish_reason)).into_response();
                }
                Step::Failed(message) => {
                    pending.finish();
                    return server_error(message);
                }
            }
        }
    }

    // The first reply before the headers: a request that fails before it
    // says anything gets an error status instead of a 200 with an error
    // event in it.
    let mut step = response.step(next_reply(&mut rx, &shutdown).await);
    if let Step::Failed(message) = step {
        pending.finish();
        return server_error(message);
    }
    let include_usage = request
        .stream_options
        .is_some_and(|options| options.include_usage);
    let (out, events) = mpsc::channel::<std::result::Result<Event, std::convert::Infallible>>(1);
    tokio::spawn(async move {
        loop {
            for chunk in response.chunks(&step, include_usage) {
                if out.send(Ok(Event::default().data(chunk))).await.is_err() {
                    return;
                }
            }
            if !matches!(step, Step::Continue) {
                pending.finish();
                return;
            }
            let reply = tokio::select! {
                reply = next_reply(&mut rx, &shutdown) => reply,
                // The client is gone: dropping `pending` cancels the flow.
                _ = out.closed() => return,
            };
            step = response.step(reply);
        }
    });
    Sse::new(ReceiverStream::new(events))
        .keep_alive(KeepAlive::default())
        .into_response()
}

// --- From replies to a response ---

enum Step {
    Continue,
    Finished(&'static str),
    Failed(String),
}

/// What one request has replied so far.
struct ResponseState {
    id: String,
    created: u64,
    model: String,
    /// The message being streamed, and how much of its text was taken.
    current: Option<String>,
    taken: usize,
    /// Text of the whole response, and where the part not sent yet starts.
    text: String,
    sent: usize,
    role_sent: bool,
    usage: Option<Usage>,
}

impl ResponseState {
    fn new(model: String) -> Self {
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default(),
            model,
            current: None,
            taken: 0,
            text: String::new(),
            sent: 0,
            role_sent: false,
            usage: None,
        }
    }

    fn step(&mut self, reply: Option<Reply>) -> Step {
        let message = match reply {
            Some(Reply::Message(message)) => message,
            Some(Reply::Error(message)) => return Step::Failed(message),
            None => return Step::Failed("The patch stopped before it replied".into()),
        };

        if message.id != self.current {
            // A new message of the same response: the one after a tool call.
            self.current = message.id.clone();
            self.taken = 0;
            if !self.text.is_empty() {
                self.text.push_str("\n\n");
            }
        }
        // A partial message carries all of its text so far. One that is not
        // an extension of what was taken cannot be un-sent and is left out.
        let text = message.text();
        if let Some(added) = text.get(self.taken..) {
            self.text.push_str(added);
            self.taken = text.len();
        }

        if message.streaming {
            return Step::Continue;
        }
        if let Some(usage) = &message.usage {
            let total = self.usage.get_or_insert_with(Usage::default);
            total.input_tokens += usage.input_tokens;
            total.output_tokens += usage.output_tokens;
            total.cache_read_tokens += usage.cache_read_tokens;
            total.cache_write_tokens += usage.cache_write_tokens;
        }
        if message.tool_calls.as_ref().is_some_and(|c| !c.is_empty()) {
            return Step::Continue;
        }
        match message.stop_reason.as_deref() {
            Some("error") => Step::Failed("The response ended with an error".into()),
            Some("aborted") => Step::Failed("The response was aborted".into()),
            Some("length") => Step::Finished("length"),
            _ => Step::Finished("stop"),
        }
    }

    fn usage_json(&self) -> Option<serde_json::Value> {
        let usage = self.usage.as_ref()?;
        // OpenAI counts cached tokens as part of the prompt.
        let prompt = usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens;
        Some(json!({
            "prompt_tokens": prompt,
            "completion_tokens": usage.output_tokens,
            "total_tokens": prompt + usage.output_tokens,
            "prompt_tokens_details": { "cached_tokens": usage.cache_read_tokens },
        }))
    }

    fn completion(&self, finish_reason: &str) -> serde_json::Value {
        json!({
            "id": self.id,
            "object": "chat.completion",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": self.text },
                "finish_reason": finish_reason,
            }],
            "usage": self.usage_json(),
        })
    }

    fn chunk(&self, delta: serde_json::Value, finish_reason: Option<&str>) -> String {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }],
        })
        .to_string()
    }

    /// The `data:` payloads to write after `step`: the text not sent yet, then
    /// what ends the stream.
    fn chunks(&mut self, step: &Step, include_usage: bool) -> Vec<String> {
        let mut chunks = Vec::new();
        if !self.role_sent {
            self.role_sent = true;
            chunks.push(self.chunk(json!({ "role": "assistant", "content": "" }), None));
        }
        if self.sent < self.text.len() {
            chunks.push(self.chunk(json!({ "content": &self.text[self.sent..] }), None));
            self.sent = self.text.len();
        }
        match step {
            Step::Continue => {}
            Step::Finished(finish_reason) => {
                chunks.push(self.chunk(json!({}), Some(finish_reason)));
                if include_usage && let Some(usage) = self.usage_json() {
                    chunks.push(
                        json!({
                            "id": self.id,
                            "object": "chat.completion.chunk",
                            "created": self.created,
                            "model": self.model,
                            "choices": [],
                            "usage": usage,
                        })
                        .to_string(),
                    );
                }
                chunks.push("[DONE]".to_string());
            }
            Step::Failed(message) => {
                chunks.push(error_body("server_error", None, message.as_str()).to_string());
            }
        }
        chunks
    }
}

// --- From a request to messages ---

fn messages_from_request(
    messages: &[serde_json::Value],
) -> std::result::Result<Vec<Message>, String> {
    // A tool result names its call by id only; the name is in the call.
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut converted = Vec::with_capacity(messages.len());
    for (index, message) in messages.iter().enumerate() {
        let message = message_from_request(message, &tool_names)
            .map_err(|e| format!("messages[{index}]: {e}"))?;
        for call in message.tool_calls.iter().flatten() {
            if let Some(id) = &call.function.id {
                tool_names.insert(id.clone(), call.function.name.clone());
            }
        }
        converted.push(message);
    }
    Ok(converted)
}

fn message_from_request(
    message: &serde_json::Value,
    tool_names: &HashMap<String, String>,
) -> std::result::Result<Message, String> {
    let role = message
        .get("role")
        .and_then(|role| role.as_str())
        .ok_or("role is missing")?;
    let content = message.get("content").unwrap_or(&serde_json::Value::Null);
    match role {
        "system" | "developer" => Ok(Message::system(content_text(content)?)),
        "user" => {
            let mut converted = Message::user(String::new());
            converted.content = user_content(content)?;
            Ok(converted)
        }
        "assistant" => {
            let mut converted = Message::assistant(content_text(content)?);
            if let Some(calls) = message.get("tool_calls").filter(|calls| !calls.is_null()) {
                let calls = calls.as_array().ok_or("tool_calls is not an array")?;
                let calls = calls
                    .iter()
                    .map(tool_call_from_request)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if !calls.is_empty() {
                    converted.tool_calls = Some(calls.into());
                }
            }
            Ok(converted)
        }
        "tool" => {
            let id = message
                .get("tool_call_id")
                .and_then(|id| id.as_str())
                .ok_or("tool_call_id is missing")?;
            let name = tool_names.get(id).cloned().unwrap_or_default();
            let mut converted = Message::tool(name, content_text(content)?);
            converted.id = Some(id.to_string());
            Ok(converted)
        }
        other => Err(format!("unsupported role `{other}`")),
    }
}

fn tool_call_from_request(call: &serde_json::Value) -> std::result::Result<ToolCall, String> {
    let function = call.get("function").ok_or("tool call has no function")?;
    let name = function
        .get("name")
        .and_then(|name| name.as_str())
        .ok_or("tool call has no function name")?;
    let parameters = match function.get("arguments").and_then(|a| a.as_str()) {
        Some(arguments) if !arguments.trim().is_empty() => serde_json::from_str(arguments)
            .map_err(|e| format!("arguments of tool call `{name}` are not JSON: {e}"))?,
        _ => json!({}),
    };
    Ok(ToolCall {
        function: ToolCallFunction {
            name: name.to_string(),
            parameters,
            id: call
                .get("id")
                .and_then(|id| id.as_str())
                .map(str::to_string),
            parse_error: None,
        },
    })
}

/// Text of a content that may only hold text: a string, or text parts.
fn content_text(content: &serde_json::Value) -> std::result::Result<String, String> {
    match content {
        serde_json::Value::Null => Ok(String::new()),
        serde_json::Value::String(text) => Ok(text.clone()),
        serde_json::Value::Array(parts) => parts.iter().map(text_part).collect(),
        _ => Err("content is neither a string nor an array".into()),
    }
}

fn text_part(part: &serde_json::Value) -> std::result::Result<&str, String> {
    match part.get("type").and_then(|kind| kind.as_str()) {
        Some("text") => part
            .get("text")
            .and_then(|text| text.as_str())
            .ok_or_else(|| "text part has no text".to_string()),
        Some(other) => Err(format!("unsupported content part `{other}`")),
        None => Err("content part has no type".into()),
    }
}

fn user_content(content: &serde_json::Value) -> std::result::Result<MessageContent, String> {
    let serde_json::Value::Array(parts) = content else {
        return content_text(content).map(MessageContent::Text);
    };
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        if part.get("type").and_then(|kind| kind.as_str()) == Some("image_url") {
            blocks.push(image_part(part)?);
        } else {
            blocks.push(ContentBlock::Text {
                text: text_part(part)?.to_string(),
            });
        }
    }
    if blocks
        .iter()
        .all(|block| matches!(block, ContentBlock::Text { .. }))
    {
        return Ok(MessageContent::Text(MessageContent::Blocks(blocks).text()));
    }
    Ok(MessageContent::Blocks(blocks))
}

fn image_part(part: &serde_json::Value) -> std::result::Result<ContentBlock, String> {
    let url = part
        .get("image_url")
        .and_then(|image| image.get("url"))
        .and_then(|url| url.as_str())
        .ok_or("image_url part has no url")?;
    let (mime_type, data) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
        .ok_or("image_url must be a base64 data URL (data:image/...;base64,...)")?;
    Ok(ContentBlock::Image {
        data: data.to_string(),
        mime_type: mime_type.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn convert(messages: serde_json::Value) -> std::result::Result<Vec<Message>, String> {
        messages_from_request(messages.as_array().unwrap())
    }

    #[test]
    fn request_messages_become_messages() {
        let messages = convert(json!([
            { "role": "developer", "content": "Be brief." },
            { "role": "user", "content": [{ "type": "text", "text": "2+" }, { "type": "text", "text": "2?" }] },
            { "role": "assistant", "content": null, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": { "name": "add", "arguments": "{\"a\":2,\"b\":2}" }
            }] },
            { "role": "tool", "tool_call_id": "call_1", "content": "4" },
        ]))
        .unwrap();

        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[0].text(), "Be brief.");
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[1].content, MessageContent::Text("2+2?".into()));
        let calls = messages[2].tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].function.name, "add");
        assert_eq!(calls[0].function.parameters, json!({ "a": 2, "b": 2 }));
        assert_eq!(messages[3].role, "tool");
        assert_eq!(messages[3].id.as_deref(), Some("call_1"));
        assert_eq!(messages[3].tool_name.as_deref(), Some("add"));
        assert_eq!(messages[3].text(), "4");
    }

    #[test]
    fn a_data_url_becomes_an_image_block() {
        let messages = convert(json!([{ "role": "user", "content": [
            { "type": "text", "text": "What is this?" },
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
        ] }]))
        .unwrap();

        assert_eq!(
            messages[0].content,
            MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: "What is this?".into()
                },
                ContentBlock::Image {
                    data: "AAAA".into(),
                    mime_type: "image/png".into()
                },
            ])
        );
    }

    #[test]
    fn what_cannot_be_converted_names_its_message() {
        let remote = convert(json!([
            { "role": "user", "content": "hi" },
            { "role": "user", "content": [
                { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
            ] },
        ]))
        .unwrap_err();
        assert!(remote.starts_with("messages[1]:"), "{remote}");
        assert!(remote.contains("data URL"), "{remote}");

        assert!(convert(json!([{ "content": "hi" }])).is_err());
        assert!(convert(json!([{ "role": "function", "content": "hi" }])).is_err());
        assert!(convert(json!([{ "role": "tool", "content": "4" }])).is_err());
    }

    #[test]
    fn a_model_is_published_by_one_listener() {
        let server = Server::default();
        server.publish("echo", "a").unwrap();
        server.publish("echo", "a").unwrap();
        assert!(server.publish("echo", "b").is_err());
        assert!(server.publish("", "b").is_err());

        let (tx, mut rx) = mpsc::channel(1);
        server.pending.lock().insert(
            1,
            PendingReply {
                model: "echo".into(),
                tx,
            },
        );
        server.withdraw("echo");
        assert!(rx.try_recv().is_err(), "the waiting request is let go");
        server.publish("echo", "b").unwrap();
    }

    fn partial(id: &str, text: &str) -> Option<Reply> {
        let mut message = Message::assistant(text.to_string());
        message.id = Some(id.to_string());
        message.streaming = true;
        Some(Reply::Message(Arc::new(message)))
    }

    fn finished(id: &str, text: &str) -> Message {
        let mut message = Message::assistant(text.to_string());
        message.id = Some(id.to_string());
        message.stop_reason = Some("stop".into());
        message
    }

    fn contents(chunks: &[String]) -> Vec<String> {
        chunks
            .iter()
            .filter(|chunk| *chunk != "[DONE]")
            .filter_map(|chunk| {
                let chunk: serde_json::Value = serde_json::from_str(chunk).unwrap();
                chunk["choices"][0]["delta"]["content"]
                    .as_str()
                    .filter(|content| !content.is_empty())
                    .map(str::to_string)
            })
            .collect()
    }

    #[test]
    fn partial_messages_are_sent_as_what_they_add() {
        let mut response = ResponseState::new("m".into());

        let step = response.step(partial("a", "Hel"));
        let chunks = response.chunks(&step, false);
        assert_eq!(chunks.len(), 2, "the role, then the text");
        assert_eq!(contents(&chunks), ["Hel"]);

        let step = response.step(partial("a", "Hello"));
        assert_eq!(contents(&response.chunks(&step, false)), ["lo"]);

        let step = response.step(Some(Reply::Message(Arc::new(finished("a", "Hello!")))));
        assert!(matches!(step, Step::Finished("stop")));
        let chunks = response.chunks(&step, false);
        assert_eq!(contents(&chunks), ["!"]);
        assert_eq!(chunks.last().unwrap(), "[DONE]");
        let finish: serde_json::Value = serde_json::from_str(&chunks[chunks.len() - 2]).unwrap();
        assert_eq!(finish["choices"][0]["finish_reason"], "stop");
        assert_eq!(
            response.completion("stop")["choices"][0]["message"]["content"],
            "Hello!"
        );
    }

    #[test]
    fn a_message_that_calls_tools_keeps_the_response_open() {
        let mut response = ResponseState::new("m".into());

        let mut calling = finished("a", "Let me check.");
        calling.stop_reason = Some("tool_use".into());
        calling.tool_calls = Some(
            vec![ToolCall {
                function: ToolCallFunction {
                    name: "add".into(),
                    parameters: json!({}),
                    id: Some("call_1".into()),
                    parse_error: None,
                },
            }]
            .into(),
        );
        calling.usage = Some(Usage {
            input_tokens: 10,
            output_tokens: 4,
            ..Default::default()
        });
        assert!(matches!(
            response.step(Some(Reply::Message(Arc::new(calling)))),
            Step::Continue
        ));

        let mut answer = finished("b", "It is 4.");
        answer.usage = Some(Usage {
            input_tokens: 20,
            output_tokens: 5,
            cache_read_tokens: 8,
            ..Default::default()
        });
        let step = response.step(Some(Reply::Message(Arc::new(answer))));
        assert!(matches!(step, Step::Finished("stop")));

        let completion = response.completion("stop");
        assert_eq!(
            completion["choices"][0]["message"]["content"],
            "Let me check.\n\nIt is 4."
        );
        assert_eq!(completion["usage"]["prompt_tokens"], 38);
        assert_eq!(completion["usage"]["completion_tokens"], 9);
        assert_eq!(
            completion["usage"]["prompt_tokens_details"]["cached_tokens"],
            8
        );

        let chunks = response.chunks(&step, true);
        let usage: serde_json::Value = serde_json::from_str(&chunks[chunks.len() - 2]).unwrap();
        assert_eq!(usage["usage"]["total_tokens"], 47);
        assert_eq!(usage["choices"], json!([]));
    }

    #[test]
    fn a_failed_response_ends_with_an_error() {
        let mut response = ResponseState::new("m".into());
        let mut failed = finished("a", "Hel");
        failed.stop_reason = Some("error".into());
        let step = response.step(Some(Reply::Message(Arc::new(failed))));
        assert!(matches!(step, Step::Failed(_)));

        let chunks = response.chunks(&step, false);
        assert_eq!(contents(&chunks), ["Hel"]);
        let last: serde_json::Value = serde_json::from_str(chunks.last().unwrap()).unwrap();
        assert_eq!(last["error"]["type"], "server_error");

        assert!(matches!(
            ResponseState::new("m".into()).step(Some(Reply::Error("boom".into()))),
            Step::Failed(message) if message == "boom"
        ));
        assert!(matches!(
            ResponseState::new("m".into()).step(None),
            Step::Failed(_)
        ));
    }
}
