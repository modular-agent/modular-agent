//! E2E loopback test: the built-in MCP server (streamable HTTP) is driven
//! through the MCP client via a url-form mcp.json entry.
//!
//! Exercises in one pass: paginated tool listing (`list_all_tools`), bearer
//! auth via `headers`, structured output on the server side (`Json<T>`
//! tools), and the client preferring `structuredContent` over the text
//! fallback when converting results.

#![cfg(all(feature = "mcp-server", feature = "mcp-http-client"))]

extern crate modular_agent_core as ma;

use std::net::Ipv4Addr;

use ma::mcp::register_tools_from_mcp_json;
use ma::mcp_server::{McpServerConfig, mcp_router};
use ma::tool::get_tool;
use ma::{CancellationToken, ModularAgent, ModuleContext, Value};
use serde_json::json;

const TOKEN: &str = "loopback-test-token";

#[tokio::test(flavor = "multi_thread")]
async fn http_loopback_lists_tools_and_returns_structured_content() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (router, handle) = mcp_router(
        ma.clone(),
        McpServerConfig {
            token: Some(TOKEN.into()),
            ..Default::default()
        },
    );
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.clone().cancelled_owned())
            .into_future(),
    );

    let scratch = tempfile::tempdir().unwrap();
    let config_path = scratch.path().join("mcp.json");
    let config = json!({
        "mcpServers": {
            "loopback": {
                "url": format!("http://127.0.0.1:{port}/mcp"),
                "headers": { "Authorization": format!("Bearer {TOKEN}") }
            }
        }
    });
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    // Registration walks the client path: connect over streamable HTTP
    // with the auth header, then enumerate tools via list_all_tools.
    let tools = register_tools_from_mcp_json(&ma, &config_path)
        .await
        .unwrap();
    for name in ["loopback__list_patches", "loopback__create_patch"] {
        assert!(tools.contains(&name.to_string()), "missing tool {name}");
    }

    // create_patch returns Json<CreatePatchResponse>: the client must
    // surface the structured payload as a parsed object, not as the text
    // fallback (which would arrive as an array of JSON strings).
    let create = get_tool("loopback__create_patch").unwrap();
    let created = create
        .call(
            ModuleContext::new(),
            Value::from_json(json!({"name": "loopback-e2e"})).unwrap(),
        )
        .await
        .unwrap();
    let patch_id = created
        .as_object()
        .expect("create_patch must return a structured object")
        .get("patch_id")
        .and_then(Value::as_str)
        .expect("structured response must carry patch_id")
        .to_string();

    let list = get_tool("loopback__list_patches").unwrap();
    let listed = list
        .call(ModuleContext::new(), Value::object_default())
        .await
        .unwrap();
    let infos = listed
        .as_object()
        .and_then(|obj| obj.get("patches"))
        .and_then(Value::as_array)
        .expect("list_patches must return a structured object with a patches array");
    assert!(
        infos.iter().any(|info| {
            info.as_object()
                .and_then(|obj| obj.get("id"))
                .and_then(Value::as_str)
                == Some(patch_id.as_str())
        }),
        "created patch {patch_id} missing from list_patches result: {listed:?}"
    );

    // Closes the client's connection first: its open stream would keep the
    // server's graceful shutdown waiting.
    ma.shutdown(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    handle.stop().await;
    shutdown.cancel();
    server.await.unwrap().unwrap();
}
