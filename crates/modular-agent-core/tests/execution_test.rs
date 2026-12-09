#![recursion_limit = "256"]
use modular_agent_core::*;
use std::{
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

/// Doubles nonnegative values and preserves stream endings, including empty streams.
/// # Ports
/// - Input `in`: Numbers to transform.
/// - Output `out`: Doubled nonnegative numbers.
#[modular_agent(title = "Execution Test Transform", category = "Test", inputs = ["in"], outputs = ["out"])]
struct Transform {
    data: ModuleData,
}

#[async_trait]
impl AsModule for Transform {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }
    async fn process(&mut self, ctx: ModuleContext, _: String, value: Value) -> Result<()> {
        let n = value.as_i64().unwrap();
        if n >= 0 {
            self.output(ctx, "out", Value::integer(n * 2)).await?;
        }
        Ok(())
    }
}

/// A legacy-only consumer.
/// # Ports
/// - Input `in`: Ignored values.
#[modular_agent(title = "Execution Legacy Test", category = "Test", inputs = ["in"])]
struct Legacy {
    data: ModuleData,
}

/// Writes item-specific context and emits twice on one branch.
#[modular_agent(title = "Context Producer", category = "Test", inputs = ["left", "right"], outputs = ["out", "empty"])]
struct ContextProducer {
    data: ModuleData,
    retained: Option<ModuleContext>,
}
#[async_trait]
impl AsModule for ContextProducer {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            retained: None,
        })
    }
    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        let ctx = ctx
            .with_var("origin".into(), Value::string(port))
            .with_var("item".into(), value.clone())
            .push_map_frame(value.as_i64().unwrap() as usize, 10)?;
        self.retained = Some(ctx.clone());
        self.output(ctx.clone(), "out", value.clone()).await?;
        self.output(ctx, "out", value).await
    }
}

/// Checks each delivery retains its own context, then emits normally again.
#[modular_agent(title = "Context Consumer", category = "Test", inputs = ["in"], outputs = ["out"])]
struct ContextConsumer {
    data: ModuleData,
}
#[async_trait]
impl AsModule for ContextConsumer {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }
    async fn process(&mut self, ctx: ModuleContext, _: String, value: Value) -> Result<()> {
        assert_eq!(ctx.get_var("item"), Some(&value));
        assert_eq!(
            ctx.current_map_frame()?,
            Some((value.as_i64().unwrap() as usize, 10))
        );
        assert!(ctx.get_var("origin").is_some());
        self.output(ctx, "out", value).await
    }
}

#[tokio::test]
async fn default_stream_callbacks_preserve_context_and_isolate_inputs_and_empty_branches() {
    let (ma, patch) = setup().await;
    let first = add(&ma, &patch, ContextProducer::DEF_NAME).await;
    let last = add(&ma, &patch, ContextConsumer::DEF_NAME).await;
    ma.add_connection(
        &patch,
        ConnectionSpec {
            source: first.clone(),
            source_handle: "out".into(),
            target: last.clone(),
            target_handle: "in".into(),
            capacity: Some(16),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ma.start_patch(&patch).await.unwrap();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&last, "out", EdgePolicy::Wait, 16)?;
            let mut empty = scope.subscribe_output(&first, "empty", EdgePolicy::Wait, 16)?;
            let left = scope.input_stream(&first, "left", EdgePolicy::Wait, 8)?;
            let right = scope.input_stream(&first, "right", EdgePolicy::Wait, 8)?;
            left.send(Value::integer(1)).await?;
            right.send(Value::integer(2)).await?;
            left.send(Value::integer(3)).await?;
            left.finish(StreamOutcome::Succeeded).await?;
            right.send(Value::integer(4)).await?;
            right.finish(StreamOutcome::Succeeded).await?;
            let mut streams = std::collections::HashMap::<StreamId, Vec<i64>>::new();
            let mut ends = std::collections::HashSet::new();
            while ends.len() < 2 {
                let input = output.recv().await?;
                assert!(!ends.contains(&input.stream_id), "output after end");
                match input.notification {
                    StreamNotification::Item(value) => streams
                        .entry(input.stream_id)
                        .or_default()
                        .push(value.as_i64().unwrap()),
                    StreamNotification::End(StreamOutcome::Succeeded) => {
                        ends.insert(input.stream_id);
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            let mut values = streams.into_values().collect::<Vec<_>>();
            values.sort();
            assert_eq!(values, vec![vec![1, 1, 3, 3], vec![2, 2, 4, 4]]);
            let a = empty.recv().await?;
            let b = empty.recv().await?;
            assert_ne!(a.stream_id, b.stream_id);
            assert!(matches!(
                a.notification,
                StreamNotification::End(StreamOutcome::Succeeded)
            ));
            assert!(matches!(
                b.notification,
                StreamNotification::End(StreamOutcome::Succeeded)
            ));
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Succeeded
    ));
    stop(&ma).await;
}

#[tokio::test]
async fn retained_callback_context_cannot_emit_after_process_returns() {
    let (ma, patch) = setup().await;
    let id = add(&ma, &patch, ContextProducer::DEF_NAME).await;
    ma.start_patch(&patch).await.unwrap();
    let agent = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&id, "out", EdgePolicy::Wait, 8)?;
            let input = scope.input_stream(&id, "left", EdgePolicy::Wait, 8)?;
            input.send(Value::integer(1)).await?;
            output.recv().await?;
            output.recv().await?;
            // Taking the module lock waits for process (and its callback guard) to
            // finish, while the input stream and its execution remain open.
            let ctx = agent
                .get_module(&id)
                .unwrap()
                .lock()
                .await
                .as_any()
                .downcast_ref::<ContextProducer>()
                .unwrap()
                .retained
                .clone()
                .unwrap();
            let result = agent
                .send_module_out(id.clone(), ctx.clone(), "out".into(), Value::integer(99))
                .await;
            assert!(matches!(result, Err(Error::ExecutionContract(_))));
            let serialized = serde_json::to_value(&ctx).unwrap();
            assert!(serialized.get("stream_output").is_none());
            assert!(serialized.get("execution").is_none());
            let fresh = scope.with_context(ctx)?.output_context();
            assert!(fresh.execution().is_none());
            input.finish(StreamOutcome::Succeeded).await?;
            assert!(matches!(
                output.recv().await?.notification,
                StreamNotification::End(StreamOutcome::Succeeded)
            ));
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Succeeded
    ));
    stop(&ma).await;
}
#[async_trait]
impl AsModule for Legacy {
    async fn process_stream(&mut self, _: ModuleContext, _: String, _: StreamInput) -> Result<()> {
        Err(Error::ExecutionContract(
            "explicitly unsupported stream consumer".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }
}

async fn setup() -> (ModularAgent, String) {
    let ma = ModularAgent::init().unwrap();
    let patch = ma.new_patch().unwrap();
    (ma, patch)
}
async fn add(ma: &ModularAgent, patch: &str, name: &str) -> String {
    ma.add_module(patch.into(), ma.new_module_spec(name).unwrap())
        .await
        .unwrap()
}
async fn outcome(handle: &ExecutionHandle) -> ExecutionOutcome {
    tokio::time::timeout(Duration::from_secs(5), handle.wait())
        .await
        .expect("execution stranded")
}
async fn stop(ma: &ModularAgent) {
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[tokio::test]
async fn repeated_contexts_get_unique_execution_ids_and_child_cancellation_is_local() {
    let (ma, patch) = setup().await;
    ma.start_patch(&patch).await.unwrap();
    let context = ModuleContext::new();
    let (tx, rx) = oneshot::channel();
    let parent = ma
        .start_execution(&patch, context.clone(), move |scope| async move {
            let cancelled = scope.spawn_child(|_| pending())?;
            let sibling = scope.spawn_child(|_| async { Ok(()) })?;
            cancelled.cancel();
            assert!(matches!(
                cancelled.wait().await,
                ExecutionOutcome::Cancelled
            ));
            assert!(matches!(sibling.wait().await, ExecutionOutcome::Succeeded));
            assert_eq!(cancelled.parent_id(), Some(scope.id()));
            tx.send(scope).unwrap();
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&parent).await,
        ExecutionOutcome::Succeeded
    ));
    let retained = rx.await.unwrap();
    assert_eq!(retained.pending_work(), 0);
    assert!(retained.spawn_task(async { Ok(()) }).is_err());
    let next = ma
        .start_execution(&patch, context, |_| async { Ok(()) })
        .await
        .unwrap();
    assert_ne!(parent.id(), next.id());
    assert!(matches!(outcome(&next).await, ExecutionOutcome::Succeeded));
    stop(&ma).await;
}

struct Dropped(Arc<AtomicUsize>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn cancellation_waits_for_children_tasks_and_local_destruction() {
    let (ma, patch) = setup().await;
    ma.start_patch(&patch).await.unwrap();
    let drops = Arc::new(AtomicUsize::new(0));
    let drops2 = drops.clone();
    let (tx, rx) = oneshot::channel();
    let root = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            ExecutionLocal::new("node", "pending").insert(&scope, Dropped(drops2.clone()))?;
            let task_value = Dropped(drops2.clone());
            scope.spawn_task(async move {
                let _value = task_value;
                pending::<Result<()>>().await
            })?;
            let child_value = Dropped(drops2);
            let child = scope.spawn_child(move |_| async move {
                let _value = child_value;
                pending().await
            })?;
            tx.send((scope, child)).unwrap();
            pending().await
        })
        .await
        .unwrap();
    let (scope, child) = rx.await.unwrap();
    root.cancel();
    assert!(matches!(outcome(&root).await, ExecutionOutcome::Cancelled));
    assert!(matches!(outcome(&child).await, ExecutionOutcome::Cancelled));
    assert_eq!(drops.load(Ordering::SeqCst), 3);
    assert_eq!(scope.pending_work(), 0);
    assert!(
        ExecutionLocal::<Dropped>::new("node", "pending")
            .take(&scope)
            .is_err()
    );
    stop(&ma).await;
}

#[tokio::test]
async fn helper_failure_and_panic_are_execution_failures() {
    let (ma, patch) = setup().await;
    ma.start_patch(&patch).await.unwrap();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), |scope| async move {
            scope.spawn_task(async { Err(Error::InvalidValue("helper failed".into())) })?;
            pending().await
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Failed(_)
    ));
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), |_| async {
            panic!("body panicked")
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Failed(_)
    ));
    stop(&ma).await;
}

#[tokio::test]
async fn typed_pipeline_handles_empty_filtered_and_multiple_streams() {
    let (ma, patch) = setup().await;
    let first = add(&ma, &patch, Transform::DEF_NAME).await;
    let last = add(&ma, &patch, Transform::DEF_NAME).await;
    ma.add_connection(
        &patch,
        ConnectionSpec {
            source: first.clone(),
            source_handle: "out".into(),
            target: last.clone(),
            target_handle: "in".into(),
            policy: None,
            capacity: Some(2),
        },
    )
    .await
    .unwrap();
    ma.start_patch(&patch).await.unwrap();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut output = scope.subscribe_output(&last, "out", EdgePolicy::Wait, 4)?;
            for values in [vec![], vec![-1, -2], vec![1, 2]] {
                let stream = scope.input_stream(&first, "in", EdgePolicy::Wait, 4)?;
                for n in &values {
                    stream.send(Value::integer(*n)).await?;
                }
                stream.finish(StreamOutcome::Succeeded).await?;
                assert!(stream.send(Value::integer(99)).await.is_err());
                assert!(stream.finish(StreamOutcome::Succeeded).await.is_err());
                let mut actual = Vec::new();
                loop {
                    match output.recv().await?.notification {
                        StreamNotification::Item(v) => actual.push(v.as_i64().unwrap()),
                        StreamNotification::End(StreamOutcome::Succeeded) => break,
                        other => panic!("unexpected {other:?}"),
                    }
                }
                assert_eq!(
                    actual,
                    values
                        .into_iter()
                        .filter(|n| *n >= 0)
                        .map(|n| n * 4)
                        .collect::<Vec<_>>()
                );
                // A stream ending is not an execution ending.
                let child = scope.spawn_child(|_| async { Ok(()) })?;
                assert!(matches!(child.wait().await, ExecutionOutcome::Succeeded));
            }
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Succeeded
    ));
    stop(&ma).await;
}

#[tokio::test]
async fn terminal_survives_drop_policies_and_follows_retained_values() {
    for policy in [EdgePolicy::DropNew, EdgePolicy::DropOld] {
        let (ma, patch) = setup().await;
        let source = add(&ma, &patch, Transform::DEF_NAME).await;
        ma.start_patch(&patch).await.unwrap();
        let ma2 = ma.clone();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                let mut receiver = scope.subscribe_output(&source, "out", policy, 1)?;
                let stream = ma2
                    .open_output_stream(scope.context(), &source, "out")
                    .await?;
                stream.send(Value::integer(1)).await?;
                stream.send(Value::integer(2)).await?;
                stream.finish(StreamOutcome::Succeeded).await?;
                let StreamNotification::Item(v) = receiver.recv().await?.notification else {
                    panic!("end overtook value")
                };
                assert_eq!(
                    v.as_i64(),
                    Some(if policy == EdgePolicy::DropNew { 1 } else { 2 })
                );
                assert!(matches!(
                    receiver.recv().await?.notification,
                    StreamNotification::End(StreamOutcome::Succeeded)
                ));
                Ok(())
            })
            .await
            .unwrap();
        assert!(matches!(
            outcome(&handle).await,
            ExecutionOutcome::Succeeded
        ));
        stop(&ma).await;
    }
}

#[tokio::test]
async fn full_wait_queue_is_cancelled_and_late_outputs_are_rejected() {
    let (ma, patch) = setup().await;
    let source = add(&ma, &patch, Transform::DEF_NAME).await;
    ma.start_patch(&patch).await.unwrap();
    let ma2 = ma.clone();
    let (tx, rx) = oneshot::channel();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let _receiver = scope.subscribe_output(&source, "out", EdgePolicy::Wait, 1)?;
            let stream = ma2
                .open_output_stream(scope.context(), &source, "out")
                .await?;
            stream.send(Value::integer(1)).await?;
            tx.send(stream.clone()).ok();
            stream.send(Value::integer(2)).await?;
            unreachable!()
        })
        .await
        .unwrap();
    let stream = rx.await.unwrap();
    handle.cancel();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Cancelled
    ));
    assert!(matches!(stream.wait().await, StreamOutcome::Cancelled));
    assert!(stream.send(Value::integer(3)).await.is_err());
    stop(&ma).await;
}

#[tokio::test]
async fn unclosed_stream_and_legacy_consumer_fail_instead_of_hanging() {
    let (ma, patch) = setup().await;
    let legacy = add(&ma, &patch, Legacy::DEF_NAME).await;
    ma.start_patch(&patch).await.unwrap();
    let target = legacy.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let stream = scope.input_stream(&target, "in", EdgePolicy::Wait, 1)?;
            stream.finish(StreamOutcome::Succeeded).await?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Failed(_)
    ));
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let _unclosed = scope.input_stream(&legacy, "in", EdgePolicy::Wait, 1)?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Failed(_)
    ));
    stop(&ma).await;
}

#[tokio::test]
async fn patch_stop_cancels_execution_without_waiting_for_module_locks() {
    let (ma, patch) = setup().await;
    ma.start_patch(&patch).await.unwrap();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), |_| pending())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), ma.stop_patch(&patch))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Cancelled
    ));
    assert!(
        ma.start_execution(&patch, ModuleContext::new(), |_| async { Ok(()) })
            .await
            .is_err()
    );
    stop(&ma).await;
}

#[tokio::test]
async fn connection_removal_fails_an_open_stream_even_with_no_queued_items() {
    let (ma, patch) = setup().await;
    let source = add(&ma, &patch, Transform::DEF_NAME).await;
    let target = add(&ma, &patch, Transform::DEF_NAME).await;
    let connection = ConnectionSpec {
        source: source.clone(),
        source_handle: "out".into(),
        target,
        target_handle: "in".into(),
        policy: None,
        capacity: Some(1),
    };
    ma.add_connection(&patch, connection.clone()).await.unwrap();
    ma.start_patch(&patch).await.unwrap();
    let (tx, rx) = oneshot::channel();
    let ma2 = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let stream = ma2
                .open_output_stream(scope.context(), &source, "out")
                .await?;
            tx.send(stream).ok();
            pending().await
        })
        .await
        .unwrap();
    let stream = rx.await.unwrap();
    ma.remove_connection(&patch, &connection).await.unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Failed(Error::StreamDelivery(_))
    ));
    assert!(matches!(stream.wait().await, StreamOutcome::Failed(_)));
    stop(&ma).await;
}

#[tokio::test]
async fn instance_release_cancels_only_its_executions() {
    let (ma, patch) = setup().await;
    ma.start_patch(&patch).await.unwrap();
    ma.set_instance_release_timeout(Duration::ZERO);
    let frame = ma.add_frame(&patch, FrameSpec::default()).await.unwrap();
    let instance = ma.create_scoped_instance(&patch, &frame).await.unwrap();
    let handle = ma
        .start_execution(&patch, instance.enter(&ModuleContext::new()), |_| pending())
        .await
        .unwrap();
    let independent = ma
        .start_execution(&patch, ModuleContext::new(), |_| pending())
        .await
        .unwrap();
    drop(instance);
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Cancelled
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), independent.wait())
            .await
            .is_err()
    );
    independent.cancel();
    assert!(matches!(
        outcome(&independent).await,
        ExecutionOutcome::Cancelled
    ));
    stop(&ma).await;
}

#[tokio::test]
async fn stream_routes_to_its_existing_frame_instance() {
    let (ma, patch) = setup().await;
    let source = add(&ma, &patch, Transform::DEF_NAME).await;
    let target = add(&ma, &patch, Transform::DEF_NAME).await;
    let frame = ma.add_frame(&patch, FrameSpec::default()).await.unwrap();
    ma.set_module_frame(&patch, &target, Some(frame.clone()))
        .await
        .unwrap();
    ma.add_connection(
        &patch,
        ConnectionSpec {
            source: source.clone(),
            source_handle: "out".into(),
            target,
            target_handle: "in".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ma.start_patch(&patch).await.unwrap();
    let instance = ma.create_scoped_instance(&patch, &frame).await.unwrap();
    let copy = ma.get_patch_instances(&patch).unwrap()[0]
        .modules
        .values()
        .next()
        .unwrap()
        .clone();
    let ma2 = ma.clone();
    let handle = ma.start_execution(&patch, instance.enter(&ModuleContext::new()), move |scope| async move {
        let mut output = scope.subscribe_output(&copy, "out", EdgePolicy::Wait, 8)?;
        let input = ma2.open_output_stream(scope.context(), &source, "out").await?;
        input.send(Value::integer(3)).await?;
        input.finish(StreamOutcome::Succeeded).await?;
        assert!(matches!(output.recv().await?.notification, StreamNotification::Item(v) if v == Value::integer(6)));
        assert!(matches!(output.recv().await?.notification, StreamNotification::End(StreamOutcome::Succeeded)));
        Ok(())
    }).await.unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Succeeded
    ));
    stop(&ma).await;
}

#[tokio::test]
async fn equal_instance_keys_in_different_frames_have_independent_execution_owners() {
    let (ma, patch) = setup().await;
    let source = add(&ma, &patch, Transform::DEF_NAME).await;
    let mut frames = Vec::new();
    for _ in 0..2 {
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
        let target = add(&ma, &patch, Legacy::DEF_NAME).await;
        ma.set_module_frame(&patch, &target, Some(frame.clone()))
            .await
            .unwrap();
        ma.add_connection(
            &patch,
            ConnectionSpec {
                source: source.clone(),
                source_handle: "out".into(),
                target,
                target_handle: "in".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        frames.push(frame);
    }
    ma.start_patch(&patch).await.unwrap();
    ma.send_module_out(
        source.clone(),
        ModuleContext::new(),
        "out".into(),
        Value::object(im::hashmap! { "key".into() => Value::string("same") }),
    )
    .await
    .unwrap();
    let instances = ma.get_patch_instances(&patch).unwrap();
    assert_eq!(instances.len(), 2);
    let context = |frame: &str| {
        let key: InstanceKey = serde_json::from_value(serde_json::json!({
            "patch_id": patch, "frame_id": frame, "lifetime": "persistent", "value": "same"
        }))
        .unwrap();
        let mut context = serde_json::to_value(ModuleContext::new()).unwrap();
        context["key"] = serde_json::to_value(key).unwrap();
        serde_json::from_value::<ModuleContext>(context).unwrap()
    };
    let other = instances
        .iter()
        .find(|i| i.frame == frames[1])
        .unwrap()
        .modules
        .values()
        .next()
        .unwrap()
        .clone();
    let (tx, rx) = oneshot::channel();
    let ma2 = ma.clone();
    let first = ma
        .start_execution(&patch, context(&frames[0]), move |scope| async move {
            assert!(matches!(
                scope.input_stream(&other, "in", EdgePolicy::Wait, 8),
                Err(Error::ExecutionContract(_))
            ));
            // A fan-out into another keyed frame cannot select a new owner at stream open.
            assert!(matches!(
                ma2.open_output_stream(scope.context(), &source, "out")
                    .await,
                Err(Error::FrameKeyMissing { .. })
            ));
            tx.send(()).unwrap();
            pending().await
        })
        .await
        .unwrap();
    rx.await.unwrap();
    let second = ma
        .start_execution(&patch, context(&frames[1]), |_| pending())
        .await
        .unwrap();
    ma.remove_frame(&patch, &frames[0]).await.unwrap();
    assert!(matches!(outcome(&first).await, ExecutionOutcome::Cancelled));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), second.wait())
            .await
            .is_err()
    );
    second.cancel();
    assert!(matches!(
        outcome(&second).await,
        ExecutionOutcome::Cancelled
    ));
    stop(&ma).await;
}

#[tokio::test(start_paused = true)]
async fn timers_are_registered_and_never_fire_after_cancellation() {
    let (ma, patch) = setup().await;
    ma.start_patch(&patch).await.unwrap();
    let fired = Arc::new(AtomicUsize::new(0));
    let fired2 = fired.clone();
    let (tx, rx) = oneshot::channel();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            scope.spawn_task(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                fired2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })?;
            tx.send(()).unwrap();
            Ok(())
        })
        .await
        .unwrap();
    rx.await.unwrap();
    handle.cancel();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Cancelled
    ));
    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(fired.load(Ordering::SeqCst), 0);
    let began = tokio::time::Instant::now();
    let normal = ma
        .start_execution(&patch, ModuleContext::new(), |scope| async move {
            scope.spawn_task(async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                Ok(())
            })?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&normal).await,
        ExecutionOutcome::Succeeded
    ));
    assert!(began.elapsed() >= Duration::from_secs(2));
    stop(&ma).await;
}

#[tokio::test]
async fn local_namespaces_and_retained_contexts_do_not_extend_state_lifetime() {
    let (ma, patch) = setup().await;
    ma.start_patch(&patch).await.unwrap();
    let dropped = Arc::new(AtomicUsize::new(0));
    let dropped2 = dropped.clone();
    let (tx, rx) = oneshot::channel();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let a = ExecutionLocal::<i32>::new("a", "same");
            let b = ExecutionLocal::<i32>::new("b", "same");
            a.insert(&scope, 1)?;
            b.insert(&scope, 2)?;
            assert!(
                ExecutionLocal::<String>::new("a", "same")
                    .take(&scope)
                    .is_err()
            );
            assert_eq!(a.take(&scope)?, Some(1));
            assert_eq!(b.take(&scope)?, Some(2));
            ExecutionLocal::new("a", "drop").insert(&scope, Dropped(dropped2))?;
            let ctx = scope.context().with_var("v".into(), Value::integer(3));
            let serialized = serde_json::to_value(&ctx).unwrap();
            assert!(serialized.get("execution").is_none());
            tx.send(ctx).unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let ctx = rx.await.unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Succeeded
    ));
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(
        ExecutionLocal::new("a", "late")
            .insert(ctx.execution().unwrap(), 1)
            .is_err()
    );
    stop(&ma).await;
}

#[tokio::test]
async fn merged_inputs_preserve_distinct_stream_ids_and_terminal_outcomes() {
    let (ma, patch) = setup().await;
    let source = add(&ma, &patch, Transform::DEF_NAME).await;
    ma.start_patch(&patch).await.unwrap();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut receiver = scope.subscribe_output(&source, "out", EdgePolicy::Wait, 1)?;
            let a = scope.input_stream(&source, "in", EdgePolicy::Wait, 1)?;
            let b = scope.input_stream(&source, "in", EdgePolicy::Wait, 1)?;
            a.finish(StreamOutcome::Cancelled).await?;
            b.finish(StreamOutcome::Failed(Error::InvalidValue(
                "branch failed".into(),
            )))
            .await?;
            let first = receiver.recv().await?;
            let second = receiver.recv().await?;
            assert_ne!(first.stream_id, second.stream_id);
            let outcomes = [first.notification, second.notification];
            assert!(
                outcomes
                    .iter()
                    .any(|n| matches!(n, StreamNotification::End(StreamOutcome::Cancelled)))
            );
            assert!(
                outcomes
                    .iter()
                    .any(|n| matches!(n, StreamNotification::End(StreamOutcome::Failed(_))))
            );
            // The caller decides how to combine branch outcomes.
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Succeeded
    ));
    stop(&ma).await;
}

#[tokio::test]
async fn wait_policy_terminal_does_not_need_a_free_value_slot() {
    let (ma, patch) = setup().await;
    let source = add(&ma, &patch, Transform::DEF_NAME).await;
    ma.start_patch(&patch).await.unwrap();
    let ma2 = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let mut receiver = scope.subscribe_output(&source, "out", EdgePolicy::Wait, 1)?;
            let stream = ma2
                .open_output_stream(scope.context(), &source, "out")
                .await?;
            stream.send(Value::integer(1)).await?;
            // This would deadlock if End consumed ordinary queue capacity.
            stream.finish(StreamOutcome::Succeeded).await?;
            assert!(matches!(
                receiver.recv().await?.notification,
                StreamNotification::Item(_)
            ));
            assert!(matches!(
                receiver.recv().await?.notification,
                StreamNotification::End(_)
            ));
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Succeeded
    ));
    stop(&ma).await;
}

#[tokio::test]
async fn abandoning_a_blocked_send_fails_the_owner() {
    let (ma, patch) = setup().await;
    let source = add(&ma, &patch, Transform::DEF_NAME).await;
    ma.start_patch(&patch).await.unwrap();
    let ma2 = ma.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let _receiver = scope.subscribe_output(&source, "out", EdgePolicy::Wait, 1)?;
            let stream = ma2
                .open_output_stream(scope.context(), &source, "out")
                .await?;
            stream.send(Value::integer(1)).await?;
            assert!(
                tokio::time::timeout(Duration::ZERO, stream.send(Value::integer(2)))
                    .await
                    .is_err()
            );
            Ok(())
        })
        .await
        .unwrap();
    let ExecutionOutcome::Failed(Error::ExecutionContract(reason)) = outcome(&handle).await else {
        panic!("abandoned delivery succeeded")
    };
    assert!(reason.contains("abandoned"));
    stop(&ma).await;
}

#[tokio::test]
async fn cancellation_before_polling_never_runs_the_body() {
    let (ma, patch) = setup().await;
    ma.start_patch(&patch).await.unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let called2 = called.clone();
    let handle = ma
        .start_execution(&patch, ModuleContext::new(), move |_| async move {
            called2.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();
    handle.cancel();
    assert!(matches!(
        outcome(&handle).await,
        ExecutionOutcome::Cancelled
    ));
    assert_eq!(called.load(Ordering::SeqCst), 0);
    for _ in 0..3 {
        handle.cancel();
        assert!(matches!(handle.wait().await, ExecutionOutcome::Cancelled));
    }
    stop(&ma).await;
}
