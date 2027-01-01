use super::patch::{Event::*, *};
use modular_agent_core::{Error, ModularAgentEvent, ModuleContext, Value, value_object};
use modular_agent_javascript::JavaScriptInterpreter;
use serde_json::json;
use std::sync::Arc;
use tokio::time::{Duration, timeout};

const SCRIPT: &str = "modular_agent_std::script::ScriptModule";

async fn patch() -> Patch {
    let p = Patch::new().await;
    JavaScriptInterpreter::register(&p.ma);
    p
}

async fn add(p: &Patch, source: &str) -> String {
    let id = p.add(SCRIPT, None).await;
    p.ma.update_module_spec(&id, &json!({"configs": {"source": source}}))
        .await
        .unwrap();
    p.wire(&p.input, "value", &id, "value", None).await;
    id
}

async fn error(errors: &mut Log, index: usize) -> String {
    errors.expect(index, [Start]).await;
    let (_, Item(Value::Error(e))) = errors.next().await else {
        panic!("expected error");
    };
    errors.expect(index, [End]).await;
    e.to_string()
}

#[tokio::test]
async fn acknowledged_edit_restarts_script_before_next_input() {
    let p = patch().await;
    let id = add(
        &p,
        "start() { this.n = 0; } process() { return this.output('value', ++this.n); }",
    )
    .await;
    let mut out = p.record(&id, "value").await;
    p.start().await;
    for i in 0..2 {
        p.single(Value::integer(0)).await;
        out.expect(i, framed([Value::integer(i as i64 + 1)])).await;
    }
    let edit = |source: &str| {
        p.ma.apply_module_configs(
            id.clone(),
            serde_json::from_value(json!({"source": source})).unwrap(),
        )
    };
    edit("process(").await.unwrap_err();
    assert!(p.ma.get_module_config_errors(None).contains_key(&id));
    edit("start() { this.n = 40; } process() { return this.output('value', ++this.n); }")
        .await
        .unwrap();
    assert!(p.ma.get_module_config_errors(None).is_empty());
    p.single(Value::integer(0)).await;
    out.expect(2, framed([Value::integer(41)])).await;
    p.stop().await;
}

#[tokio::test]
async fn forwarding_preserves_the_number_variant() {
    let p = patch().await;
    let id = add(
        &p,
        r#"async process(port, x) { await this.output("sum", x); }"#,
    )
    .await;
    p.ma.update_module_spec(&id, &json!({"configs": {"outputs": ["sum"]}}))
        .await
        .unwrap();
    let mut out = p.record(&id, "sum").await;
    let mut errors = p.record(&id, "err").await;
    p.start().await;
    for (i, n) in [1.0, 1.5, 1e20].into_iter().enumerate() {
        p.single(Value::Number(n)).await;
        out.expect(i, [Start]).await;
        let (_, item) = out.next().await;
        assert!(matches!(item, Item(Value::Number(v)) if v == n), "{item:?}");
        out.expect(i, [End]).await;
    }
    p.stop().await;
    errors.assert_empty();
}

#[tokio::test]
async fn computed_unsafe_integer_is_rejected() {
    let p = patch().await;
    let id = add(
        &p,
        r#"async process(port, x) { await this.output("value", x * 1e20); }"#,
    )
    .await;
    let mut out = p.record(&id, "value").await;
    let mut errors = p.record(&id, "err").await;
    p.start().await;
    p.single(Value::Number(1.0)).await;
    let message = error(&mut errors, 0).await;
    assert!(message.contains("Unsafe integer Number"), "{message}");
    p.stop().await;
    out.assert_empty();
}

#[tokio::test]
async fn default_forwards_shared_values() {
    let p = patch().await;
    let id = p.add(SCRIPT, None).await;
    p.wire(&p.input, "value", &id, "value", None).await;
    let mut out = p.record(&id, "value").await;
    p.start().await;
    let text = Arc::new("shared".to_string());
    p.single(Value::String(text.clone())).await;
    out.expect(0, [Start]).await;
    let (_, Item(Value::String(result))) = out.next().await else {
        panic!("expected string")
    };
    assert!(Arc::ptr_eq(&text, &result));
    out.expect(0, [End]).await;

    let object = value_object! { "payload" => Value::String(text) };
    p.single(Value::Object(object.clone())).await;
    out.expect(1, [Start]).await;
    let (_, Item(Value::Object(result))) = out.next().await else {
        panic!("expected object")
    };
    assert!(object.ptr_eq(&result));
    out.expect(1, [End]).await;
    p.stop().await;
}

#[tokio::test]
async fn named_ports_ignore_returns_and_share_state_only_within_one_instance() {
    let p = patch().await;
    let reset = p.add(EXT_IN, None).await;
    let mut logs = Vec::new();
    for _ in 0..2 {
        let id = add(
            &p,
            r#"start() { this.n = 0; }
        async process(port, x) {
            if (port === "reset") {
                this.n = 0;
                await this.output("sum", 0);
                return 999;
            }
            if (x === null) return 777;
            this.n += x;
            await Promise.all([
                this.output("sum", this.n),
                this.output("echo", x)
            ]);
            return () => this.n;
        }"#,
        )
        .await;
        p.ma.update_module_spec(
            &id,
            &json!({"configs":{
                "inputs": ["value","reset"], "outputs": ["sum","echo"]
            }}),
        )
        .await
        .unwrap();
        p.wire(&reset, "value", &id, "reset", None).await;
        logs.push((
            id.clone(),
            p.record(&id, "sum").await,
            p.record(&id, "echo").await,
            p.record(&id, "err").await,
        ));
    }
    p.start().await;
    p.single(Value::integer(3)).await;
    for (_, sum, echo, _) in &mut logs {
        sum.expect(0, framed([Value::integer(3)])).await;
        echo.expect(0, framed([Value::integer(3)])).await;
    }
    p.ma.stop_module(&logs[0].0).await.unwrap();
    p.ma.start_module(&logs[0].0).await.unwrap();
    p.single(Value::integer(4)).await;
    for ((_, sum, echo, _), expected) in logs.iter_mut().zip([4, 7]) {
        sum.expect(1, framed([Value::integer(expected)])).await;
        echo.expect(1, framed([Value::integer(4)])).await;
    }
    // Different wires have independent queues. Wait for reset on both.
    p.single_from(&reset, Value::Unit).await;
    for (_, sum, _, _) in &mut logs {
        sum.expect(2, framed([Value::integer(0)])).await;
    }
    p.single(Value::Unit).await;
    p.single(Value::integer(5)).await;
    for (_, mut sum, mut echo, mut err) in logs {
        sum.expect(3, framed([Value::integer(5)])).await;
        echo.expect(2, framed([Value::integer(5)])).await;
        sum.assert_empty();
        echo.assert_empty();
        err.assert_empty();
    }
    p.stop().await;
}

#[tokio::test]
async fn start_process_and_stop_share_the_receiver_even_without_inputs() {
    let p = patch().await;
    let id = add(
        &p,
        r#"async start() {
            this.count = await Promise.resolve(10);
            this.saved = this.output;
        }
        increment(value) { this.count += value; }
        async process(port, value) {
            if (port !== "value") throw Error("wrong port");
            this.increment(value);
            try { await this.saved("value", -1); }
            catch (e) { await this.output("value", this.count); }
        }
        async stop() { await this.output("value", -this.count); }"#,
    )
    .await;
    let mut out = p.record(&id, "value").await;
    p.start().await;
    p.single(Value::integer(2)).await;
    out.expect(0, framed([Value::integer(12)])).await;
    // Delivery can precede the JS continuation after await this.output().
    // Wait for process() to release the module before stopping it.
    p.ma.get_module_spec(&id).await.unwrap();
    p.ma.stop_module(&id).await.unwrap();
    out.expect(1, framed([Value::integer(-12)])).await;
    p.ma.start_module(&id).await.unwrap();
    // The module loop can still be starting. Wait for it to release the
    // module lock before requesting a normal stop without an input.
    p.ma.get_module_spec(&id).await.unwrap();
    p.ma.stop_module(&id).await.unwrap();
    out.expect(2, framed([Value::integer(-10)])).await;
    p.stop().await;
}

#[tokio::test]
async fn a_stuck_stop_hook_cannot_block_shutdown_or_restart() {
    let p = patch().await;
    let id = add(
        &p,
        r#"process(port, value) { return this.output(port, value); }
        async stop() { await new Promise(() => {}); }"#,
    )
    .await;
    let mut out = p.record(&id, "value").await;
    p.start().await;
    p.single(Value::integer(1)).await;
    out.expect(0, framed([Value::integer(1)])).await;
    p.ma.get_module_spec(&id).await.unwrap();
    let error = timeout(LIMIT, p.ma.stop_module(&id))
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, Error::Timeout(_)), "{error}");
    p.ma.update_module_spec(
        &id, &json!({"configs": {"source": "process(port, value) { return this.output(port, value); }"}}),
    ).await.unwrap();
    p.ma.start_module(&id).await.unwrap();
    p.single(Value::integer(2)).await;
    out.expect(1, framed([Value::integer(2)])).await;
    p.stop().await;
}

#[tokio::test]
async fn changing_source_discards_state_and_releases_the_old_input() {
    let p = patch().await;
    let id = add(
        &p,
        r#"async process(port, x) {
        this.saved = x;
        await this.output("value", true);
    }"#,
    )
    .await;
    let mut out = p.record(&id, "value").await;
    p.start().await;
    let text = Arc::new("retained".to_string());
    let weak = Arc::downgrade(&text);
    p.single(Value::object(value_object! {"data" => Value::String(text)}))
        .await;
    out.expect(0, framed([Value::Boolean(true)])).await;
    assert!(weak.upgrade().is_some());
    p.ma.update_module_spec(
        &id,
        &json!({"configs": {
            "source": "async process() { await this.output('value', typeof this.saved); }"
        }}),
    )
    .await
    .unwrap();
    assert!(weak.upgrade().is_none());
    p.single(Value::Unit).await;
    out.expect(1, framed([Value::string("undefined")])).await;
    p.stop().await;
}

#[tokio::test]
async fn rejected_settings_never_run_stale_code_and_can_be_fixed() {
    let p = patch().await;
    let id = add(
        &p,
        "async process(port, x) { await this.output('value', x); }",
    )
    .await;
    let mut errors = p.record(&id, "err").await;
    let mut out = p.record(&id, "value").await;
    p.start().await;
    for (i, configs) in [
        json!({"source": "async process() {\n const v = ;\n}"}),
        json!({"inputs":["value","value"]}),
        json!({"inputs":[""]}),
        json!({"inputs":["config:source"]}),
        json!({"inputs":["value"],"outputs":["err"]}),
        json!({"outputs":["value"],"language":"missing"}),
    ]
    .into_iter()
    .enumerate()
    {
        let e =
            p.ma.update_module_spec(&id, &json!({"configs": configs}))
                .await
                .unwrap_err();
        assert!(matches!(e, Error::InvalidConfig(_)), "{e}");
        assert_eq!(p.ma.get_module_config_errors(None)[&id], e.to_string());
        if i == 0 {
            assert!(e.to_string().contains("script.js:2:"), "{e}");
        }
        p.single(Value::integer(1)).await;
        assert_eq!(error(&mut errors, i).await, e.to_string());
    }
    p.ma.update_module_spec(
        &id,
        &json!({"configs":{
            "language":"javascript", "source":"async process(port, x) { await this.output('value', x * 2); }"
        }}),
    )
    .await
    .unwrap();
    p.single(Value::integer(2)).await;
    out.expect(0, framed([Value::integer(4)])).await;
    p.stop().await;
}

#[tokio::test]
async fn failures_include_user_line_and_reset_only_uncaught_state() {
    let p = patch().await;
    let id = add(
        &p,
        r#"async process(port, x) {
        this.n = (this.n ?? 0) + 1;
        if (x === 1) throw Error("oops");
        if (x === 2) await this.output("missing", x);
        if (x === 3) await this.create_patch("forbidden");
        if (x === 4) await Promise.reject(Error("bad script.js:99:1"));
        if (x === 5) throw "plain reason";
        try { await this.output("err", x); }
        catch (e) { await this.output("value", this.n); }
    }"#,
    )
    .await;
    let mut out = p.record(&id, "value").await;
    let mut errors = p.record(&id, "err").await;
    p.start().await;
    for (i, reason) in ["oops", "missing", "not a function", "bad script.js:99:1"]
        .into_iter()
        .enumerate()
    {
        for n in 1..=2 {
            p.single(Value::Unit).await;
            out.expect(i * 2 + n - 1, framed([Value::integer(n as i64)]))
                .await;
        }
        p.single(Value::integer(i as i64 + 1)).await;
        let e = error(&mut errors, i).await;
        assert!(
            e.contains(reason) && e.contains(&format!("script.js:{}:", i + 3)),
            "{e}"
        );
    }
    p.single(Value::integer(5)).await;
    let e = error(&mut errors, 4).await;
    assert!(e.contains("script.js") && e.contains("plain reason"), "{e}");
    p.stop().await;
}

#[tokio::test]
async fn stopping_drops_a_blocked_send_before_restart() {
    let p = patch().await;
    let id = add(
        &p,
        r#"async process(port, x) {
        this.n = (this.n ?? 0) + 1;
        for (const value of x) await this.output("value", value);
        await this.output("value", this.n);
    }"#,
    )
    .await;
    let (probe, mut out) = p.probe(&id, "value", Operation::Record, Some(1)).await;
    let resume = p.pause_at_two(&probe).await;
    p.ma.set_stall_threshold(Duration::from_millis(5));
    let mut stalled = p.ma.subscribe_to_event(|e| match e.event {
        ModularAgentEvent::DeliveryStalled { .. } => Some(()),
        _ => None,
    });
    p.start().await;
    p.single(super::array(&[2, 3, 4])).await;
    timeout(LIMIT, stalled.recv()).await.unwrap().unwrap();
    timeout(LIMIT, p.ma.stop_module(&id))
        .await
        .unwrap()
        .unwrap();
    resume.send(()).unwrap();
    out.expect(0, framed([Value::integer(2)])).await;
    out.expect(1, framed([Value::integer(3)])).await;
    p.ma.start_module(&id).await.unwrap();
    p.single(super::array(&[])).await;
    out.expect(2, framed([Value::integer(1)])).await;
    p.stop().await;
    out.assert_empty();
}

#[tokio::test]
async fn stop_and_flow_abort_interrupt_cpu_and_pending_promises() {
    for wait in ["for (;;) {}", "await new Promise(() => {})"] {
        for stop in [true, false] {
            let p = patch().await;
            let id = add(
                &p,
                &format!(
                    r#"async process(port, x) {{
                this.n = (this.n ?? 0) + 1;
                if (x) {{
                    this.saved = x.key;
                    {wait}
                }}
                await this.output("value", this.n);
            }}"#
                ),
            )
            .await;
            let mut out = p.record(&id, "value").await;
            p.start().await;
            let ctx = ModuleContext::new();
            let text = Arc::new("payload".to_string());
            let weak = Arc::downgrade(&text);
            p.ma.send_module_out(
                p.input.clone(),
                ctx.clone(),
                "value".into(),
                Value::object(value_object! { "key" => Value::String(text) }),
            )
            .await
            .unwrap();
            // The lazy read of x.key holds a second reference in the VM.
            // Wait for the script itself, not just delivery to its queue.
            timeout(LIMIT, async {
                while weak.strong_count() < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            if stop {
                timeout(LIMIT, p.ma.stop_module(&id))
                    .await
                    .unwrap()
                    .unwrap();
                p.ma.start_module(&id).await.unwrap();
            } else {
                assert!(p.ma.abort_context(ctx.id()));
            }
            p.single(Value::Unit).await;
            out.expect(0, framed([Value::integer(1)])).await;
            timeout(LIMIT, async {
                while weak.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            p.stop().await;
            out.assert_empty();
        }
    }
}
