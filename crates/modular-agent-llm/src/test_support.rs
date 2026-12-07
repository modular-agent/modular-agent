//! A canned OpenAI server for the tests of the modules that send requests.

/// Serves canned OpenAI /chat/completions responses over a raw TCP
/// socket, one connection per response (`connection: close` defeats
/// reqwest's keep-alive pooling). Request bodies are forwarded on the
/// returned channel; `Err` entries answer with HTTP 500. Every response
/// reports the same usage: 12 prompt tokens, 4 of them cached, and 3
/// completion tokens.
pub(crate) async fn spawn_mock_openai(
    responses: Vec<Result<&'static str, ()>>,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let body = loop {
                let n = socket.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    let body_start = header_end + 4;
                    if buf.len() >= body_start + content_length {
                        break Some(
                            String::from_utf8_lossy(&buf[body_start..body_start + content_length])
                                .to_string(),
                        );
                    }
                }
            };
            let Some(body) = body else {
                return;
            };
            let _ = tx.send(body);
            let payload = match response {
                Ok(content) => {
                    let json = serde_json::json!({
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": content},
                            "finish_reason": "stop",
                        }],
                        "usage": {
                            "prompt_tokens": 12,
                            "completion_tokens": 3,
                            "prompt_tokens_details": {"cached_tokens": 4},
                        },
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{}",
                        json.len(),
                        json
                    )
                }
                Err(()) => "HTTP/1.1 500 Internal Server Error\r\n\
                            content-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string(),
            };
            let _ = socket.write_all(payload.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (url, rx)
}

/// Registers a provider for the mock server and returns a model string
/// routed to it. The ID carries the port, so concurrent tests do not
/// share a provider.
pub(crate) fn mock_openai_model(url: &str) -> String {
    let port = url.rsplit(':').next().unwrap();
    let id = format!("mock-openai-{port}");
    crate::models_config::test_support::register_test_provider(
        &id,
        &format!(r#"{{ "baseUrl": "{url}", "api": "openai-completions" }}"#),
    );
    format!("{id}/test")
}
