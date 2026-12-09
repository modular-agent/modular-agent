#![recursion_limit = "256"]
extern crate modular_agent_std;

use modular_agent_core::{test_utils::*, *};
use std::time::Duration;

#[tokio::test]
async fn delay_preserves_context_for_each_stream_item() {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let delay = node(
        &ma,
        &patch,
        "modular_agent_std::time::DelayModule",
        &[("delay", Value::integer(0))],
    )
    .await;
    let probe = node(
        &ma,
        &patch,
        "modular_agent_core::test_utils::TestProbeModule",
        &[],
    )
    .await;
    wire(&ma, &patch, &delay, "value", &probe, "value").await;
    ma.start_patch(&patch).await.unwrap();
    let receiver = probe_receiver(&ma, &probe).await.unwrap();
    let agent = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let module = agent.get_module(&delay).unwrap();
            for n in 0..2 {
                let ctx = scope.context().with_var("item".into(), Value::integer(n));
                module
                    .lock()
                    .await
                    .process_stream(
                        ctx,
                        "value".into(),
                        StreamInput {
                            stream_id: StreamId(1),
                            notification: StreamNotification::Item(Value::integer(n)),
                        },
                    )
                    .await?;
            }
            module
                .lock()
                .await
                .process_stream(
                    scope.context(),
                    "value".into(),
                    StreamInput {
                        stream_id: StreamId(1),
                        notification: StreamNotification::End(StreamOutcome::Succeeded),
                    },
                )
                .await?;
            for n in 0..2 {
                let (ctx, value) = recv_probe_with_timeout(&receiver, Duration::from_secs(5))
                    .await
                    .expect("delayed item");
                assert_eq!(value, Value::integer(n));
                assert_eq!(ctx.get_var("item"), Some(&value));
            }
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .unwrap(),
        ExecutionOutcome::Succeeded
    ));
    ma.quit();
}

#[tokio::test]
async fn collect_requires_a_stream_and_preserves_array_items() {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let id = node(
        &ma,
        &patch,
        "modular_agent_std::execution::CollectModule",
        &[],
    )
    .await;
    ma.start_patch(&patch).await.unwrap();
    for value in [
        Value::integer(1),
        Value::array(im::vector![Value::integer(1)]),
    ] {
        let result = ma
            .get_module(&id)
            .unwrap()
            .lock()
            .await
            .process(ModuleContext::new(), "value".into(), value)
            .await;
        assert!(matches!(result, Err(Error::ExecutionContract(_))));
    }
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&id, "array", EdgePolicy::Wait, 8)?;
            for values in [
                vec![],
                vec![Value::integer(1), Value::integer(2)],
                vec![Value::array(im::vector![
                    Value::integer(3),
                    Value::integer(4)
                ])],
            ] {
                let input = scope.input_stream(&id, "value", EdgePolicy::Wait, 8)?;
                for value in &values {
                    input.send(value.clone()).await?;
                }
                input.finish(StreamOutcome::Succeeded).await?;
                let StreamNotification::Item(actual) = output.recv().await?.notification else {
                    panic!("missing collected array")
                };
                assert_eq!(actual, Value::array(values.into_iter().collect()));
                assert!(matches!(
                    output.recv().await?.notification,
                    StreamNotification::End(StreamOutcome::Succeeded)
                ));
            }
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .unwrap(),
        ExecutionOutcome::Succeeded
    ));
    ma.quit();
}

#[tokio::test]
async fn collect_limits_and_failed_streams_do_not_publish_results() {
    for (limit, count, failed) in [(0, 0, false), (0, 1, false), (1, 2, false), (2, 1, true)] {
        let ma = setup_modular_agent().await;
        let patch = ma.new_patch().unwrap();
        let id = node(
            &ma,
            &patch,
            "modular_agent_std::execution::CollectModule",
            &[("max_values", Value::integer(limit))],
        )
        .await;
        ma.start_patch(&patch).await.unwrap();
        let handle = ma.start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&id, "array", EdgePolicy::Wait, 8)?;
            let input = scope.input_stream(&id, "value", EdgePolicy::Wait, 8)?;
            for i in 0..count { input.send(Value::integer(i)).await?; }
            input.finish(if failed { StreamOutcome::Failed(Error::InvalidValue("test".into())) } else { StreamOutcome::Succeeded }).await?;
            if count == 0 {
                assert!(matches!(output.recv().await?.notification, StreamNotification::Item(v) if v == Value::array_default()));
                assert!(matches!(output.recv().await?.notification, StreamNotification::End(StreamOutcome::Succeeded)));
            } else {
                assert!(output.recv().await.is_err(), "must not emit partial arrays");
            }
            Ok(())
        }).await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .unwrap();
        assert_eq!(matches!(outcome, ExecutionOutcome::Succeeded), count == 0);
        ma.quit();
    }
}

#[tokio::test]
async fn special_operators_reject_streams_and_legacy_names_remain_registered() {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let id = node(
        &ma,
        &patch,
        "modular_agent_std::array::ZipToArrayModule",
        &[],
    )
    .await;
    ma.start_patch(&patch).await.unwrap();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let input = scope.input_stream(&id, "0", EdgePolicy::Wait, 2)?;
            input.send(Value::integer(1)).await?;
            input.finish(StreamOutcome::Succeeded).await
        })
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .unwrap(),
        ExecutionOutcome::Failed(_)
    ));
    assert_eq!(
        ma.get_module_definition("modular_agent_std::array::CollectModule")
            .unwrap()
            .title
            .as_deref(),
        Some("Legacy Collect")
    );
    assert_eq!(
        ma.get_module_definition("modular_agent_std::array::CollectOkModule")
            .unwrap()
            .title
            .as_deref(),
        Some("Legacy Collect Ok")
    );
    ma.quit();
}

#[tokio::test]
async fn collect_separates_streams_and_freezes_each_limit() {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let id = node(
        &ma,
        &patch,
        "modular_agent_std::execution::CollectModule",
        &[("max_values", Value::integer(2))],
    )
    .await;
    ma.start_patch(&patch).await.unwrap();
    let agent = ma.clone();
    let handle = ma.start_execution(&patch, ModuleContext::new(), move |scope| async move {
        let mut output = scope.subscribe_output(&id, "array", EdgePolicy::Wait, 8)?;
        let module = agent.get_module(&id).unwrap();
        let mut module = module.lock().await;
        let deliver = |stream_id, notification| StreamInput { stream_id: StreamId(stream_id), notification };
        module.process_stream(scope.context(), "value".into(), deliver(10, StreamNotification::Item(Value::integer(1)))).await?;
        module.set_config("max_values".into(), Value::integer(0))?;
        // The already-started stream still accepts its second item.
        module.process_stream(scope.context(), "value".into(), deliver(10, StreamNotification::Item(Value::integer(2)))).await?;
        // A different, empty stream uses the new zero limit.
        module.process_stream(scope.context(), "value".into(), deliver(11, StreamNotification::End(StreamOutcome::Succeeded))).await?;
        module.process_stream(scope.context(), "value".into(), deliver(10, StreamNotification::End(StreamOutcome::Succeeded))).await?;
        drop(module);
        let empty = output.recv().await?;
        assert!(matches!(empty.notification, StreamNotification::Item(v) if v == Value::array_default()));
        let empty_end = output.recv().await?;
        assert_eq!(empty_end.stream_id, empty.stream_id);
        assert!(matches!(empty_end.notification, StreamNotification::End(StreamOutcome::Succeeded)));
        let full = output.recv().await?;
        assert_ne!(empty.stream_id, full.stream_id);
        assert!(matches!(full.notification, StreamNotification::Item(v) if v == Value::array(im::vector![Value::integer(1), Value::integer(2)])));
        assert!(matches!(output.recv().await?.notification, StreamNotification::End(StreamOutcome::Succeeded)));
        Ok(())
    }).await.unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .unwrap(),
        ExecutionOutcome::Succeeded
    ));
    // Negative limits are rejected when constructing the module, before input.
    let mut spec = ma
        .new_module_spec("modular_agent_std::execution::CollectModule")
        .unwrap();
    spec.configs
        .as_mut()
        .unwrap()
        .set("max_values".into(), Value::integer(-1));
    assert!(ma.add_module(patch, spec).await.is_err());
    ma.quit();
}

async fn node(ma: &ModularAgent, patch: &str, name: &str, configs: &[(&str, Value)]) -> String {
    let mut spec = ma.get_module_definition(name).unwrap().to_spec();
    for (key, value) in configs {
        spec.configs
            .as_mut()
            .unwrap()
            .set((*key).into(), value.clone());
    }
    ma.add_module(patch.into(), spec).await.unwrap()
}

async fn wire(ma: &ModularAgent, patch: &str, source: &str, port: &str, target: &str, input: &str) {
    ma.add_connection(
        patch,
        ConnectionSpec {
            source: source.into(),
            source_handle: port.into(),
            target: target.into(),
            target_handle: input.into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

async fn setup(each: bool, policy: &str) -> (ModularAgent, String, String, ProbeReceiver) {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let name = if each { "ForEachModule" } else { "RunModule" };
    let run = node(
        &ma,
        &patch,
        &format!("modular_agent_std::execution::{name}"),
        &[("policy", Value::string(policy))],
    )
    .await;
    let delay = node(
        &ma,
        &patch,
        "modular_agent_std::time::DelayModule",
        &[("delay_path", Value::string("delay_ms"))],
    )
    .await;
    let get = node(
        &ma,
        &patch,
        "modular_agent_std::data::GetValueModule",
        &[("key", Value::string("value"))],
    )
    .await;
    let ret = node(
        &ma,
        &patch,
        "modular_agent_std::execution::SubflowReturnModule",
        &[],
    )
    .await;
    let probe = node(
        &ma,
        &patch,
        "modular_agent_core::test_utils::TestProbeModule",
        &[],
    )
    .await;
    wire(&ma, &patch, &run, "body", &delay, "value").await;
    wire(&ma, &patch, &delay, "value", &get, "value").await;
    wire(&ma, &patch, &get, "value", &ret, "value").await;
    wire(&ma, &patch, &run, "result", &probe, "value").await;
    ma.start_patch(&patch).await.unwrap();
    let receiver = probe_receiver(&ma, &probe).await.unwrap();
    (ma, patch, run, receiver)
}

fn item(label: &str, delay: i64) -> Value {
    Value::object(
        im::hashmap! { "value".into()=>Value::string(label), "delay_ms".into()=>Value::integer(delay) },
    )
}

async fn send(ma: &ModularAgent, run: &str, value: Value) {
    ma.get_module(run)
        .unwrap()
        .lock()
        .await
        .process(ModuleContext::new(), "value".into(), value)
        .await
        .unwrap();
}

async fn receive(probe: &ProbeReceiver) -> Value {
    recv_probe_with_timeout(probe, Duration::from_secs(5))
        .await
        .expect("execution result")
        .1
}

#[tokio::test]
async fn run_sequential_and_parallel_order() {
    for (policy, expected) in [("sequential", ["A", "B"]), ("parallel", ["B", "A"])] {
        let (ma, patch, run, probe) = setup(false, policy).await;
        send(&ma, &run, item("A", 200)).await;
        send(&ma, &run, item("B", 1)).await;
        for label in expected {
            assert_eq!(
                receive(&probe).await,
                Value::array(im::vector![Value::string(label)])
            );
        }
        ma.stop_patch(&patch).await.unwrap();
        ma.quit();
    }
}

#[tokio::test]
async fn for_each_preserves_input_order_and_empty_array() {
    let (ma, patch, run, probe) = setup(true, "sequential").await;
    send(
        &ma,
        &run,
        Value::array(im::vector![item("A", 200), item("B", 1), item("C", 1)]),
    )
    .await;
    assert_eq!(
        receive(&probe).await,
        Value::array(im::vector![
            Value::string("A"),
            Value::string("B"),
            Value::string("C")
        ])
    );
    send(&ma, &run, Value::array(im::vector![])).await;
    assert_eq!(receive(&probe).await, Value::array(im::vector![]));
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn latest_cancels_old_request() {
    let (ma, patch, run, probe) = setup(false, "latest").await;
    send(&ma, &run, item("A", 300)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    send(&ma, &run, item("B", 1)).await;
    assert_eq!(
        receive(&probe).await,
        Value::array(im::vector![Value::string("B")])
    );
    assert!(
        recv_probe_with_timeout(&probe, Duration::from_millis(400))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn stop_cancels_delayed_result() {
    let (ma, patch, run, probe) = setup(false, "sequential").await;
    send(&ma, &run, item("A", 1000)).await;
    tokio::time::timeout(Duration::from_secs(2), ma.stop_patch(&patch))
        .await
        .unwrap()
        .unwrap();
    assert!(
        recv_probe_with_timeout(&probe, Duration::from_millis(50))
            .await
            .is_err()
    );
    ma.quit();
}

#[tokio::test]
async fn ignore_while_running_keeps_first_request() {
    let (ma, patch, run, probe) = setup(false, "ignore_while_running").await;
    send(&ma, &run, item("A", 200)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    send(&ma, &run, item("B", 1)).await;
    assert_eq!(
        receive(&probe).await,
        Value::array(im::vector![Value::string("A")])
    );
    assert!(
        recv_probe_with_timeout(&probe, Duration::from_millis(100))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn sample_patches_roundtrip_and_resolve_new_runtime_ids() {
    let ma = setup_modular_agent().await;
    for json in [
        include_str!("../../../examples/execution/.modular_agent/patches/run-policies.json"),
        include_str!("../../../examples/execution/.modular_agent/patches/for-each.json"),
    ] {
        let patch = ma.add_patch(PatchSpec::from_json(json).unwrap()).unwrap();
        ma.start_patch(&patch).await.unwrap();
        let spec = ma.get_patch_spec(&patch).await.unwrap();
        let saved = spec.to_json().unwrap();
        let copy = ma.add_patch(PatchSpec::from_json(&saved).unwrap()).unwrap();
        ma.start_patch(&copy).await.unwrap();
        let copied = ma.get_patch_spec(&copy).await.unwrap();
        for node in copied
            .modules
            .iter()
            .filter(|m| m.def_name.ends_with("RunModule") || m.def_name.ends_with("ForEachModule"))
        {
            assert!(!spec.modules.iter().any(|m| m.id == node.id));
            ma.resolve_output_subflow(
                &node.id,
                "body",
                "modular_agent_std::execution::SubflowReturnModule",
                1,
                1024,
            )
            .unwrap();
        }
        ma.stop_patch(&patch).await.unwrap();
        ma.stop_patch(&copy).await.unwrap();
    }
    ma.quit();
}

#[tokio::test]
async fn ports_are_unified_but_invalid_graphs_are_rejected() {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let run = node(&ma, &patch, "modular_agent_std::execution::RunModule", &[]).await;
    let display = node(
        &ma,
        &patch,
        "modular_agent_std::display::DisplayValueModule",
        &[],
    )
    .await;
    assert!(
        ma.add_connection(
            &patch,
            ConnectionSpec {
                source: run.clone(),
                source_handle: "body".into(),
                target: display.clone(),
                target_handle: "value".into(),
                ..Default::default()
            }
        )
        .await
        .is_ok()
    );
    assert!(
        ma.resolve_output_subflow(
            &run,
            "body",
            "modular_agent_std::execution::SubflowReturnModule",
            1,
            10
        )
        .is_err()
    );
    ma.remove_connection(
        &patch,
        &ConnectionSpec {
            source: run.clone(),
            source_handle: "body".into(),
            target: display,
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let delay = node(&ma, &patch, "modular_agent_std::time::DelayModule", &[]).await;
    wire(&ma, &patch, &run, "body", &delay, "value").await;
    wire(&ma, &patch, &delay, "value", &delay, "value").await;
    assert!(
        ma.resolve_output_subflow(
            &run,
            "body",
            "modular_agent_std::execution::SubflowReturnModule",
            1,
            10
        )
        .is_err()
    );
    let definition = ma
        .get_module_definition("modular_agent_std::execution::RunModule")
        .unwrap();
    let mut json = serde_json::to_value(&definition).unwrap();
    assert!(json.get("port_modes").is_none());
    json["port_modes"] = serde_json::json!({"outputs": {"body": "stream"}});
    let restored: ModuleDefinition = serde_json::from_value(json).unwrap();
    assert_eq!(restored.outputs, definition.outputs);
    ma.quit();
}

#[tokio::test]
async fn filtered_stream_finishes_with_an_empty_result() {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let run = node(
        &ma,
        &patch,
        "modular_agent_std::execution::ForEachModule",
        &[],
    )
    .await;
    let filter = node(
        &ma,
        &patch,
        "modular_agent_std::filter::IfModule",
        &[("cond", Value::string("> 10"))],
    )
    .await;
    let ret = node(
        &ma,
        &patch,
        "modular_agent_std::execution::SubflowReturnModule",
        &[],
    )
    .await;
    let probe = node(
        &ma,
        &patch,
        "modular_agent_core::test_utils::TestProbeModule",
        &[],
    )
    .await;
    wire(&ma, &patch, &run, "body", &filter, "value").await;
    wire(&ma, &patch, &filter, "t", &ret, "value").await;
    wire(&ma, &patch, &run, "result", &probe, "value").await;
    ma.start_patch(&patch).await.unwrap();
    let receiver = probe_receiver(&ma, &probe).await.unwrap();
    send(
        &ma,
        &run,
        Value::array(im::vector![Value::integer(1), Value::integer(2)]),
    )
    .await;
    assert_eq!(receive(&receiver).await, Value::array(im::vector![]));
    send(
        &ma,
        &run,
        Value::array(im::vector![Value::integer(1), Value::integer(20)]),
    )
    .await;
    assert_eq!(
        receive(&receiver).await,
        Value::array(im::vector![Value::integer(20)])
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn failed_item_does_not_publish_partial_results_and_next_request_runs() {
    let (ma, patch, run, probe) = setup(true, "sequential").await;
    send(
        &ma,
        &run,
        Value::array(im::vector![item("bad", -1), item("slow", 500)]),
    )
    .await;
    send(&ma, &run, Value::array(im::vector![item("ok", 1)])).await;
    assert_eq!(
        receive(&probe).await,
        Value::array(im::vector![Value::string("ok")])
    );
    assert!(
        recv_probe_with_timeout(&probe, Duration::from_millis(550))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn deleting_caller_cancels_active_work() {
    let (ma, patch, run, probe) = setup(false, "sequential").await;
    send(&ma, &run, item("A", 300)).await;
    tokio::time::timeout(Duration::from_secs(2), ma.remove_module(&patch, &run))
        .await
        .unwrap()
        .unwrap();
    assert!(
        recv_probe_with_timeout(&probe, Duration::from_millis(350))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn full_queue_preserves_reject_and_drop_oldest_admission() {
    for (admission, last) in [("reject", "B"), ("drop_oldest", "C")] {
        let (ma, patch, run, probe) = setup(false, "sequential").await;
        ma.stop_patch(&patch).await.unwrap();
        ma.update_module_spec(
            &run,
            &serde_json::json!({"configs":{"capacity":1,"admission":admission}}),
        )
        .await
        .unwrap();
        ma.start_patch(&patch).await.unwrap();
        send(&ma, &run, item("A", 300)).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        send(&ma, &run, item("B", 1)).await;
        tokio::time::timeout(Duration::from_millis(100), send(&ma, &run, item("C", 1)))
            .await
            .expect("admission must not wait for A");
        assert_eq!(
            receive(&probe).await,
            Value::array(im::vector![Value::string("A")])
        );
        assert_eq!(
            receive(&probe).await,
            Value::array(im::vector![Value::string(last)])
        );
        assert!(
            recv_probe_with_timeout(&probe, Duration::from_millis(50))
                .await
                .is_err()
        );
        ma.stop_patch(&patch).await.unwrap();
        ma.quit();
    }
}

#[tokio::test]
async fn completion_order_is_configurable_after_restart() {
    let (ma, patch, run, probe) = setup(true, "sequential").await;
    ma.stop_patch(&patch).await.unwrap();
    ma.update_module_spec(&run, &serde_json::json!({"configs":{"order":"completion"}}))
        .await
        .unwrap();
    ma.start_patch(&patch).await.unwrap();
    send(
        &ma,
        &run,
        Value::array(im::vector![item("A", 200), item("B", 1)]),
    )
    .await;
    assert_eq!(
        receive(&probe).await,
        Value::array(im::vector![Value::string("B"), Value::string("A")])
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn instance_release_does_not_cancel_independent_requests() {
    let (ma, patch, run, probe) = setup(false, "parallel").await;
    ma.set_instance_release_timeout(Duration::ZERO);
    let frame = ma.add_frame(&patch, FrameSpec::default()).await.unwrap();
    let instance = ma.create_scoped_instance(&patch, &frame).await.unwrap();
    ma.get_module(&run)
        .unwrap()
        .lock()
        .await
        .process(
            instance.enter(&ModuleContext::new()),
            "value".into(),
            item("instance", 300),
        )
        .await
        .unwrap();
    drop(instance);
    send(&ma, &run, item("independent", 1)).await;
    assert_eq!(
        receive(&probe).await,
        Value::array(im::vector![Value::string("independent")])
    );
    assert!(
        recv_probe_with_timeout(&probe, Duration::from_millis(350))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn latest_suppresses_results_waiting_at_a_busy_consumer() {
    let (ma, patch, run, probe) = setup(false, "latest").await;
    let spec = ma.get_patch_spec(&patch).await.unwrap();
    let target = spec
        .modules
        .iter()
        .find(|m| m.def_name.ends_with("TestProbeModule"))
        .unwrap();
    let module = ma.get_module(&target.id).unwrap();
    let locked = module.lock().await;
    send(&ma, &run, item("A", 1)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    send(&ma, &run, item("B", 1)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(locked);
    assert_eq!(
        receive(&probe).await,
        Value::array(im::vector![Value::string("B")])
    );
    assert!(
        recv_probe_with_timeout(&probe, Duration::from_millis(100))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn each_request_preserves_its_context_at_the_value_boundary() {
    let (ma, patch, run, probe) = setup(false, "sequential").await;
    for label in ["first", "second"] {
        let ctx = ModuleContext::new();
        ma.get_module(&run)
            .unwrap()
            .lock()
            .await
            .process(ctx.clone(), "value".into(), item(label, 1))
            .await
            .unwrap();
        let (output, value) = recv_probe_with_timeout(&probe, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(output.id(), ctx.id());
        assert!(output.execution().is_none());
        assert_eq!(value, Value::array(im::vector![Value::string(label)]));
    }
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}
