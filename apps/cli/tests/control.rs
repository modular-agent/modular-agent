//! Exercise the registered JavaScript adapter through a real MCP connection.

use std::time::Duration;

use modular_agent_core::{
    ModularAgent, ModularAgentEvent, ModuleDefinition,
    mcp_server::{McpServerConfig, McpServerHandle, mcp_router},
};
use modular_agent_javascript::JavaScriptInterpreter;
use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, CallToolResult, ClientConfig, ClientRequest, Request},
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};

struct TestServer {
    ma: ModularAgent,
    handle: McpServerHandle,
    client: RunningService<RoleClient, ClientConfig>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    async fn start() -> anyhow::Result<Self> {
        let ma = ModularAgent::init()?;
        JavaScriptInterpreter::register(&ma);
        ma.ready().await?;
        let (router, handle) = mcp_router(ma.clone(), McpServerConfig::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let uri = format!("http://{}/mcp", listener.local_addr()?);
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(uri),
        );
        let client = ClientConfig::default().serve(transport).await?;
        Ok(Self {
            ma,
            handle,
            client,
            server,
        })
    }

    async fn call(&self, name: &'static str, args: Value) -> anyhow::Result<CallToolResult> {
        let params = CallToolRequestParams::new(name).with_arguments(serde_json::from_value(args)?);
        Ok(tokio::time::timeout(Duration::from_secs(10), self.client.call_tool(params)).await??)
    }

    async fn stop(self) {
        self.client.cancel().await.unwrap();
        self.handle.stop().await;
        self.server.abort();
        self.ma.shutdown(Duration::from_secs(3)).await.unwrap();
    }
}

#[tokio::test]
async fn control_example_edits_and_verifies_a_live_patch() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let mut events = server.ma.subscribe();
    let reply = server
        .call(
            "run_script",
            json!({
                "source": include_str!("../../../examples/control/echo.js"),
                "input": {"name": "Control echo"}
            }),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    let report = reply.structured_content.unwrap();
    assert_eq!(report["result"]["verified"], true);
    assert!(
        report["operations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "completed")
    );
    let id = report["result"]["patch_id"].as_str().unwrap();
    assert_eq!(
        server.ma.find_patch_id_by_name("Control echo").as_deref(),
        Some(id)
    );
    assert!(!server.ma.get_patch_info(id).await.unwrap().running);
    let mut changes = 0;
    let mut started = false;
    let mut stopped = false;
    while let Ok(event) = events.try_recv() {
        match event.event {
            ModularAgentEvent::PatchStructureChanged { patch_id } if patch_id == id => changes += 1,
            ModularAgentEvent::PatchStarted { patch_id } if patch_id == id => started = true,
            ModularAgentEvent::PatchStopped { patch_id } if patch_id == id => stopped = true,
            _ => continue,
        }
        assert_eq!(event.origin.as_deref(), Some("mcp"));
    }
    assert!(changes >= 3 && started && stopped);

    // The individual tools and another invocation operate on the same patch.
    let spec = server
        .call("get_patch_spec", json!({"patch_id": id}))
        .await?
        .structured_content
        .unwrap();
    assert_eq!(spec["connections"].as_array().unwrap().len(), 1);
    let module_id = &spec["modules"][0]["id"];
    let edit = server
        .call(
            "run_script",
            json!({
                "source": r#"{
            const patch = await ma.get_patch(x.patch_id);
            const [a, b] = await patch.get_modules();
            if (a.id !== x.module_id) throw new Error("Wrong module");
            await a.update({x: 480});
            await a.set_configs({name: "new-input"});
            await patch.disconnect(a, "value", b, "value");
            await patch.connect(a, "value", b, "value");
            await patch.start();
            await patch.stop();
            await b.remove();
            return { patch, a, spec: await patch.get_spec() };
        }"#,
                "input": {"patch_id": id, "module_id": module_id}
            }),
        )
        .await?;
    assert_ne!(edit.is_error, Some(true), "{edit:?}");
    let result = &edit.structured_content.unwrap()["result"];
    assert_eq!(result["patch"]["id"], id);
    assert_eq!(&result["a"]["id"], module_id);
    let modules = result["spec"]["modules"].as_array().unwrap();
    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0]["x"].as_f64(), Some(480.0));
    assert_eq!(modules[0]["configs"]["name"], "new-input");
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn even_a_unique_suffix_cannot_replace_a_registered_definition_name() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let short = "ExternalChannelInModule";
    let id = server.ma.new_patch()?;
    for (tool, args) in [
        ("get_module_definition", json!({"def_name": short})),
        ("add_module", json!({"patch_id": id, "def_name": short})),
    ] {
        assert_eq!(server.call(tool, args).await?.is_error, Some(true));
    }
    let reply = server
        .call(
            "run_script",
            json!({
                "source": r#"{
            const patch = await ma.get_patch(x.id);
            const results = await Promise.allSettled([
                ma.get_module_definition(x.short),
                patch.add_module(x.short)
            ]);
            if (results.some(r => r.status !== "rejected")) throw new Error("Accepted short name");
            const name = "modular_agent_core::channel_module::ExternalChannelInModule";
            const def = await ma.get_module_definition(name);
            await patch.add_module(def.name, {name: "test"});
            return await patch.get_spec();
        }"#,
                "input": {"id": id, "short": short}
            }),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    let report = reply.structured_content.unwrap();
    for failure in &report["operations"].as_array().unwrap()[1..3] {
        assert_eq!(failure["status"], "failed");
        assert!(
            failure["message"]
                .as_str()
                .unwrap()
                .contains("Unknown module definition")
        );
    }
    let modules = report["result"]["modules"].as_array().unwrap();
    assert_eq!(modules.len(), 1);
    assert_eq!(
        modules[0]["def_name"],
        "modular_agent_core::channel_module::ExternalChannelInModule"
    );
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn failed_calls_keep_edits_but_never_reuse_the_session() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    server.ma.register_module_definition(
        ModuleDefinition::new("test", "test", None).string_global_config("secret", ""),
    );
    let reply = server
        .call(
            "run_script",
            json!({
                "source": r#"{
            const p = await ma.create_patch("Retained");
            globalThis.saved = p;
            try { await p.add_module("test", {secret: "x"}); }
            catch (e) { if (!e.message.includes("GLOBAL")) throw e; }
            await host("create_patch", {name: "Unreachable"});
        }"#
            }),
        )
        .await?;
    assert_eq!(reply.is_error, Some(true), "{reply:?}");
    let report = reply.structured_content.unwrap();
    let ops = report["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 2, "{report}");
    assert_eq!(ops[0]["status"], "completed");
    assert_eq!(ops[1]["status"], "failed");
    assert!(ops[1]["message"].as_str().unwrap().contains("GLOBAL"));
    assert!(
        report["error"].as_str().unwrap().contains("host"),
        "{report}"
    );
    assert!(server.ma.find_patch_id_by_name("Unreachable").is_none());
    let id = server.ma.find_patch_id_by_name("Retained").unwrap();
    assert_eq!(ops[0]["patch_id"], id);
    assert!(
        server
            .ma
            .get_patch_spec(&id)
            .await
            .unwrap()
            .modules
            .is_empty()
    );

    let reply = server
        .call(
            "run_script",
            json!({
                "source": r#"{
            ma.create_patch("Discarded");
            return typeof globalThis.saved;
        }"#
            }),
        )
        .await?;
    let report = reply.structured_content.unwrap();
    assert_eq!(report["result"], "undefined");
    assert_eq!(report["operations"][0]["status"], "not_started");
    assert!(server.ma.find_patch_id_by_name("Discarded").is_none());
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn deadline_interrupts_wait_and_cpu_without_starting_later_calls() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let reply = server
        .call(
            "run_script",
            json!({
                "source": r#"{
            await ma.create_patch("Before");
            await ma.wait_external_output("absent", {timeout_ms: 20000});
            await ma.create_patch("After");
        }"#,
                "timeout_ms": 500
            }),
        )
        .await?;
    assert_eq!(reply.is_error, Some(true));
    let report = reply.structured_content.unwrap();
    assert!(
        report["error"].as_str().unwrap().contains("timed out"),
        "{report}"
    );
    assert_eq!(report["operations"][0]["status"], "completed");
    assert_eq!(report["operations"][1]["status"], "interrupted");
    assert!(server.ma.find_patch_id_by_name("After").is_none());
    let busy = server
        .call(
            "run_script",
            json!({
                "source": "{ for (;;) {} }", "timeout_ms": 100
            }),
        )
        .await?;
    assert_eq!(busy.is_error, Some(true));
    assert!(
        busy.structured_content.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn cancelling_one_request_leaves_other_sessions_running() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let mut events = server.ma.subscribe();
    let params =
        CallToolRequestParams::new("run_script").with_arguments(serde_json::from_value(json!({
            "source": r#"{
            await ma.create_patch("Started");
            await ma.wait_external_output("blocked", {timeout_ms: 20000});
            await ma.create_patch("Never");
        }"#
        }))?);
    let request = server
        .client
        .send_request_with_option(
            ClientRequest::CallToolRequest(Request::new(params)),
            Default::default(),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(
            events.recv().await.unwrap().event,
            ModularAgentEvent::PatchAdded { .. }
        ) {}
    })
    .await?;
    let other = server
        .call(
            "run_script",
            json!({
                "source": "await ma.create_patch('Independent')"
            }),
        )
        .await?;
    assert_ne!(other.is_error, Some(true));
    // rmcp suppresses the reply once the client cancels. Wake the wait: if
    // cancellation didn't reach the execution, the next patch would appear.
    request.cancel(None).await?;
    let write = server
        .call("write_channel", json!({"channel": "blocked", "value": 42}))
        .await?;
    assert_ne!(write.is_error, Some(true));
    let unexpected = tokio::time::timeout(Duration::from_millis(300), async {
        while let Ok(envelope) = events.recv().await {
            if let ModularAgentEvent::PatchAdded {
                name: Some(name), ..
            } = envelope.event
                && name == "Never"
            {
                return;
            }
        }
    })
    .await;
    assert!(unexpected.is_err());
    assert!(server.ma.find_patch_id_by_name("Started").is_some());
    assert!(server.ma.find_patch_id_by_name("Never").is_none());
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn stopping_the_server_interrupts_control_before_its_deadline() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let mut events = server.ma.subscribe();
    let script = r#"{
        await ma.create_patch("Before stop");
        await new Promise(() => {});
    }"#;
    let params = CallToolRequestParams::new("run_script")
        .with_arguments(serde_json::from_value(json!({"source": script}))?);
    let _request = server
        .client
        .send_request_with_option(
            ClientRequest::CallToolRequest(Request::new(params)),
            Default::default(),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(
            events.recv().await.unwrap().event,
            ModularAgentEvent::PatchAdded { .. }
        ) {}
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(2), server.handle.stop()).await?;
    assert!(server.ma.find_patch_id_by_name("Before stop").is_some());
    server.client.cancel().await?;
    server.server.abort();
    server.ma.shutdown(Duration::from_secs(3)).await?;
    Ok(())
}
