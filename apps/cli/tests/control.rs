//! Exercise the registered JavaScript adapter through a real MCP connection.

use std::time::Duration;

use modular_agent_core::{
    ChannelKey, ModularAgent, ModularAgentEvent, ModuleContext, ModuleDefinition, ModuleStatus,
    Value as CoreValue,
    mcp_server::{McpServerConfig, McpServerHandle, mcp_router},
    value_object,
};
use modular_agent_javascript::JavaScriptInterpreter;
use modular_agent_std as _;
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
async fn control_relays_native_channel_values_through_javascript() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let payload = value_object! {
        "meta" => 42.into(),
        "large" => CoreValue::tensor(vec![1.0; 100_000]),
    };
    server
        .ma
        .write_channel(
            &ChannelKey::global("source"),
            ModuleContext::new(),
            CoreValue::object(payload.clone()),
        )
        .await;
    let reply = server
        .call(
            "run_script",
            json!({"source": r#"{
                const source = await ma.wait_external_output("source", {since_seq: 0});
                await ma.write_channel("relay", source.value);
                await ma.wait_external_output("relay");
                const page = await ma.get_external_outputs({channel: "relay"});
                await ma.write_channel("sink", page.outputs[0].value);
                return page.outputs[0].value.meta;
            }"#}),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    assert_eq!(reply.structured_content.unwrap()["result"], 42);
    let sent = server
        .ma
        .get_channel_value(&ChannelKey::global("sink"))
        .unwrap();
    assert!(payload.ptr_eq(sent.as_object().unwrap()));
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn control_parallel_and_sequential_waits_share_one_cursor() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let reply = server
        .call(
            "run_script",
            json!({"source": r#"{
                await ma.write_channel("output", 11);
                await ma.write_channel("output", 22);
                const [first, second] = await Promise.all([
                    ma.wait_external_output("output"),
                    ma.wait_external_output("output"),
                ]);
                const replay = await ma.wait_external_output("output", {since_seq: 0});
                await ma.write_channel("output", 33);
                await ma.write_channel("output", 44);
                const third = await ma.wait_external_output("output", {since_seq: null});
                const fourth = await ma.wait_external_output("output");
                return {first, second, replay, third, fourth};
            }"#}),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    let result = &reply.structured_content.unwrap()["result"];
    assert_eq!(result["first"]["value"], 11);
    assert_eq!(result["second"]["value"], 22, "{result}");
    assert!(result["first"]["seq"].as_u64().unwrap() < result["second"]["seq"].as_u64().unwrap());
    assert_eq!(result["replay"], result["first"]);
    assert_eq!(result["third"]["value"], 33);
    assert_eq!(result["fourth"]["value"], 44);
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn control_queued_waits_allow_writes_and_other_channels() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let reply = server
        .call(
            "run_script",
            json!({"source": r#"{
                const pending = Promise.all([
                    ma.wait_external_output("output"),
                    ma.wait_external_output("output"),
                ]);
                await ma.write_channel("other", 99);
                const other = await ma.wait_external_output("other");
                await ma.write_channel("output", 11);
                await ma.write_channel("output", 22);
                const [first, second] = await pending;
                return [other.value, first.value, second.value];
            }"#}),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    assert_eq!(
        reply.structured_content.unwrap()["result"],
        json!([99, 11, 22])
    );
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn channel_tools_and_control_share_output_pages() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let write = server
        .call("write_channel", json!({"channel": "events", "value": null}))
        .await?;
    assert_ne!(write.is_error, Some(true), "{write:?}");
    let reply = server
        .call(
            "run_script",
            json!({"source": r#"{
                const first = await ma.wait_external_output("events", {since_seq: 0});
                await ma.write_channel("other", null);
                await ma.write_channel("events", {items: [1, null]});
                const second = await ma.wait_external_output("events");
                const page = await ma.get_external_outputs({channel: "events", limit: 1});
                const next = await ma.get_external_outputs({channel: "events", since_seq: page.latest_seq});
                return {first, second, page, next};
            }"#}),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    let result = &reply.structured_content.unwrap()["result"];
    assert_eq!(result["first"].get("value"), Some(&Value::Null));
    assert_eq!(result["second"]["value"], json!({"items": [1, null]}));
    let mut since = 0;
    for (page, record) in [("page", "first"), ("next", "second")] {
        let tool = server
            .call(
                "get_external_outputs",
                json!({
                    "channel": "events", "limit": 1, "since_seq": since,
                }),
            )
            .await?
            .structured_content
            .unwrap();
        assert_eq!(tool, result[page]);
        assert_eq!(tool["outputs"], json!([result[record]]));
        assert_eq!(tool["dropped"], 0);
        assert!(result[record]["time_ms"].is_u64());
        assert_eq!(tool["latest_seq"], result[record]["seq"]);
        since = tool["latest_seq"].as_u64().unwrap();
    }
    server.stop().await;
    Ok(())
}

#[tokio::test]
async fn channel_tools_and_control_reject_invalid_arguments() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    for (tool, args) in [
        ("write_channel", json!({"channel": "events"})),
        ("write_channel", json!({"channel": 3, "value": null})),
        ("get_external_outputs", json!({"limit": 1.5})),
        ("get_external_outputs", json!({"since_seq": -1})),
    ] {
        assert_eq!(server.call(tool, args).await?.is_error, Some(true));
    }
    let reply = server
        .call(
            "run_script",
            json!({"source": r#"{
                await Promise.allSettled([
                    ma.write_channel(3, null),
                    ma.get_external_outputs({limit: 1.5}),
                    ma.get_external_outputs({since_seq: -1}),
                    ma.wait_external_output("events", {timeout_ms: -1})
                ]);
                return null;
            }"#}),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    let report = reply.structured_content.unwrap();
    let operations = report["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 4);
    for record in operations {
        assert_eq!(record["status"], "failed");
        assert!(record["message"].is_string());
    }
    server.stop().await;
    Ok(())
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
async fn control_reports_config_outcomes_before_any_input() -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let reply = server.call("run_script", json!({"source": r#"{
        const p = await ma.create_patch("Repair");
        const m = await p.add_module("modular_agent_std::script::ScriptModule", {language:"missing"});
        const current = async () => (await p.get_errors()).config_errors[m.id] ?? null;
        const added = await current();
        try { await m.update({configs:{language:"javascript", source:"process("}}); } catch {}
        const stopped = await current();
        await m.set_configs({source:"process() {}"});
        await p.start();
        try { await m.set_configs({source:"process("}); } catch {}
        const running = await current();
        await m.set_configs({source:"process() {}"});
        const repaired = await current();
        await p.stop();
        return {id:m.id, warning:m.spec.warning, added, stopped, running, repaired};
    }"#})).await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    let report = reply.structured_content.unwrap();
    let result = &report["result"];
    assert!(result["warning"].as_str().unwrap().contains("missing"));
    assert!(result["added"].as_str().unwrap().contains("missing"));
    assert!(
        result["stopped"].as_str().unwrap().contains("script.js"),
        "{report}"
    );
    assert_eq!(result["running"], result["stopped"]);
    assert!(result["repaired"].is_null());
    let edits: Vec<_> = report["operations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|op| op["module_id"] == result["id"])
        .collect();
    assert_eq!(
        edits
            .iter()
            .map(|op| op["status"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["partial", "partial", "completed", "partial", "completed"],
        "{report}"
    );
    for (index, key) in [(0, "added"), (1, "stopped"), (3, "running")] {
        assert!(
            edits[index]["message"]
                .as_str()
                .unwrap()
                .contains(result[key].as_str().unwrap())
        );
    }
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
async fn patch_stop_survives_control_deadline() -> anyhow::Result<()> {
    check_interrupted_stop(Interruption::Deadline).await
}

#[tokio::test]
async fn patch_stop_survives_request_cancellation() -> anyhow::Result<()> {
    check_interrupted_stop(Interruption::Cancel).await
}

enum Interruption {
    Deadline,
    Cancel,
}

async fn check_interrupted_stop(interruption: Interruption) -> anyhow::Result<()> {
    let server = TestServer::start().await?;
    let setup = server
        .call(
            "run_script",
            json!({"source": r#"{
                const patch = await ma.create_patch("Slow stop");
                const prefix = "modular_agent_core::channel_module::";
                const input = await patch.add_module(prefix + "ExternalChannelInModule", {name: "input"});
                const script = await patch.add_module("modular_agent_std::script::ScriptModule", {
                    source: `async process(port, x) { await this.output("value", x); }
                             async stop() { await new Promise(() => {}); }`
                });
                const output = await patch.add_module(prefix + "ExternalChannelOutModule", {name: "output"});
                await patch.connect(input, "value", script, "value");
                await patch.connect(script, "value", output, "value");
                await patch.start();
                return { patch: patch.id, script: script.id };
            }"#}),
        )
        .await?;
    assert_ne!(setup.is_error, Some(true), "{setup:?}");
    let ids = &setup.structured_content.unwrap()["result"];
    let id = ids["patch"].as_str().unwrap();
    let script_id = ids["script"].as_str().unwrap();
    assert_echo(&server).await?;

    let mut events = server.ma.subscribe();
    let source = r#"{
        await (await ma.get_patch(x)).stop();
        await ma.create_patch("Never");
    }"#;
    match interruption {
        Interruption::Deadline => {
            let reply = server
                .call(
                    "run_script",
                    json!({"source": source, "input": id, "timeout_ms": 200}),
                )
                .await?;
            assert_eq!(reply.is_error, Some(true));
            let report = reply.structured_content.unwrap();
            assert!(
                report["error"].as_str().unwrap().contains("timed out"),
                "{report}"
            );
            let stop = &report["operations"][1];
            assert_eq!(stop["operation"], "stop_patch");
            assert_eq!(stop["status"], "interrupted");
        }
        Interruption::Cancel => {
            let params = CallToolRequestParams::new("run_script").with_arguments(
                serde_json::from_value(json!({"source": source, "input": id}))?,
            );
            let request = server
                .client
                .send_request_with_option(
                    ClientRequest::CallToolRequest(Request::new(params)),
                    Default::default(),
                )
                .await?;
            // Cancel inside the Script hook. rmcp suppresses the cancelled reply.
            tokio::time::timeout(Duration::from_secs(5), async {
                while !matches!(
                    events.recv().await.unwrap().event,
                    ModularAgentEvent::ModuleStatusChanged { module_id, status: ModuleStatus::Stop }
                        if module_id == script_id
                ) {}
            })
            .await?;
            request.cancel(None).await?;
        }
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if matches!(event.event, ModularAgentEvent::PatchStopped { patch_id } if patch_id == id)
            {
                assert_eq!(event.origin.as_deref(), Some("mcp"));
                break;
            }
        }
    })
    .await
    .expect("interrupted stop did not emit PatchStopped");
    assert!(!server.ma.get_patch_info(id).await.unwrap().running);
    let statuses = server.ma.get_module_statuses(id).await?;
    assert_eq!(statuses.len(), 3);
    assert!(statuses.values().all(|s| *s == ModuleStatus::Init));

    let start = server.call("start_patch", json!({"patch_id": id})).await?;
    assert_ne!(start.is_error, Some(true), "{start:?}");
    assert_echo(&server).await?;
    assert!(server.ma.find_patch_id_by_name("Never").is_none());
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event.event, ModularAgentEvent::PatchStopped { patch_id } if patch_id == id)
        );
    }
    server.stop().await;
    Ok(())
}

async fn assert_echo(server: &TestServer) -> anyhow::Result<()> {
    // Each invocation only sees output produced since it began.
    let reply = server
        .call(
            "run_script",
            json!({"source": r#"{
                await ma.write_channel("input", 123);
                return (await ma.wait_external_output("output")).value;
            }"#}),
        )
        .await?;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    assert_eq!(reply.structured_content.unwrap()["result"], 123);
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
