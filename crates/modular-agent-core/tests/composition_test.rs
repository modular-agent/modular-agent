#![recursion_limit = "256"]
use modular_agent_core::*;
use std::{
    future::{Future, pending},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, oneshot};

async fn run<F, Fut>(body: F)
where
    F: FnOnce(ExecutionScope) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let ma = ModularAgent::init().unwrap();
    let patch = ma.new_patch().unwrap();
    ma.start_patch(&patch).await.unwrap();
    let root = ma
        .start_execution(&patch, ModuleContext::new(), body)
        .await
        .unwrap();
    let end = tokio::time::timeout(Duration::from_secs(30), root.wait())
        .await
        .expect("stranded composition");
    assert!(matches!(end, ExecutionOutcome::Succeeded), "{end:?}");
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}
fn numbers(values: &[Value]) -> Vec<i64> {
    values.iter().map(|v| v.as_i64().unwrap()).collect()
}
fn success(result: RequestResult) -> Vec<Value> {
    match result {
        RequestResult::Completed(call) => call.into_values().unwrap(),
        other => panic!("{other:?}"),
    }
}
struct Dropped(Arc<AtomicUsize>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn calls_join_descendants_and_recover_only_after_cleanup() {
    run(|scope| async move {
        let drops = Arc::new(AtomicUsize::new(0));
        let seen = drops.clone();
        let call = scope.spawn_call(1, move |child| async move {
            ExecutionLocal::new("test", "local").insert(&child, Dropped(seen))?;
            child.spawn_task(async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Err(Error::InvalidValue("late".into()))
            })?;
            Ok(vec![Value::integer(1)])
        })?;
        let id = call.id();
        let result = scope
            .recover(call, 1, move |fallback, failure| async move {
                assert_eq!(drops.load(Ordering::SeqCst), 1);
                assert_eq!(failure.execution_id, id);
                assert_ne!(fallback.id(), id);
                assert_eq!(numbers(&failure.values), [1]);
                Ok(vec![Value::integer(2)])
            })
            .await?;
        assert_eq!(numbers(&result.into_values()?), [2]);
        let cancelled = scope.spawn_call(1, |_| pending())?;
        cancelled.cancel();
        let result = scope
            .recover(cancelled, 1, |_, _| async {
                panic!("cancel must not recover")
            })
            .await?;
        assert!(matches!(result.outcome, ExecutionOutcome::Cancelled));
        Ok(())
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn timeout_covers_children_and_is_recoverable() {
    run(|scope| async move {
        let drops = Arc::new(AtomicUsize::new(0));
        let seen = drops.clone();
        let (tx, rx) = oneshot::channel();
        let call = scope.spawn_call(0, move |child| async move {
            child.spawn_task(async move {
                let _drop = Dropped(seen);
                tx.send(()).ok();
                pending().await
            })?;
            Ok(vec![])
        })?;
        rx.await.unwrap();
        let result = call.timeout(Duration::from_secs(2)).await;
        assert!(matches!(
            result.outcome,
            ExecutionOutcome::Failed(Error::Timeout(_))
        ));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        let result = scope
            .recover_result(result, 1, |_, _| async { Ok(vec![Value::integer(9)]) })
            .await?;
        assert_eq!(numbers(&result.into_values()?), [9]);
        let completed = scope.spawn_call(0, |_| async { Ok(vec![]) })?;
        completed.wait().await;
        assert!(matches!(
            completed.timeout(Duration::ZERO).await.outcome,
            ExecutionOutcome::Succeeded
        ));
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn dropping_a_call_cancels_it_without_cancelling_siblings() {
    run(|scope| async move {
        let (tx, rx) = oneshot::channel();
        let call = scope.spawn_call(0, move |child| async move {
            tx.send(child.handle()).ok();
            pending().await
        })?;
        let observed = rx.await.unwrap();
        let sibling = scope.spawn_call(0, |_| async { Ok(vec![]) })?;
        drop(call);
        assert!(matches!(observed.wait().await, ExecutionOutcome::Cancelled));
        assert!(matches!(
            sibling.wait().await.outcome,
            ExecutionOutcome::Succeeded
        ));
        Ok(())
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn for_each_bounds_concurrency_and_orders_zero_or_many_outputs() {
    run(|scope| async move {
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (current, maximum) = (live.clone(), peak.clone());
        let result = scope
            .for_each(
                (0..6).map(Value::integer).collect(),
                GroupOptions {
                    concurrency: 2,
                    ..Default::default()
                },
                move |_, value| {
                    let (current, maximum) = (current.clone(), maximum.clone());
                    async move {
                        let n = value.as_i64().unwrap();
                        maximum.fetch_max(
                            current.fetch_add(1, Ordering::SeqCst) + 1,
                            Ordering::SeqCst,
                        );
                        tokio::time::sleep(Duration::from_millis((6 - n) as u64)).await;
                        current.fetch_sub(1, Ordering::SeqCst);
                        Ok(if n % 2 == 0 {
                            vec![value, Value::integer(n + 10)]
                        } else {
                            vec![]
                        })
                    }
                },
            )
            .await?;
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert_eq!(numbers(&result.into_values()?), [0, 10, 2, 12, 4, 14]);
        assert!(
            scope
                .for_each(vec![], GroupOptions::default(), |_, _| async {
                    panic!("empty")
                })
                .await?
                .into_values()?
                .is_empty()
        );
        assert!(
            scope
                .for_each(
                    vec![Value::integer(1)],
                    GroupOptions::default(),
                    |_, _| async { Ok(vec![]) }
                )
                .await?
                .into_values()?
                .is_empty()
        );
        Ok(())
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn join_settles_failures_cancellation_and_empty_branches_in_completion_order() {
    run(|scope| async move {
        let branches = vec![
            (
                "slow".into(),
                call_body(|_| async {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    Ok(vec![Value::integer(1)])
                }),
            ),
            (
                "failed".into(),
                call_body(|_| async { Err(Error::InvalidValue("branch".into())) }),
            ),
            ("empty".into(), call_body(|_| async { Ok(vec![]) })),
            (
                "cancel".into(),
                call_body(|_| async { Err(Error::Cancelled) }),
            ),
        ];
        let result = scope
            .join_calls(
                branches,
                GroupOptions {
                    concurrency: 4,
                    failure: FailurePolicy::AllSettled,
                    order: ResultOrder::Completion,
                    ..Default::default()
                },
            )
            .await?;
        assert!(matches!(result.outcome, ExecutionOutcome::Succeeded));
        assert_eq!(result.branches.last().unwrap().name, "slow");
        assert!(matches!(
            result
                .branches
                .iter()
                .find(|b| b.name == "failed")
                .unwrap()
                .outcome,
            ExecutionOutcome::Failed(_)
        ));
        assert!(matches!(
            result
                .branches
                .iter()
                .find(|b| b.name == "cancel")
                .unwrap()
                .outcome,
            ExecutionOutcome::Cancelled
        ));
        assert!(result.branches.iter().all(|b| b.execution_id.is_some()));
        assert_eq!(numbers(&result.into_values()?), [1]);
        assert!(
            scope
                .join_calls(vec![], GroupOptions::default())
                .await?
                .into_values()?
                .is_empty()
        );
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn fail_fast_cancels_and_joins_active_branches_without_starting_waiters() {
    run(|scope| async move {
        let drops = Arc::new(AtomicUsize::new(0));
        let seen = drops.clone();
        let (tx, rx) = oneshot::channel();
        let branches = vec![
            (
                "fail".into(),
                call_body(|_| async {
                    rx.await.unwrap();
                    Err(Error::InvalidValue("fail".into()))
                }),
            ),
            (
                "active".into(),
                call_body(move |child| async move {
                    ExecutionLocal::new("test", "local").insert(&child, Dropped(seen))?;
                    tx.send(()).ok();
                    pending().await
                }),
            ),
            (
                "waiting".into(),
                call_body(|_| async { panic!("must not start") }),
            ),
        ];
        let result = scope
            .join_calls(
                branches,
                GroupOptions {
                    concurrency: 2,
                    ..Default::default()
                },
            )
            .await?;
        assert!(matches!(result.outcome, ExecutionOutcome::Failed(_)));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(result.branches[2].execution_id.is_none());
        assert!(matches!(
            result.branches[1].outcome,
            ExecutionOutcome::Cancelled
        ));
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn capacities_and_duplicate_branches_fail_explicitly() {
    run(|scope| async move {
        let result = scope
            .for_each(
                vec![Value::integer(1), Value::integer(2)],
                GroupOptions {
                    max_values: 1,
                    ..Default::default()
                },
                |_, v| async { Ok(vec![v]) },
            )
            .await?;
        assert!(matches!(
            result.outcome,
            ExecutionOutcome::Failed(Error::ExecutionContract(_))
        ));
        assert!(
            result
                .branches
                .iter()
                .map(|b| b.values.len())
                .sum::<usize>()
                <= 1
        );
        let call = scope.spawn_call(0, |_| async { Ok(vec![Value::integer(1)]) })?;
        assert!(matches!(
            call.wait().await.outcome,
            ExecutionOutcome::Failed(_)
        ));
        assert!(
            scope
                .join_calls(
                    vec![
                        ("x".into(), call_body(|_| async { Ok(vec![]) })),
                        ("x".into(), call_body(|_| async { Ok(vec![]) }))
                    ],
                    GroupOptions::default()
                )
                .await
                .is_err()
        );
        assert!(
            scope
                .for_each(
                    vec![Value::integer(1)],
                    GroupOptions {
                        max_branches: 0,
                        ..Default::default()
                    },
                    |_, _| async { Ok(vec![]) }
                )
                .await
                .is_err()
        );
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn latest_supersedes_only_its_own_calls_and_waits_for_cleanup() {
    run(|scope| async move {
        let queue = scope.execution_queue(ExecutionQueueOptions {
            policy: ExecutionPolicy::Latest,
            capacity: 1,
            ..Default::default()
        })?;
        let drops = Arc::new(AtomicUsize::new(0));
        let seen = drops.clone();
        let (tx, rx) = oneshot::channel();
        let old = queue
            .submit(move |child| async move {
                ExecutionLocal::new("test", "local").insert(&child, Dropped(seen))?;
                tx.send(()).ok();
                pending().await
            })
            .await?;
        rx.await.unwrap();
        let sibling = scope.spawn_call(1, |_| async { Ok(vec![Value::integer(7)]) })?;
        let next = queue
            .submit(move |_| async move {
                assert_eq!(drops.load(Ordering::SeqCst), 1);
                Ok(vec![Value::integer(2)])
            })
            .await?;
        assert!(matches!(old.wait().await, RequestResult::Superseded));
        assert_eq!(numbers(&success(next.wait().await)), [2]);
        assert_eq!(numbers(&sibling.wait().await.into_values()?), [7]);
        assert!(matches!(queue.wait().await, ExecutionOutcome::Succeeded));
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn sequential_queue_rejects_or_replaces_full_waiting_input() {
    for admission in [AdmissionPolicy::Reject, AdmissionPolicy::DropOldest] {
        run(move |scope| async move {
            let queue = scope.execution_queue(ExecutionQueueOptions {
                capacity: 1,
                admission,
                ..Default::default()
            })?;
            let (started, ready) = oneshot::channel();
            let (release, resume) = oneshot::channel();
            let first = queue
                .submit(|_| async {
                    started.send(()).ok();
                    resume.await.unwrap();
                    Ok(vec![Value::integer(1)])
                })
                .await?;
            ready.await.unwrap();
            let second = queue
                .submit(|_| async { Ok(vec![Value::integer(2)]) })
                .await?;
            let third = queue
                .submit(|_| async { Ok(vec![Value::integer(3)]) })
                .await?;
            if admission == AdmissionPolicy::Reject {
                assert!(matches!(third.wait().await, RequestResult::Rejected));
                release.send(()).ok();
                assert_eq!(numbers(&success(second.wait().await)), [2]);
            } else {
                assert!(matches!(second.wait().await, RequestResult::Superseded));
                release.send(()).ok();
                assert_eq!(numbers(&success(third.wait().await)), [3]);
            }
            assert_eq!(numbers(&success(first.wait().await)), [1]);
            queue.wait().await;
            assert!(queue.submit(|_| async { Ok(vec![]) }).await.is_err());
            Ok(())
        })
        .await;
    }
}

#[tokio::test]
async fn ignore_running_and_wait_admission_are_distinct() {
    run(|scope| async move {
        let queue = scope.execution_queue(ExecutionQueueOptions {
            policy: ExecutionPolicy::IgnoreWhileRunning,
            ..Default::default()
        })?;
        let (tx, rx) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let active = queue
            .submit(|_| async {
                tx.send(()).ok();
                resume.await.unwrap();
                Ok(vec![])
            })
            .await?;
        rx.await.unwrap();
        assert!(matches!(
            queue
                .submit(|_| async { panic!("ignored") })
                .await?
                .wait()
                .await,
            RequestResult::Ignored
        ));
        release.send(()).ok();
        success(active.wait().await);
        success(queue.submit(|_| async { Ok(vec![]) }).await?.wait().await);
        queue.wait().await;

        let queue = scope.execution_queue(ExecutionQueueOptions {
            capacity: 1,
            ..Default::default()
        })?;
        let (tx, rx) = oneshot::channel();
        let first = queue
            .submit(|_| async {
                tx.send(()).ok();
                pending().await
            })
            .await?;
        rx.await.unwrap();
        let second = queue
            .submit(|_| async { panic!("cancelled pending") })
            .await?;
        let mut third = Box::pin(queue.submit(|_| async { panic!("not admitted") }));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut third)
                .await
                .is_err()
        );
        queue.cancel();
        assert!(third.await.is_err());
        assert!(matches!(queue.wait().await, ExecutionOutcome::Cancelled));
        assert!(matches!(first.wait().await, RequestResult::Cancelled));
        assert!(matches!(second.wait().await, RequestResult::Cancelled));
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn parallel_queue_respects_slots_and_drains_after_close() {
    run(|scope| async move {
        let queue = scope.execution_queue(ExecutionQueueOptions {
            policy: ExecutionPolicy::Parallel { concurrency: 2 },
            ..Default::default()
        })?;
        let started = Arc::new(AtomicUsize::new(0));
        let changed = Arc::new(Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let mut receipts = vec![];
        for n in 0..4 {
            let (started, changed, release) = (started.clone(), changed.clone(), release.clone());
            receipts.push(
                queue
                    .submit(move |_| async move {
                        started.fetch_add(1, Ordering::SeqCst);
                        changed.notify_one();
                        release.acquire().await.unwrap().forget();
                        Ok(vec![Value::integer(n)])
                    })
                    .await?,
            );
        }
        while started.load(Ordering::SeqCst) < 2 {
            changed.notified().await;
        }
        assert_eq!(started.load(Ordering::SeqCst), 2);
        queue.close();
        release.add_permits(4);
        assert!(matches!(queue.wait().await, ExecutionOutcome::Succeeded));
        for (n, receipt) in receipts.into_iter().enumerate() {
            assert_eq!(numbers(&success(receipt.wait().await)), [n as i64]);
        }
        Ok(())
    })
    .await;
}

/// Doubles nonnegative inputs and exercises finite output contracts.
/// # Ports
/// - Input `in`: Numbers; negatives are filtered.
/// - Input `missing`: Produces no stream.
/// - Input `late`: Fails a helper after closing the output.
/// - Input `fail`: Ends the output with an error.
/// - Input `open`: Leaves the output unfinished.
/// - Input `twice`: Produces two streams.
/// - Output `out`: Doubled numbers and a terminal notification.
#[modular_agent(title = "Composition Probe", category = "Test", inputs = ["in", "missing", "late", "fail", "open", "twice"], outputs = ["out"])]
struct CompositionProbe {
    data: ModuleData,
}
#[async_trait]
impl AsModule for CompositionProbe {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }
    async fn process_stream(
        &mut self,
        ctx: ModuleContext,
        port: String,
        input: StreamInput,
    ) -> Result<()> {
        if port == "missing" {
            return Ok(());
        }
        let scope = ctx.execution().unwrap().clone();
        let local = ExecutionLocal::<StreamHandle>::new(self.id(), input.stream_id.0.to_string());
        let output = match local.with(&scope, |v| v.cloned())? {
            Some(output) => output,
            None => {
                let output = self
                    .ma()
                    .open_output_stream(ctx.clone(), self.id(), "out")
                    .await?;
                local.insert(&scope, output.clone())?;
                output
            }
        };
        match input.notification {
            StreamNotification::Item(value) => {
                let n = value.as_i64().unwrap();
                if n >= 0 {
                    output.send(Value::integer(n * 2)).await?;
                }
            }
            StreamNotification::End(_) => {
                if port == "open" {
                    return Ok(());
                }
                if port == "late" {
                    scope.spawn_task(async {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        Err(Error::InvalidValue("late failure".into()))
                    })?;
                }
                if port == "fail" {
                    // An explicit failed output must cancel remaining work too.
                    scope.spawn_task(pending())?;
                }
                output
                    .finish(if port == "fail" {
                        StreamOutcome::Failed(Error::InvalidValue("stream failure".into()))
                    } else {
                        StreamOutcome::Succeeded
                    })
                    .await?;
                local.take(&scope)?;
                if port == "twice" {
                    self.ma()
                        .open_output_stream(ctx, self.id(), "out")
                        .await?
                        .finish(StreamOutcome::Succeeded)
                        .await?;
                }
            }
        }
        Ok(())
    }
}

async fn graph() -> (ModularAgent, String, SubflowCall) {
    let ma = ModularAgent::init().unwrap();
    let patch = ma.new_patch().unwrap();
    let module = ma
        .add_module(
            patch.clone(),
            ma.new_module_spec(CompositionProbe::DEF_NAME).unwrap(),
        )
        .await
        .unwrap();
    ma.start_patch(&patch).await.unwrap();
    let graph = SubflowCall {
        input: SubflowPort::new(&module, "in"),
        outputs: vec![SubflowPort::new(module, "out")],
        queue_capacity: 1,
        max_values: 1000,
    };
    (ma, patch, graph)
}

#[tokio::test]
async fn subflows_drain_bounded_queues_and_distinguish_empty_failure_and_missing_end() {
    let (ma, patch, graph) = graph().await;
    let root = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let values = scope
                .call_subflow(graph.clone(), (0..100).map(Value::integer).collect())?
                .wait()
                .await
                .into_values()?;
            assert_eq!(
                numbers(&values),
                (0..100).map(|n| n * 2).collect::<Vec<_>>()
            );
            for inputs in [vec![], vec![Value::integer(-1)]] {
                assert!(
                    scope
                        .call_subflow(graph.clone(), inputs)?
                        .wait()
                        .await
                        .into_values()?
                        .is_empty()
                );
            }
            for port in ["missing", "open", "twice", "fail", "late"] {
                let mut graph = graph.clone();
                graph.input.port = port.into();
                let call = scope.call_subflow(graph, vec![Value::integer(2)])?;
                let result = tokio::time::timeout(Duration::from_secs(2), call.wait())
                    .await
                    .expect(port);
                assert!(
                    matches!(result.outcome, ExecutionOutcome::Failed(_)),
                    "{port}: {result:?}"
                );
            }
            let mut small = graph.clone();
            small.max_values = 1;
            assert!(matches!(
                scope
                    .call_subflow(small, (0..100).map(Value::integer).collect())?
                    .wait()
                    .await
                    .outcome,
                ExecutionOutcome::Failed(_)
            ));
            Ok(())
        })
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), root.wait())
        .await
        .unwrap();
    assert!(
        matches!(outcome, ExecutionOutcome::Succeeded),
        "{outcome:?}"
    );
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[tokio::test]
async fn for_each_real_graph_and_nested_joins_do_not_mix_calls() {
    let (ma, patch, graph) = graph().await;
    let root = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            for _ in 0..3 {
                let graph = graph.clone();
                let result = scope
                    .for_each(
                        (0..8).map(Value::integer).collect(),
                        GroupOptions {
                            concurrency: 3,
                            ..Default::default()
                        },
                        move |child, value| {
                            let graph = graph.clone();
                            async move {
                                let result = child
                                    .join_calls(
                                        vec![(
                                            "nested".into(),
                                            call_body(move |nested| async move {
                                                nested
                                                    .call_subflow(graph, vec![value])?
                                                    .wait()
                                                    .await
                                                    .into_values()
                                            }),
                                        )],
                                        GroupOptions::default(),
                                    )
                                    .await?;
                                result.into_values()
                            }
                        },
                    )
                    .await?;
                assert_eq!(
                    numbers(&result.into_values()?),
                    (0..8).map(|n| n * 2).collect::<Vec<_>>()
                );
            }
            Ok(())
        })
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), root.wait())
        .await
        .unwrap();
    assert!(
        matches!(outcome, ExecutionOutcome::Succeeded),
        "{outcome:?}"
    );
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[test]
fn collect_requires_an_end_and_never_silently_evicts() {
    let mut collector = StreamCollector::new(1);
    collector
        .push(StreamInput {
            stream_id: StreamId(1),
            notification: StreamNotification::Item(Value::integer(3)),
        })
        .unwrap();
    assert!(
        collector
            .push(StreamInput {
                stream_id: StreamId(1),
                notification: StreamNotification::Item(Value::integer(4))
            })
            .is_err()
    );
    assert_eq!(numbers(collector.values()), [3]);
    assert!(
        collector
            .push(StreamInput {
                stream_id: StreamId(1),
                notification: StreamNotification::End(StreamOutcome::Succeeded)
            })
            .is_err()
    );
    assert!(collector.finish().is_err());
    let mut empty = StreamCollector::new(0);
    empty
        .push(StreamInput {
            stream_id: StreamId(2),
            notification: StreamNotification::End(StreamOutcome::Succeeded),
        })
        .unwrap();
    assert!(empty.finish().unwrap().is_empty());
}

#[tokio::test]
async fn abandoning_a_group_cancels_and_joins_its_descendants() {
    run(|scope| async move {
        let (tx, rx) = oneshot::channel();
        let drops = Arc::new(AtomicUsize::new(0));
        let seen = drops.clone();
        let mut group = Box::pin(scope.join_calls(
            vec![(
                "work".into(),
                call_body(move |child| async move {
                    ExecutionLocal::new("test", "local").insert(&child, Dropped(seen))?;
                    tx.send(child.handle()).ok();
                    pending().await
                }),
            )],
            GroupOptions::default(),
        ));
        let child = tokio::select! {
            _ = &mut group => panic!("group should still be running"),
            child = rx => child.unwrap(),
        };
        drop(group);
        assert!(matches!(child.wait().await, ExecutionOutcome::Cancelled));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn patch_stop_releases_queue_receipts_and_parent_cancel_is_not_timeout() {
    let ma = ModularAgent::init().unwrap();
    let patch = ma.new_patch().unwrap();
    ma.start_patch(&patch).await.unwrap();
    let (tx, rx) = oneshot::channel();
    let drops = Arc::new(AtomicUsize::new(0));
    let seen = drops.clone();
    let root = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            let queue = scope.execution_queue(ExecutionQueueOptions {
                capacity: 1,
                ..Default::default()
            })?;
            let (started, ready) = oneshot::channel();
            let active = queue
                .submit(move |child| async move {
                    ExecutionLocal::new("test", "local").insert(&child, Dropped(seen))?;
                    started.send(()).ok();
                    pending().await
                })
                .await?;
            ready.await.unwrap();
            let waiting = queue
                .submit(|_| async { panic!("pending after stop") })
                .await?;
            let call = scope.spawn_call(0, |_| pending())?;
            tx.send((queue, active, waiting, call)).ok();
            pending().await
        })
        .await
        .unwrap();
    let (queue, active, waiting, call) = rx.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), ma.stop_patch(&patch))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(root.wait().await, ExecutionOutcome::Cancelled));
    assert!(matches!(queue.wait().await, ExecutionOutcome::Cancelled));
    assert!(matches!(active.wait().await, RequestResult::Cancelled));
    assert!(matches!(waiting.wait().await, RequestResult::Cancelled));
    assert!(matches!(
        call.timeout(Duration::ZERO).await.outcome,
        ExecutionOutcome::Cancelled
    ));
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[tokio::test]
async fn waiting_admission_resumes_and_failed_jobs_do_not_stop_the_queue() {
    run(|scope| async move {
        let queue = scope.execution_queue(ExecutionQueueOptions {
            capacity: 1,
            ..Default::default()
        })?;
        let (tx, rx) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let first = queue
            .submit(|_| async {
                tx.send(()).ok();
                resume.await.unwrap();
                panic!("job panic")
            })
            .await?;
        rx.await.unwrap();
        let second = queue
            .submit(|_| async { Ok(vec![Value::integer(2)]) })
            .await?;
        let mut third = Box::pin(queue.submit(|_| async { Ok(vec![Value::integer(3)]) }));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut third)
                .await
                .is_err()
        );
        release.send(()).ok();
        let third = third.await?;
        assert!(matches!(
            first.wait().await,
            RequestResult::Completed(CallResult {
                outcome: ExecutionOutcome::Failed(_),
                ..
            })
        ));
        assert_eq!(numbers(&success(second.wait().await)), [2]);
        assert_eq!(numbers(&success(third.wait().await)), [3]);
        assert!(matches!(queue.wait().await, ExecutionOutcome::Succeeded));
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn latest_replaces_pending_requests_and_immediate_drop_resolves_receipts() {
    run(|scope| async move {
        let queue = scope.execution_queue(ExecutionQueueOptions {
            policy: ExecutionPolicy::Latest,
            capacity: 1,
            ..Default::default()
        })?;
        // No await here yields: all three are admitted before the worker is polled.
        let first = queue
            .submit(|_| async { panic!("superseded before starting") })
            .await?;
        let second = queue
            .submit(|_| async { panic!("superseded before starting") })
            .await?;
        let last = queue
            .submit(|_| async { Ok(vec![Value::integer(3)]) })
            .await?;
        assert!(matches!(first.wait().await, RequestResult::Superseded));
        assert!(matches!(second.wait().await, RequestResult::Superseded));
        assert_eq!(numbers(&success(last.wait().await)), [3]);
        queue.wait().await;
        let queue = scope.execution_queue(ExecutionQueueOptions::default())?;
        let receipt = queue.submit(|_| pending()).await?;
        drop(queue);
        assert!(matches!(receipt.wait().await, RequestResult::Cancelled));
        Ok(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multiple_graph_outputs_and_standalone_collect_drain_capacity_one() {
    let (ma, patch, mut graph) = graph().await;
    ma.stop_patch(&patch).await.unwrap();
    let last = ma
        .add_module(
            patch.clone(),
            ma.new_module_spec(CompositionProbe::DEF_NAME).unwrap(),
        )
        .await
        .unwrap();
    ma.add_connection(
        &patch,
        ConnectionSpec {
            source: graph.input.module.clone(),
            source_handle: "out".into(),
            target: last.clone(),
            target_handle: "in".into(),
            policy: Some(EdgePolicy::Wait),
            capacity: Some(1),
        },
    )
    .await
    .unwrap();
    graph.outputs.push(SubflowPort::new(last, "out"));
    ma.start_patch(&patch).await.unwrap();
    let ma2 = ma.clone();
    let root = ma
        .start_execution(&patch, ModuleContext::new(), move |scope| async move {
            for _ in 0..20 {
                let result = scope
                    .call_subflow(graph.clone(), vec![Value::integer(1), Value::integer(2)])?
                    .wait()
                    .await;
                assert_eq!(numbers(&result.into_values()?), [2, 4, 4, 8]);
            }
            // Test standalone Collect on the final port, avoiding any graph fanout.
            let port = graph.outputs.last().unwrap();
            let rx = scope.subscribe_output(&port.module, &port.port, EdgePolicy::Wait, 1)?;
            let output = ma2
                .open_output_stream(scope.context(), &port.module, &port.port)
                .await?;
            let producer = async {
                for n in 0..50 {
                    output.send(Value::integer(n)).await?;
                }
                output.finish(StreamOutcome::Succeeded).await
            };
            let (_, values) = tokio::try_join!(producer, rx.collect(50))?;
            assert_eq!(numbers(&values), (0..50).collect::<Vec<_>>());
            Ok(())
        })
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), root.wait())
        .await
        .unwrap();
    assert!(
        matches!(outcome, ExecutionOutcome::Succeeded),
        "{outcome:?}"
    );
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}
