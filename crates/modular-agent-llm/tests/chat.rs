//! Exercise the registered module through the normal queues and a local HTTP server.
use std::fs;
use std::process::Command;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::{Json, Router, routing::post};
use modular_agent_core::test_utils::{ProbeReceiver, probe_receiver};
use modular_agent_core::{ChannelKey, ConnectionSpec, Error, ModularAgent, ModuleContext, Value};
use modular_agent_llm as _;
use serde_json::{Value as JsonValue, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const CHAT: &str = "modular_agent_llm::chat::ChatCompletionsModule";

async fn connect(
    ma: &ModularAgent,
    patch: &str,
    source: &str,
    output: &str,
    target: &str,
    input: &str,
) {
    ma.add_connection(
        patch,
        ConnectionSpec {
            source: source.into(),
            source_handle: output.into(),
            target: target.into(),
            target_handle: input.into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

async fn probe(ma: &ModularAgent, patch: &str, chat: &str, port: &str) -> ProbeReceiver {
    let spec = ma
        .new_module_spec("modular_agent_core::test_utils::TestProbeModule")
        .unwrap();
    let id = ma.add_module(patch.into(), spec).await.unwrap();
    connect(ma, patch, chat, port, &id, "value").await;
    probe_receiver(ma, &id).await.unwrap()
}

async fn send(ma: &ModularAgent, input: JsonValue) -> usize {
    let ctx = ModuleContext::new();
    let id = ctx.id();
    ma.write_channel(
        &ChannelKey::global("input"),
        ctx,
        Value::from_json(input).unwrap(),
    )
    .await;
    id
}

async fn receive(probe: &ProbeReceiver, id: usize) -> Value {
    let (ctx, value) = probe.recv_with_timeout(WAIT).await.unwrap();
    assert_eq!(ctx.id(), id);
    value
}

async fn receive_error(probe: &ProbeReceiver, id: usize) -> Error {
    match receive(probe, id).await {
        Value::Error(e) => (*e).clone(),
        other => panic!("expected error, got {other:?}"),
    }
}

struct Request {
    headers: HeaderMap,
    body: JsonValue,
    reply: oneshot::Sender<(StatusCode, String)>,
}

async fn server() -> (String, mpsc::Receiver<Request>) {
    let (tx, rx) = mpsc::channel(1);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<JsonValue>| {
            let tx = tx.clone();
            async move {
                let (reply, result) = oneshot::channel();
                tx.send(Request {
                    headers,
                    body,
                    reply,
                })
                .await
                .unwrap();
                result.await.unwrap_or_default()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, rx)
}

#[tokio::test]
async fn chat_patch() {
    // Isolate both settings layers without mutating the test runner's environment
    // or current directory. Never pick up a real provider or API key.
    if std::env::var_os("MA_LLM_TEST_CHILD").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat_patch", "--nocapture"])
            .current_dir(dir.path())
            .env("MA_LLM_TEST_CHILD", "1")
            .env("MA_CONFIG_DIR", dir.path().join("user"))
            .env("MA_TEST_TOKEN", "mock-secret")
            .env("NO_PROXY", "127.0.0.1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let (url, mut requests) = server().await;
    fs::create_dir("user").unwrap();
    fs::create_dir(".modular_agent").unwrap();
    let mut provider = json!({
        "api": "openai-completions", "baseUrl": url,
        "apiKey": "${MA_TEST_TOKEN}",
        "options": {"temperature": 0.8, "top_p": 0.9, "seed": 7},
        "models": [{"id": "org/model", "options": {"temperature": 0.4, "top_p": 0.3}}]
    });
    fs::write(
        "user/models.json",
        json!({"providers":{"test":provider}}).to_string(),
    )
    .unwrap();

    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let patch = ma.new_patch().unwrap();
    let mut input = ma
        .new_module_spec("modular_agent_core::channel_module::ExternalChannelInModule")
        .unwrap();
    input
        .configs
        .as_mut()
        .unwrap()
        .set("name".into(), Value::string("input"));
    let input = ma.add_module(patch.clone(), input).await.unwrap();
    let mut spec = ma.new_module_spec(CHAT).unwrap();
    let config = spec.configs.as_mut().unwrap();
    assert_eq!(config.get_integer("timeout_secs").unwrap(), 120);
    assert_eq!(config.get_string("model").unwrap(), "openai/gpt-5-mini");
    config.set("model".into(), Value::string("test/org/model"));
    config.set("system".into(), Value::string("Be brief."));
    config.set(
        "options".into(),
        Value::from_json(json!({"temperature":0.1})).unwrap(),
    );
    let chat = ma.add_module(patch.clone(), spec).await.unwrap();
    connect(&ma, &patch, &input, "value", &chat, "message").await;
    let text = probe(&ma, &patch, &chat, "text").await;
    let message = probe(&ma, &patch, &chat, "message").await;
    let response = probe(&ma, &patch, &chat, "response").await;
    let err = probe(&ma, &patch, &chat, "err").await;
    ma.start_patch(&patch).await.unwrap();

    let id = send(&ma, json!("hello")).await;
    let req = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(req.headers["authorization"], "Bearer mock-secret");
    assert_eq!(
        req.body,
        json!({
            "messages": [{"role":"system","content":"Be brief."},{"role":"user","content":"hello"}],
            "model":"org/model", "stream":false, "temperature":0.1, "top_p":0.3, "seed":7
        })
    );

    // Replace the entire provider during the first request. No credential inheritance.
    provider.as_object_mut().unwrap().remove("apiKey");
    let local = ".modular_agent/models.json";
    fs::write(local, json!({"providers":{"test":provider}}).to_string()).unwrap();
    let tool = json!({"role":"assistant","content":null,"reasoning_content":"step","tool_calls":[{"id":"x"}]});
    let raw = json!({"choices":[{"message": tool}],"usage":{"total_tokens":7}});
    req.reply.send((StatusCode::OK, raw.to_string())).unwrap();
    assert_eq!(receive(&message, id).await.to_json(), tool);
    assert_eq!(receive(&response, id).await.to_json(), raw);

    let history = json!([tool, {"role":"tool","tool_call_id":"x","content":"123"}]);
    let id = send(&ma, history.clone()).await;
    let req = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    assert!(!req.headers.contains_key("authorization"));
    assert_eq!(
        &req.body["messages"].as_array().unwrap()[1..],
        history.as_array().unwrap()
    );
    let answer = json!({"role":"assistant","content":"ok","extra":["data:image/png;base64,..."]});
    let raw = json!({"choices":[{"message":answer},{"message":tool}],"id":"all"});
    req.reply.send((StatusCode::OK, raw.to_string())).unwrap();
    assert_eq!(receive(&text, id).await.as_str(), Some("ok"));
    assert_eq!(receive(&message, id).await.to_json(), answer);
    assert_eq!(receive(&response, id).await.to_json(), raw);

    fs::write(local, "{").unwrap();
    let id = send(&ma, json!("invalid settings")).await;
    assert!(matches!(
        receive_error(&err, id).await,
        Error::InvalidConfig(_)
    ));
    fs::remove_file(local).unwrap();
    check_failures(&ma, &chat, &err, requests).await;
    ma.shutdown(WAIT).await.unwrap();
}

async fn check_failures(
    ma: &ModularAgent,
    chat: &str,
    err: &ProbeReceiver,
    mut requests: mpsc::Receiver<Request>,
) {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::INTERNAL_SERVER_ERROR,
    ] {
        let id = send(ma, json!("error")).await;
        let req = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(req.headers["authorization"], "Bearer mock-secret");
        req.reply.send((status, "mock-secret".into())).unwrap();
        let e = receive_error(err, id).await;
        assert!(e.to_string().contains(status.as_str()));
        assert!(!e.to_string().contains("mock-secret"));
    }

    // Leave the provider waiting. A subsequent input must get through immediately.
    let id = send(ma, json!("cancel")).await;
    let pending = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    assert!(ma.abort_context(id));
    let id = send(ma, json!("next")).await;
    let req = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    drop(pending);
    req.reply
        .send((StatusCode::OK, "invalid JSON".into()))
        .unwrap();
    assert!(matches!(
        receive_error(err, id).await,
        Error::JsonParseError(_)
    ));

    let id = send(ma, json!("missing message")).await;
    let req = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    req.reply
        .send((StatusCode::OK, r#"{"choices":[]}"#.into()))
        .unwrap();
    assert!(matches!(
        receive_error(err, id).await,
        Error::InvalidValue(_)
    ));

    for input in [
        json!(22),
        json!([]),
        json!([{"content":"missing role"}]),
        json!([{"role":""}]),
    ] {
        let id = send(ma, input).await;
        assert!(matches!(
            receive_error(err, id).await,
            Error::InvalidValue(_)
        ));
    }

    // Set the limit on the running instance before enqueueing the slow request.
    let module = ma.get_module(chat).unwrap();
    module
        .lock()
        .await
        .set_config("timeout_secs".into(), Value::integer(1))
        .unwrap();
    let id = send(ma, json!("slow")).await;
    let _pending = timeout(WAIT, requests.recv()).await.unwrap().unwrap();
    assert!(matches!(receive_error(err, id).await, Error::Timeout(_)));
    module
        .lock()
        .await
        .set_config(
            "options".into(),
            Value::from_json(json!({"stream":true})).unwrap(),
        )
        .unwrap();
    let id = send(ma, json!("reserved")).await;
    assert!(matches!(
        receive_error(err, id).await,
        Error::InvalidConfig(_)
    ));
}
