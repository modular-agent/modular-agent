#![recursion_limit = "256"]
extern crate modular_agent_std;

mod events_patch;

use modular_agent_core::{test_utils::*, *};
use std::time::Duration;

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

async fn setup(name: &str, configs: &[(&str, Value)]) -> (ModularAgent, String, String) {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let module = node(
        &ma,
        &patch,
        &format!("modular_agent_std::events::{name}Module"),
        configs,
    )
    .await;
    ma.start_patch(&patch).await.unwrap();
    (ma, patch, module)
}

async fn deliver(
    ma: &ModularAgent,
    id: &str,
    scope: &ExecutionScope,
    port: &str,
    stream: u64,
    notification: StreamNotification,
) -> Result<()> {
    ma.get_module(id)
        .unwrap()
        .lock()
        .await
        .process_stream(
            scope.context(),
            port.into(),
            StreamInput {
                stream_id: StreamId(stream),
                notification,
            },
        )
        .await
}

async fn item(
    ma: &ModularAgent,
    id: &str,
    scope: &ExecutionScope,
    port: &str,
    stream: u64,
    value: Value,
) -> Result<()> {
    deliver(ma, id, scope, port, stream, StreamNotification::Item(value)).await
}

async fn end(
    ma: &ModularAgent,
    id: &str,
    scope: &ExecutionScope,
    port: &str,
    stream: u64,
) -> Result<()> {
    deliver(
        ma,
        id,
        scope,
        port,
        stream,
        StreamNotification::End(StreamOutcome::Succeeded),
    )
    .await
}

async fn value(output: &mut StreamReceiver) -> Value {
    match output.recv().await.unwrap().notification {
        StreamNotification::Item(v) => v,
        other => panic!("expected value, got {other:?}"),
    }
}

async fn ended(output: &mut StreamReceiver) {
    assert!(matches!(
        output.recv().await.unwrap().notification,
        StreamNotification::End(StreamOutcome::Succeeded)
    ));
}

async fn succeeded(handle: ExecutionHandle) {
    let outcome = tokio::time::timeout(Duration::from_secs(5), handle.wait())
        .await
        .unwrap();
    assert!(
        matches!(outcome, ExecutionOutcome::Succeeded),
        "{outcome:?}"
    );
}

fn array(values: &[i64]) -> Value {
    Value::array(values.iter().copied().map(Value::integer).collect())
}

#[tokio::test(start_paused = true)]
async fn debounce_resets_deadline_and_flushes_before_end() {
    let (ma, patch, id) = setup("Debounce", &[("interval", Value::string("100ms"))]).await;
    let agent = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
            item(&agent, &id, &scope, "value", 1, Value::integer(1)).await?;
            tokio::time::advance(Duration::from_millis(90)).await;
            item(&agent, &id, &scope, "value", 1, Value::integer(2)).await?;
            assert!(
                tokio::time::timeout(Duration::from_millis(99), output.recv())
                    .await
                    .is_err()
            );
            tokio::time::advance(Duration::from_millis(1)).await;
            assert_eq!(value(&mut output).await, Value::integer(2));
            item(&agent, &id, &scope, "value", 1, Value::integer(3)).await?;
            end(&agent, &id, &scope, "value", 1).await?;
            assert_eq!(value(&mut output).await, Value::integer(3));
            ended(&mut output).await;
            Ok(())
        })
        .await
        .unwrap();
    succeeded(handle).await;
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test(start_paused = true)]
async fn throttle_is_leading_only_and_sample_keeps_fixed_cadence() {
    for name in ["Throttle", "Sample"] {
        let (ma, patch, id) = setup(name, &[("interval", Value::string("100ms"))]).await;
        let agent = ma.clone();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
                item(&agent, &id, &scope, "value", 1, Value::integer(1)).await?;
                if name == "Throttle" {
                    assert_eq!(value(&mut output).await, Value::integer(1));
                }
                tokio::time::advance(Duration::from_millis(50)).await;
                item(&agent, &id, &scope, "value", 1, Value::integer(2)).await?;
                tokio::time::advance(Duration::from_millis(50)).await;
                if name == "Sample" {
                    assert_eq!(value(&mut output).await, Value::integer(2));
                }
                tokio::time::advance(Duration::from_millis(50)).await;
                item(&agent, &id, &scope, "value", 1, Value::integer(3)).await?;
                if name == "Sample" {
                    tokio::time::advance(Duration::from_millis(50)).await;
                }
                assert_eq!(value(&mut output).await, Value::integer(3));
                item(&agent, &id, &scope, "value", 1, Value::integer(4)).await?;
                end(&agent, &id, &scope, "value", 1).await?;
                ended(&mut output).await;
                Ok(())
            })
            .await
            .unwrap();
        succeeded(handle).await;
        ma.stop_patch(&patch).await.unwrap();
        ma.quit();
    }
}

#[tokio::test]
async fn distinct_and_accumulate_state_lifetimes() {
    for name in ["DistinctUntilChanged", "Accumulate"] {
        for instance in [false, true] {
            let (ma, patch, id) = setup(
                name,
                &[(
                    "state_scope",
                    Value::string(if instance { "instance" } else { "stream" }),
                )],
            )
            .await;
            for execution in 0..2 {
                let agent = ma.clone();
                let id = id.clone();
                let handle = ma
                    .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                        let mut output =
                            scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
                        item(&agent, &id, &scope, "value", 1, Value::integer(7)).await?;
                        item(&agent, &id, &scope, "value", 1, Value::integer(7)).await?;
                        end(&agent, &id, &scope, "value", 1).await?;
                        if name == "Accumulate" {
                            let offset = if instance { execution * 2 } else { 0 };
                            assert_eq!(value(&mut output).await, Value::integer(offset + 1));
                            assert_eq!(value(&mut output).await, Value::integer(offset + 2));
                        } else if !instance || execution == 0 {
                            assert_eq!(value(&mut output).await, Value::integer(7));
                        }
                        ended(&mut output).await;
                        Ok(())
                    })
                    .await
                    .unwrap();
                succeeded(handle).await;
            }
            ma.stop_patch(&patch).await.unwrap();
            ma.quit();
        }
    }
}

#[tokio::test]
async fn latest_combination_obeys_triggers_and_auxiliary_end() {
    for name in ["CombineLatest", "WithLatest"] {
        let (ma, patch, id) = setup(name, &[]).await;
        let agent = ma.clone();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
                let main = if name == "CombineLatest" {
                    "0"
                } else {
                    "value"
                };
                item(&agent, &id, &scope, main, 1, Value::integer(1)).await?;
                item(&agent, &id, &scope, "1", 2, Value::integer(10)).await?;
                if name == "CombineLatest" {
                    assert_eq!(value(&mut output).await, array(&[1, 10]));
                }
                item(&agent, &id, &scope, "1", 2, Value::integer(20)).await?;
                if name == "CombineLatest" {
                    assert_eq!(value(&mut output).await, array(&[1, 20]));
                }
                end(&agent, &id, &scope, "1", 2).await?;
                item(&agent, &id, &scope, main, 1, Value::integer(2)).await?;
                assert_eq!(value(&mut output).await, array(&[2, 20]));
                end(&agent, &id, &scope, main, 1).await?;
                ended(&mut output).await;
                Ok(())
            })
            .await
            .unwrap();
        succeeded(handle).await;
        ma.stop_patch(&patch).await.unwrap();
        ma.quit();
    }
}

#[tokio::test(start_paused = true)]
async fn buffer_flushes_count_time_command_and_remainder() {
    let (ma, patch, id) = setup(
        "Buffer",
        &[
            ("count", Value::integer(2)),
            ("interval", Value::string("100ms")),
        ],
    )
    .await;
    let agent = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
            for n in [1, 2] {
                item(&agent, &id, &scope, "value", 1, Value::integer(n)).await?;
            }
            assert_eq!(value(&mut output).await, array(&[1, 2]));
            item(&agent, &id, &scope, "value", 1, Value::integer(3)).await?;
            tokio::time::advance(Duration::from_millis(100)).await;
            assert_eq!(value(&mut output).await, array(&[3]));
            item(&agent, &id, &scope, "value", 1, Value::integer(4)).await?;
            item(&agent, &id, &scope, "flush", 2, Value::unit()).await?;
            assert_eq!(value(&mut output).await, array(&[4]));
            item(&agent, &id, &scope, "flush", 2, Value::unit()).await?;
            end(&agent, &id, &scope, "flush", 2).await?;
            item(&agent, &id, &scope, "value", 1, Value::integer(5)).await?;
            end(&agent, &id, &scope, "value", 1).await?;
            assert_eq!(value(&mut output).await, array(&[5]));
            ended(&mut output).await;
            Ok(())
        })
        .await
        .unwrap();
    succeeded(handle).await;
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn empty_streams_close_without_items() {
    for name in [
        "Debounce",
        "Throttle",
        "Sample",
        "DistinctUntilChanged",
        "Accumulate",
        "Buffer",
        "CombineLatest",
        "WithLatest",
    ] {
        let (ma, patch, id) = setup(name, &[]).await;
        let agent = ma.clone();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
                let port = if name == "CombineLatest" {
                    "0"
                } else {
                    "value"
                };
                end(&agent, &id, &scope, port, 1).await?;
                ended(&mut output).await;
                Ok(())
            })
            .await
            .unwrap();
        succeeded(handle).await;
        ma.stop_patch(&patch).await.unwrap();
        ma.quit();
    }
}

#[tokio::test]
async fn failure_discards_pending_and_propagates_terminal() {
    for name in ["Debounce", "Sample", "Buffer"] {
        let (ma, patch, id) = setup(name, &[]).await;
        let agent = ma.clone();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
                item(&agent, &id, &scope, "value", 1, Value::integer(1)).await?;
                deliver(
                    &agent,
                    &id,
                    &scope,
                    "value",
                    1,
                    StreamNotification::End(StreamOutcome::Failed(Error::InvalidValue(
                        "test".into(),
                    ))),
                )
                .await?;
                assert!(matches!(
                    output.recv().await?.notification,
                    StreamNotification::End(StreamOutcome::Failed(_))
                ));
                Ok(())
            })
            .await
            .unwrap();
        succeeded(handle).await;
        ma.stop_patch(&patch).await.unwrap();
        ma.quit();
    }
}

#[tokio::test]
async fn accumulator_numeric_validation_capacity_and_stream_isolation() {
    for (operation, bad) in [("sum", Value::string("bad")), ("append", Value::integer(3))] {
        let (ma, patch, id) = setup(
            "Accumulate",
            &[
                ("operation", Value::string(operation)),
                ("capacity", Value::integer(2)),
            ],
        )
        .await;
        let agent = ma.clone();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 16)?;
                for stream in [1, 2] {
                    item(&agent, &id, &scope, "value", stream, Value::integer(1)).await?;
                    assert_eq!(
                        value(&mut output).await,
                        if operation == "sum" {
                            Value::integer(1)
                        } else {
                            array(&[1])
                        }
                    );
                }
                item(&agent, &id, &scope, "value", 1, Value::integer(2)).await?;
                assert_eq!(
                    value(&mut output).await,
                    if operation == "sum" {
                        Value::integer(3)
                    } else {
                        array(&[1, 2])
                    }
                );
                item(&agent, &id, &scope, "value", 1, bad).await?;
                panic!("invalid value must fail");
            })
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), handle.wait())
                .await
                .unwrap(),
            ExecutionOutcome::Failed(_)
        ));
        ma.stop_patch(&patch).await.unwrap();
        ma.quit();
    }
}

#[tokio::test]
async fn duplicate_stream_on_combined_port_is_rejected() {
    let (ma, patch, id) = setup("CombineLatest", &[]).await;
    let agent = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            item(&agent, &id, &scope, "0", 1, Value::integer(1)).await?;
            item(&agent, &id, &scope, "0", 2, Value::integer(2)).await
        })
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .unwrap(),
        ExecutionOutcome::Failed(_)
    ));
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn cancellation_and_stop_release_pending_work() {
    let (ma, patch, id) = setup("Debounce", &[]).await;
    for stop in [false, true] {
        let agent = ma.clone();
        let id = id.clone();
        let (ready, rx) = tokio::sync::oneshot::channel();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                item(&agent, &id, &scope, "value", 1, Value::integer(1)).await?;
                let _ = ready.send(());
                std::future::pending::<Result<()>>().await
            })
            .await
            .unwrap();
        rx.await.unwrap();
        if stop {
            ma.stop_patch(&patch).await.unwrap();
        } else {
            handle.cancel();
        }
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), handle.wait())
                .await
                .unwrap(),
            ExecutionOutcome::Cancelled
        ));
    }
    ma.quit();
}

#[tokio::test]
async fn plain_values_provenance_config_reset_and_restart() {
    let (ma, patch, id) = setup("CombineLatest", &[]).await;
    let probe = node(
        &ma,
        &patch,
        "modular_agent_core::test_utils::TestProbeModule",
        &[],
    )
    .await;
    ma.add_connection(
        &patch,
        ConnectionSpec {
            source: id.clone(),
            source_handle: "value".into(),
            target: probe.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ma.stop_patch(&patch).await.unwrap();
    ma.start_patch(&patch).await.unwrap();
    let receiver = probe_receiver(&ma, &probe).await.unwrap();
    let module = ma.get_module(&id).unwrap();
    let a = ModuleContext::new();
    let b = ModuleContext::new();
    module
        .lock()
        .await
        .process(a.clone(), "0".into(), Value::integer(1))
        .await
        .unwrap();
    module
        .lock()
        .await
        .process(b.clone(), "1".into(), Value::integer(2))
        .await
        .unwrap();
    let (ctx, result) = recv_probe_with_timeout(&receiver, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(result, array(&[1, 2]));
    assert_eq!(ctx.id(), b.id());
    assert_eq!(ctx.input_origins()[0].context_id, a.id());
    assert_eq!(ctx.input_origins()[1].context_id, b.id());
    assert!(ctx.input_origins().iter().all(|o| o.execution_id.is_none()));
    module
        .lock()
        .await
        .set_config("n".into(), Value::integer(3))
        .unwrap();
    module
        .lock()
        .await
        .process(a.clone(), "0".into(), Value::integer(3))
        .await
        .unwrap();
    assert!(
        recv_probe_with_timeout(&receiver, Duration::from_millis(30))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.start_patch(&patch).await.unwrap();
    module
        .lock()
        .await
        .process(a, "1".into(), Value::integer(4))
        .await
        .unwrap();
    assert!(
        recv_probe_with_timeout(&receiver, Duration::from_millis(30))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn every_operator_accepts_plain_values_and_instances_do_not_mix() {
    for name in [
        "Debounce",
        "Throttle",
        "Sample",
        "DistinctUntilChanged",
        "Accumulate",
        "Buffer",
        "WithLatest",
    ] {
        let (ma, patch, id) = setup(
            name,
            &[
                ("interval", Value::string("10ms")),
                ("count", Value::integer(1)),
            ],
        )
        .await;
        let probe = node(
            &ma,
            &patch,
            "modular_agent_core::test_utils::TestProbeModule",
            &[],
        )
        .await;
        ma.add_connection(
            &patch,
            ConnectionSpec {
                source: id.clone(),
                source_handle: "value".into(),
                target: probe.clone(),
                target_handle: "value".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        ma.stop_patch(&patch).await.unwrap();
        ma.start_patch(&patch).await.unwrap();
        let receiver = probe_receiver(&ma, &probe).await.unwrap();
        let module = ma.get_module(&id).unwrap();
        if name == "WithLatest" {
            module
                .lock()
                .await
                .process(ModuleContext::new(), "1".into(), Value::integer(8))
                .await
                .unwrap();
        }
        module
            .lock()
            .await
            .process(ModuleContext::new(), "value".into(), Value::integer(7))
            .await
            .unwrap();
        let (_, result) = recv_probe_with_timeout(&receiver, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(
            result,
            match name {
                "Buffer" => array(&[7]),
                "WithLatest" => array(&[7, 8]),
                "Accumulate" => Value::integer(1),
                _ => Value::integer(7),
            },
            "{name}"
        );
        // A separate runtime module has a separate owner and starts at zero.
        if name == "Accumulate" {
            let second = node(
                &ma,
                &patch,
                "modular_agent_std::events::AccumulateModule",
                &[],
            )
            .await;
            ma.add_connection(
                &patch,
                ConnectionSpec {
                    source: second.clone(),
                    source_handle: "value".into(),
                    target: probe.clone(),
                    target_handle: "value".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            ma.start_module(&second).await.unwrap();
            ma.get_module(&second)
                .unwrap()
                .lock()
                .await
                .process(ModuleContext::new(), "value".into(), Value::integer(99))
                .await
                .unwrap();
            assert_eq!(
                recv_probe_with_timeout(&receiver, Duration::from_secs(2))
                    .await
                    .unwrap()
                    .1,
                Value::integer(1)
            );
        }
        ma.stop_patch(&patch).await.unwrap();
        ma.quit();
    }
}

#[tokio::test]
async fn active_stream_keeps_settings_and_instance_state_resets_on_change() {
    let (ma, patch, id) = setup("Accumulate", &[("state_scope", Value::string("instance"))]).await;
    let agent = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
            item(&agent, &id, &scope, "value", 1, Value::integer(10)).await?;
            assert_eq!(value(&mut output).await, Value::integer(1));
            agent
                .get_module(&id)
                .unwrap()
                .lock()
                .await
                .set_config("operation".into(), Value::string("sum"))?;
            item(&agent, &id, &scope, "value", 1, Value::integer(10)).await?;
            assert_eq!(value(&mut output).await, Value::integer(2));
            item(&agent, &id, &scope, "value", 2, Value::integer(10)).await?;
            assert_eq!(value(&mut output).await, Value::integer(10));
            end(&agent, &id, &scope, "value", 1).await?;
            ended(&mut output).await;
            end(&agent, &id, &scope, "value", 2).await?;
            ended(&mut output).await;
            Ok(())
        })
        .await
        .unwrap();
    succeeded(handle).await;
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn stopped_plain_timer_never_emits_after_restart() {
    let (ma, patch, id) = setup("Debounce", &[("interval", Value::string("50ms"))]).await;
    let probe = node(
        &ma,
        &patch,
        "modular_agent_core::test_utils::TestProbeModule",
        &[],
    )
    .await;
    ma.add_connection(
        &patch,
        ConnectionSpec {
            source: id.clone(),
            source_handle: "value".into(),
            target: probe.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ma.stop_patch(&patch).await.unwrap();
    ma.start_patch(&patch).await.unwrap();
    let receiver = probe_receiver(&ma, &probe).await.unwrap();
    ma.get_module(&id)
        .unwrap()
        .lock()
        .await
        .process(ModuleContext::new(), "value".into(), Value::integer(1))
        .await
        .unwrap();
    ma.stop_module(&id).await.unwrap();
    ma.start_module(&id).await.unwrap();
    assert!(
        recv_probe_with_timeout(&receiver, Duration::from_millis(100))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn backpressure_preserves_values_before_terminal() {
    let (ma, patch, id) = setup("DistinctUntilChanged", &[]).await;
    let agent = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 1)?;
            let producer_scope = scope.clone();
            let (done, completed) = tokio::sync::oneshot::channel();
            scope.spawn_task(async move {
                item(&agent, &id, &producer_scope, "value", 1, Value::integer(1)).await?;
                item(&agent, &id, &producer_scope, "value", 1, Value::integer(2)).await?;
                end(&agent, &id, &producer_scope, "value", 1).await?;
                let _ = done.send(());
                Ok(())
            })?;
            assert_eq!(value(&mut output).await, Value::integer(1));
            assert_eq!(value(&mut output).await, Value::integer(2));
            ended(&mut output).await;
            completed.await.unwrap();
            Ok(())
        })
        .await
        .unwrap();
    succeeded(handle).await;
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn instance_latest_values_keep_origins_but_use_the_current_execution() {
    let (ma, patch, id) = setup("WithLatest", &[("state_scope", Value::string("instance"))]).await;
    let probe = node(
        &ma,
        &patch,
        "modular_agent_core::test_utils::TestProbeModule",
        &[],
    )
    .await;
    ma.add_connection(
        &patch,
        ConnectionSpec {
            source: id.clone(),
            source_handle: "value".into(),
            target: probe.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ma.stop_patch(&patch).await.unwrap();
    ma.start_patch(&patch).await.unwrap();
    let receiver = probe_receiver(&ma, &probe).await.unwrap();
    let mut old_id = None;
    for turn in 0..2 {
        let agent = ma.clone();
        let id = id.clone();
        let receiver = receiver.clone();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                if turn == 0 {
                    item(&agent, &id, &scope, "1", 2, Value::integer(8)).await?;
                    end(&agent, &id, &scope, "1", 2).await?;
                }
                let ctx = scope
                    .context()
                    .with_var("turn".into(), Value::integer(turn));
                agent
                    .get_module(&id)
                    .unwrap()
                    .lock()
                    .await
                    .process_stream(
                        ctx.clone(),
                        "value".into(),
                        StreamInput {
                            stream_id: StreamId(1),
                            notification: StreamNotification::Item(Value::integer(turn)),
                        },
                    )
                    .await?;
                let (actual, result) =
                    recv_probe_with_timeout(&receiver, Duration::from_secs(2)).await?;
                assert_eq!(result, array(&[turn, 8]));
                assert_eq!(actual.get_var("turn"), ctx.get_var("turn"));
                assert_eq!(actual.execution().unwrap().id(), scope.id());
                assert_eq!(actual.input_origins()[0].execution_id, Some(scope.id()));
                assert_eq!(
                    actual.input_origins()[1].execution_id,
                    old_id.or(Some(scope.id()))
                );
                end(&agent, &id, &scope, "value", 1).await
            })
            .await
            .unwrap();
        old_id = Some(handle.id());
        succeeded(handle).await;
    }
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn debounce_into_latest_run_suppresses_old_results() {
    let (ma, patch, debounce) = setup("Debounce", &[("interval", Value::string("10ms"))]).await;
    let run = node(
        &ma,
        &patch,
        "modular_agent_std::execution::RunModule",
        &[("policy", Value::string("latest"))],
    )
    .await;
    let delay = node(
        &ma,
        &patch,
        "modular_agent_std::time::DelayModule",
        &[("delay_path", Value::string("delay_ms"))],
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
    for (source, port, target, input) in [
        (&debounce, "value", &run, "value"),
        (&run, "body", &delay, "value"),
        (&delay, "value", &ret, "value"),
        (&run, "result", &probe, "value"),
    ] {
        ma.add_connection(
            &patch,
            ConnectionSpec {
                source: source.clone(),
                source_handle: port.into(),
                target: target.clone(),
                target_handle: input.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    ma.stop_patch(&patch).await.unwrap();
    ma.start_patch(&patch).await.unwrap();
    let receiver = probe_receiver(&ma, &probe).await.unwrap();
    let first = Value::object(
        im::hashmap! { "delay_ms".into() => Value::integer(500), "query".into() => Value::string("old") },
    );
    let last = Value::object(
        im::hashmap! { "delay_ms".into() => Value::integer(1), "query".into() => Value::string("new") },
    );
    let module = ma.get_module(&debounce).unwrap();
    module
        .lock()
        .await
        .process(ModuleContext::new(), "value".into(), first)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    module
        .lock()
        .await
        .process(ModuleContext::new(), "value".into(), last.clone())
        .await
        .unwrap();
    assert_eq!(
        recv_probe_with_timeout(&receiver, Duration::from_secs(3))
            .await
            .unwrap()
            .1,
        Value::array(im::vector![last])
    );
    assert!(
        recv_probe_with_timeout(&receiver, Duration::from_millis(550))
            .await
            .is_err()
    );
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn accumulator_state_is_isolated_by_real_instance_keys() {
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    let enter = node(&ma, &patch, "modular_agent_std::ui::RouterModule", &[]).await;
    let counter = node(
        &ma,
        &patch,
        "modular_agent_std::events::AccumulateModule",
        &[],
    )
    .await;
    let frame = ma
        .add_frame(
            &patch,
            FrameSpec {
                key: "key".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    ma.set_module_frame(&patch, &counter, Some(frame))
        .await
        .unwrap();
    let probe = node(
        &ma,
        &patch,
        "modular_agent_core::test_utils::TestProbeModule",
        &[],
    )
    .await;
    for (source, target) in [(&enter, &counter), (&counter, &probe)] {
        ma.add_connection(
            &patch,
            ConnectionSpec {
                source: source.clone(),
                source_handle: "value".into(),
                target: target.clone(),
                target_handle: "value".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    ma.start_patch(&patch).await.unwrap();
    let receiver = probe_receiver(&ma, &probe).await.unwrap();
    for (key, expected) in [("a", 1), ("b", 1), ("a", 2), ("b", 2)] {
        ma.get_module(&enter)
            .unwrap()
            .lock()
            .await
            .process(
                ModuleContext::new(),
                "value".into(),
                Value::object(im::hashmap! { "key".into() => Value::string(key) }),
            )
            .await
            .unwrap();
        let (ctx, value) = recv_probe_with_timeout(&receiver, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(value, Value::integer(expected));
        assert_eq!(ctx.key().unwrap().id().value, key);
    }
    ma.stop_patch(&patch).await.unwrap();
    ma.get_module(&counter)
        .unwrap()
        .lock()
        .await
        .set_config("operation".into(), Value::string("sum"))
        .unwrap();
    ma.start_patch(&patch).await.unwrap();
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn real_stream_delivery_and_context_validation() {
    let (ma, patch, id) = setup("DistinctUntilChanged", &[]).await;
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&id, "value", EdgePolicy::Wait, 8)?;
            let input = scope.input_stream(&id, "value", EdgePolicy::Wait, 8)?;
            assert!(matches!(
                input
                    .send_context(ModuleContext::new(), Value::unit())
                    .await,
                Err(Error::ExecutionContract(_))
            ));
            for n in [1, 1, 2] {
                input.send(Value::integer(n)).await?;
            }
            input.finish(StreamOutcome::Succeeded).await?;
            assert_eq!(value(&mut output).await, Value::integer(1));
            assert_eq!(value(&mut output).await, Value::integer(2));
            ended(&mut output).await;
            Ok(())
        })
        .await
        .unwrap();
    succeeded(handle).await;
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}
