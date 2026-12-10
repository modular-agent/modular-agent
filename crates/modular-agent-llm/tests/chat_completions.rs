//! The Chat Completions endpoint, driven through the Router a host serves:
//! Chat Completions Listener -> a stand-in for Chat -> Chat Completions Reply.

#![cfg(feature = "chat-completions-server")]
// Holding messages across an await: the `Send` proof of im::Vector overflows the default.
#![recursion_limit = "256"]

use std::sync::Mutex;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use modular_agent_core::http::{HttpAccess, http_router};
use modular_agent_core::{
    AsModule, CancellationToken, ConnectionSpec, ContentBlock, Error, Message, MessageContent,
    ModularAgent, ModuleContext, ModuleData, ModuleOutput, ModuleSpec, Usage, Value, async_trait,
    modular_agent,
};
use modular_agent_llm as _;
use serde_json::json;
use tower::ServiceExt;

const LISTENER: &str = "modular_agent_llm::chat_completions::ChatCompletionsListenerModule";
const REPLY: &str = "modular_agent_llm::chat_completions::ChatCompletionsReplyModule";

/// Tags of the `stall:<tag>` requests whose flow was cancelled.
static CANCELLED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Answers like Chat does: partial messages that grow under one id, then the
/// finished one. The last message's text chooses what happens instead:
/// `fail` is an error, `stall:<tag>` stops after the first partial message
/// until its flow is cancelled.
#[modular_agent(
    title = "Fake Chat",
    category = "Test",
    inputs = ["message"],
    outputs = ["message"]
)]
struct FakeChatModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for FakeChatModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self, Error> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(
        &mut self,
        ctx: ModuleContext,
        _port: String,
        value: Value,
    ) -> Result<(), Error> {
        let messages: Vec<Message> = value
            .into_array()
            .unwrap_or_default()
            .iter()
            .filter_map(|message| message.as_message().cloned())
            .collect();
        let images = messages
            .iter()
            .filter_map(|message| match &message.content {
                MessageContent::Blocks(blocks) => Some(blocks),
                MessageContent::Text(_) => None,
            })
            .flatten()
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count();
        let text = messages.last().map(Message::text).unwrap_or_default();

        if text == "fail" {
            return Err(Error::InvalidValue("model exploded".into()));
        }

        let reply = format!(
            "Echo: {text} ({} messages, {images} images)",
            messages.len()
        );
        let message = |text: &str, streaming: bool| {
            let mut message = Message::assistant(text.to_string());
            message.id = Some("reply-1".into());
            message.streaming = streaming;
            message
        };

        self.output(
            ctx.clone(),
            "message",
            Value::message(message("Echo: ", true)),
        )
        .await?;

        if let Some(tag) = text.strip_prefix("stall:") {
            if let Some(cancel) = ctx.cancel_token() {
                cancel.cancelled().await;
                CANCELLED.lock().unwrap().push(tag.to_string());
            }
            return Ok(());
        }

        self.output(
            ctx.clone(),
            "message",
            Value::message(message(&reply, true)),
        )
        .await?;
        let mut finished = message(&reply, false);
        finished.stop_reason = Some("stop".into());
        finished.usage = Some(Usage {
            input_tokens: 7,
            output_tokens: 3,
            ..Default::default()
        });
        self.output(ctx, "message", Value::message(finished)).await
    }
}

struct Served {
    ma: ModularAgent,
    patch_id: String,
    router: Router,
    /// What a host cancels when its server is going down.
    shutdown: CancellationToken,
}

/// A running patch that publishes the model `echo`, and the Router for it.
async fn serve(access: HttpAccess) -> Served {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let patch_id = ma.new_patch().unwrap();

    let mut listener = ma.new_module_spec(LISTENER).unwrap();
    let mut configs = listener.configs.take().unwrap_or_default();
    configs.set("model".to_string(), Value::string("echo"));
    listener.configs = Some(configs);
    let listener = ma.add_module(patch_id.clone(), listener).await.unwrap();
    let chat = ma
        .add_module(
            patch_id.clone(),
            ma.new_module_spec(FakeChatModule::DEF_NAME).unwrap(),
        )
        .await
        .unwrap();
    let reply = ma
        .add_module(patch_id.clone(), ma.new_module_spec(REPLY).unwrap())
        .await
        .unwrap();

    for (source, source_handle, target) in [
        (&listener, "messages", &chat),
        (&chat, "message", &reply),
        (&chat, "err", &reply),
    ] {
        ma.add_connection(
            &patch_id,
            ConnectionSpec {
                source: source.clone(),
                source_handle: source_handle.to_string(),
                target: target.clone(),
                target_handle: "message".to_string(),
                policy: None,
                capacity: None,
            },
        )
        .await
        .unwrap();
    }
    ma.start_patch(&patch_id).await.unwrap();

    let shutdown = CancellationToken::new();
    let router = http_router(ma.clone(), access, shutdown.clone());
    Served {
        ma,
        patch_id,
        router,
        shutdown,
    }
}

fn get(path: &str) -> Request<Body> {
    Request::get(path)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap()
}

fn post(body: serde_json::Value) -> Request<Body> {
    Request::post("/v1/chat/completions")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn chat(text: &str, stream: bool) -> Request<Body> {
    post(json!({
        "model": "echo",
        "stream": stream,
        "stream_options": { "include_usage": true },
        "messages": [
            { "role": "system", "content": "Echo." },
            { "role": "user", "content": text },
        ],
    }))
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn send_json(router: &Router, request: Request<Body>) -> (StatusCode, serde_json::Value) {
    let (status, body) = send(router, request).await;
    (status, serde_json::from_str(&body).unwrap())
}

/// The `data:` payloads of an event stream, in order.
fn events(body: &str) -> Vec<&str> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect()
}

async fn until_cancelled(tag: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !CANCELLED.lock().unwrap().iter().any(|t| t == tag) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the flow of {tag} was not cancelled"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn models_are_the_running_listeners() {
    let served = serve(HttpAccess::default()).await;

    let (status, models) = send_json(&served.router, get("/v1/models")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(models["object"], "list");
    assert_eq!(models["data"].as_array().unwrap().len(), 1);
    assert_eq!(models["data"][0]["id"], "echo");

    served.ma.stop_patch(&served.patch_id).await.unwrap();
    let (_, models) = send_json(&served.router, get("/v1/models")).await;
    assert_eq!(models["data"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_is_answered_as_one_completion() {
    let served = serve(HttpAccess::default()).await;

    let (status, completion) = send_json(&served.router, chat("hi", false)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(completion["object"], "chat.completion");
    assert_eq!(completion["model"], "echo");
    let choice = &completion["choices"][0];
    assert_eq!(choice["message"]["role"], "assistant");
    assert_eq!(
        choice["message"]["content"],
        "Echo: hi (2 messages, 0 images)"
    );
    assert_eq!(choice["finish_reason"], "stop");
    assert_eq!(completion["usage"]["prompt_tokens"], 7);
    assert_eq!(completion["usage"]["completion_tokens"], 3);
    assert_eq!(completion["usage"]["total_tokens"], 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_streamed_request_gets_what_each_partial_message_adds() {
    let served = serve(HttpAccess::default()).await;

    let response = served
        .router
        .clone()
        .oneshot(chat("hi", true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(body.to_vec()).unwrap();
    let events = events(&body);

    assert_eq!(events.last(), Some(&"[DONE]"));
    let chunks: Vec<serde_json::Value> = events[..events.len() - 1]
        .iter()
        .map(|event| serde_json::from_str(event).unwrap())
        .collect();
    assert!(
        chunks
            .iter()
            .all(|chunk| chunk["object"] == "chat.completion.chunk")
    );
    assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");

    let contents: Vec<&str> = chunks
        .iter()
        .filter_map(|chunk| chunk["choices"][0]["delta"]["content"].as_str())
        .filter(|content| !content.is_empty())
        .collect();
    assert_eq!(contents, ["Echo: ", "hi (2 messages, 0 images)"]);

    let finish = &chunks[chunks.len() - 2];
    assert_eq!(finish["choices"][0]["finish_reason"], "stop");
    let usage = &chunks[chunks.len() - 1];
    assert_eq!(usage["choices"], json!([]));
    assert_eq!(usage["usage"]["total_tokens"], 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attached_image_reaches_the_patch() {
    let served = serve(HttpAccess::default()).await;

    let request = post(json!({
        "model": "echo",
        "messages": [{ "role": "user", "content": [
            { "type": "text", "text": "look" },
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
        ] }],
    }));
    let (status, completion) = send_json(&served.router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        completion["choices"][0]["message"]["content"],
        "Echo: look (1 messages, 1 images)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_that_cannot_be_served_get_openai_errors() {
    let served = serve(HttpAccess::default()).await;

    let unknown = post(json!({ "model": "nope", "messages": [] }));
    let (status, error) = send_json(&served.router, unknown).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["error"]["code"], "model_not_found");
    assert_eq!(error["error"]["type"], "invalid_request_error");

    let (status, error) = send_json(&served.router, post(json!({ "model": "echo" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["type"], "invalid_request_error");

    let remote_image = post(json!({
        "model": "echo",
        "messages": [{ "role": "user", "content": [
            { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } },
        ] }],
    }));
    let (status, error) = send_json(&served.router, remote_image).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("messages[0]:"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_on_the_err_port_ends_the_request() {
    let served = serve(HttpAccess::default()).await;

    for stream in [false, true] {
        let (status, error) = send_json(&served.router, chat("fail", stream)).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "stream: {stream}"
        );
        assert_eq!(error["error"]["type"], "server_error");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("model exploded"), "{message}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_gives_up_cancels_the_flow() {
    let served = serve(HttpAccess::default()).await;

    // Not streamed: the request is still waiting when it is dropped.
    let waiting = tokio::spawn(served.router.clone().oneshot(chat("stall:waiting", false)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished());
    waiting.abort();
    until_cancelled("waiting").await;

    // Streamed: the response has begun, and its body is dropped.
    let response = served
        .router
        .clone()
        .oneshot(chat("stall:streaming", true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    until_cancelled("streaming").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_patch_ends_the_requests_waiting_on_it() {
    let served = serve(HttpAccess::default()).await;

    let waiting = tokio::spawn({
        let router = served.router.clone();
        async move { send_json(&router, chat("stall:stopped", false)).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    served.ma.stop_patch(&served.patch_id).await.unwrap();

    let (status, error) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error["error"]["type"], "server_error");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_going_down_ends_the_open_responses() {
    let served = serve(HttpAccess::default()).await;

    // One module takes one value at a time: the streamed request is being
    // answered, and the other waits behind it.
    let streaming = served
        .router
        .clone()
        .oneshot(chat("stall:shutdown-streaming", true))
        .await
        .unwrap();
    assert_eq!(streaming.status(), StatusCode::OK);
    let waiting = tokio::spawn({
        let router = served.router.clone();
        async move { send_json(&router, chat("stall:shutdown-waiting", false)).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    served.shutdown.cancel();

    let (status, error) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error["error"]["type"], "server_error");

    let body = streaming.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(body.to_vec()).unwrap();
    let events = events(&body);
    let last: serde_json::Value = serde_json::from_str(events.last().unwrap()).unwrap();
    assert_eq!(last["error"]["type"], "server_error");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_routes_are_behind_the_token_and_the_host_check() {
    let served = serve(HttpAccess {
        token: Some("secret".into()),
        allowed_hosts: vec!["ma.example:8080".into()],
    })
    .await;
    let models = |host: &str, token: Option<&str>| {
        let mut request = Request::get("/v1/models").header(header::HOST, host);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        request.body(Body::empty()).unwrap()
    };

    let (status, _) = send(&served.router, models("localhost", None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(&served.router, models("localhost", Some("wrong"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(&served.router, models("localhost:8765", Some("secret"))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&served.router, models("ma.example:8080", Some("secret"))).await;
    assert_eq!(status, StatusCode::OK);

    // A rebound name is refused whatever token it carries.
    let (status, _) = send(&served.router, models("evil.example", Some("secret"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
