extern crate modular_agent_core as ma;

use std::time::Duration;

use ma::test_utils::{self, ProbeReceiver, probe_receiver, recv_probe, recv_probe_with_timeout};
use ma::{ConnectionSpec, ModularAgent, ModuleContext, Value};

const PATCH: &str = "tests/patches/Std_Sequence_test.json";

const SYNC_DEF: &str = "modular_agent_std::sequence::SyncModule";
const PROBE_DEF: &str = "modular_agent_core::test_utils::TestProbeModule";

#[tokio::test]
async fn test_sequence() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = test_utils::open_and_start_patch(&ma, PATCH).await.unwrap();

    // One input fans out to every output port in order
    test_utils::write_and_expect_local_value(&ma, &patch_id, "seq_in", Value::integer(42))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "seq_0", &Value::integer(42))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "seq_1", &Value::integer(42))
        .await
        .unwrap();

    ma.quit();
}

#[tokio::test]
async fn test_sync_fifo() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = test_utils::open_and_start_patch(&ma, PATCH).await.unwrap();

    // Nothing is emitted until every port has a value
    test_utils::write_and_expect_local_value(&ma, &patch_id, "sync_in0", Value::integer(1))
        .await
        .unwrap();
    test_utils::write_and_expect_local_value(&ma, &patch_id, "sync_in1", Value::integer(2))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "sync_0", &Value::integer(1))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "sync_1", &Value::integer(2))
        .await
        .unwrap();

    // Values queue per port and pair up first-in-first-out
    test_utils::write_and_expect_local_value(&ma, &patch_id, "sync_in0", Value::integer(3))
        .await
        .unwrap();
    test_utils::write_and_expect_local_value(&ma, &patch_id, "sync_in0", Value::integer(4))
        .await
        .unwrap();
    test_utils::write_and_expect_local_value(&ma, &patch_id, "sync_in1", Value::integer(5))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "sync_0", &Value::integer(3))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "sync_1", &Value::integer(5))
        .await
        .unwrap();

    test_utils::write_and_expect_local_value(&ma, &patch_id, "sync_in1", Value::integer(6))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "sync_0", &Value::integer(4))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "sync_1", &Value::integer(6))
        .await
        .unwrap();

    ma.quit();
}

#[tokio::test]
async fn test_sync_context_mode() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = test_utils::open_and_start_patch(&ma, PATCH).await.unwrap();

    // A single trigger fans out through Sequence, so both Sync ports see the
    // same ctx and the pair completes
    test_utils::write_and_expect_local_value(&ma, &patch_id, "syncctx_in", Value::integer(7))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "syncctx_0", &Value::integer(7))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "syncctx_1", &Value::integer(7))
        .await
        .unwrap();

    // The buffer is released on completion, so the next trigger works the same
    test_utils::write_and_expect_local_value(&ma, &patch_id, "syncctx_in", Value::integer(8))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "syncctx_0", &Value::integer(8))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "syncctx_1", &Value::integer(8))
        .await
        .unwrap();

    ma.quit();
}

/// Wire a Sync with `n` ports and the given configs to one probe per output port
/// so emitted ctxs and values can be inspected.
async fn setup_sync_with_probes(
    ma: &ModularAgent,
    n: usize,
    configs: &[(&str, Value)],
) -> (String, Vec<ProbeReceiver>) {
    let patch_id = ma.new_patch().unwrap();

    let sync_def = ma.get_module_definition(SYNC_DEF).unwrap();
    let mut sync_spec = sync_def.to_spec();
    if let Some(spec_configs) = sync_spec.configs.as_mut() {
        spec_configs.set("n".into(), Value::integer(n as i64));
        for (key, value) in configs {
            spec_configs.set((*key).into(), value.clone());
        }
    }
    let sync_id = ma.add_module(patch_id.clone(), sync_spec).await.unwrap();

    let probe_def = ma.get_module_definition(PROBE_DEF).unwrap();
    let mut probe_ids = Vec::new();
    for port in 0..n {
        let probe_id = ma
            .add_module(patch_id.clone(), probe_def.to_spec())
            .await
            .unwrap();
        ma.add_connection(
            &patch_id,
            ConnectionSpec {
                source: sync_id.clone(),
                source_handle: port.to_string(),
                target: probe_id.clone(),
                target_handle: "value".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        probe_ids.push(probe_id);
    }
    ma.start_patch(&patch_id).await.unwrap();

    let mut probes = Vec::new();
    for probe_id in &probe_ids {
        probes.push(probe_receiver(ma, probe_id).await.unwrap());
    }
    (sync_id, probes)
}

async fn setup_ctx_sync_with_probes(ma: &ModularAgent) -> (String, ProbeReceiver, ProbeReceiver) {
    let (sync_id, probes) =
        setup_sync_with_probes(ma, 2, &[("use_ctx", Value::boolean(true))]).await;
    let mut probes = probes.into_iter();
    (sync_id, probes.next().unwrap(), probes.next().unwrap())
}

#[tokio::test]
async fn test_sync_context_mode_keeps_slot_ctx() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probe0, probe1) = setup_ctx_sync_with_probes(&ma).await;

    // Same ctx_key (same id, no map frames) but per-branch frames differ; each
    // slot must be emitted with the ctx its value arrived with
    let base = ModuleContext::new();
    let ctx0 = base.push_frame("branch".into(), Value::string("left"));
    let ctx1 = base.push_frame("branch".into(), Value::string("right"));

    let module = ma.get_module(&sync_id).unwrap();
    {
        let mut guard = module.lock().await;
        guard
            .process(ctx0, "0".into(), Value::integer(10))
            .await
            .unwrap();
        guard
            .process(ctx1, "1".into(), Value::integer(20))
            .await
            .unwrap();
    }

    let (out_ctx0, value0) = recv_probe(&probe0).await.unwrap();
    assert_eq!(value0, Value::integer(10));
    assert_eq!(out_ctx0.id(), base.id());
    assert_eq!(out_ctx0.frames().unwrap()[0].data, Value::string("left"));

    let (out_ctx1, value1) = recv_probe(&probe1).await.unwrap();
    assert_eq!(value1, Value::integer(20));
    assert_eq!(out_ctx1.id(), base.id());
    assert_eq!(out_ctx1.frames().unwrap()[0].data, Value::string("right"));

    ma.quit();
}

#[tokio::test]
async fn test_sync_context_mode_interleaved() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probe0, probe1) = setup_ctx_sync_with_probes(&ma).await;

    // Two flows interleave: flow B completes first even though flow A started
    // first, so values pair by ctx, not by arrival order (FIFO would pair 1
    // with 4 here)
    let ctx_a = ModuleContext::new();
    let ctx_b = ModuleContext::new();

    let module = ma.get_module(&sync_id).unwrap();
    {
        let mut guard = module.lock().await;
        guard
            .process(ctx_a.clone(), "0".into(), Value::integer(1))
            .await
            .unwrap();
        guard
            .process(ctx_b.clone(), "0".into(), Value::integer(3))
            .await
            .unwrap();
        guard
            .process(ctx_b.clone(), "1".into(), Value::integer(4))
            .await
            .unwrap();
    }

    let (out_ctx, value) = recv_probe(&probe0).await.unwrap();
    assert_eq!(value, Value::integer(3));
    assert_eq!(out_ctx.id(), ctx_b.id());
    let (out_ctx, value) = recv_probe(&probe1).await.unwrap();
    assert_eq!(value, Value::integer(4));
    assert_eq!(out_ctx.id(), ctx_b.id());

    {
        let mut guard = module.lock().await;
        guard
            .process(ctx_a.clone(), "1".into(), Value::integer(2))
            .await
            .unwrap();
    }

    let (out_ctx, value) = recv_probe(&probe0).await.unwrap();
    assert_eq!(value, Value::integer(1));
    assert_eq!(out_ctx.id(), ctx_a.id());
    let (out_ctx, value) = recv_probe(&probe1).await.unwrap();
    assert_eq!(value, Value::integer(2));
    assert_eq!(out_ctx.id(), ctx_a.id());

    ma.quit();
}

/// Longer than the `timeout_sec = 1` the tests below set.
const PAST_TIMEOUT: Duration = Duration::from_secs(3);

async fn process(ma: &ModularAgent, sync_id: &str, ctx: &ModuleContext, port: &str, value: i64) {
    let module = ma.get_module(sync_id).unwrap();
    let mut guard = module.lock().await;
    guard
        .process(ctx.clone(), port.into(), Value::integer(value))
        .await
        .unwrap();
}

async fn expect_nothing(probe: &ProbeReceiver, duration: Duration) {
    assert!(recv_probe_with_timeout(probe, duration).await.is_err());
}

fn assert_missing(value: &Value, port: usize) {
    let Value::Error(e) = value else {
        panic!("expected an error value, got {value:?}");
    };
    assert!(e.to_string().contains(&format!("input {port} ")), "{e}");
}

/// Longer than an LLM request that a branch of a flow can be waiting for.
const SLOW_BRANCH: Duration = Duration::from_secs(61);

/// Feeds the two inputs of one flow to a context-mode Sync, the second one
/// `SLOW_BRANCH` after the first.
async fn sync_with_a_slow_branch(
    ma: &ModularAgent,
    configs: &[(&str, Value)],
) -> Vec<ProbeReceiver> {
    let mut all = vec![("use_ctx", Value::boolean(true))];
    all.extend(configs.iter().cloned());
    let (sync_id, probes) = setup_sync_with_probes(ma, 2, &all).await;
    let ctx = ModuleContext::new();
    process(ma, &sync_id, &ctx, "0", 1).await;
    crate::pass_time(SLOW_BRANCH).await;
    process(ma, &sync_id, &ctx, "1", 2).await;
    probes
}

#[tokio::test]
async fn test_sync_context_mode_waits_for_a_slow_branch() {
    let ma = test_utils::setup_modular_agent().await;
    let probes = sync_with_a_slow_branch(&ma, &[]).await;

    let (_, value) = recv_probe(&probes[0]).await.unwrap();
    assert_eq!(value, Value::integer(1));
    let (_, value) = recv_probe(&probes[1]).await.unwrap();
    assert_eq!(value, Value::integer(2));

    ma.quit();
}

#[tokio::test]
async fn test_sync_context_mode_drops_inputs_after_ttl() {
    let ma = test_utils::setup_modular_agent().await;
    let probes = sync_with_a_slow_branch(&ma, &[("ttl_sec", Value::integer(60))]).await;

    expect_nothing(&probes[0], Duration::from_millis(300)).await;
    expect_nothing(&probes[1], Duration::from_millis(10)).await;

    ma.quit();
}

#[tokio::test]
async fn test_sync_timeout_fifo() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probes) =
        setup_sync_with_probes(&ma, 2, &[("timeout_sec", Value::integer(1))]).await;

    // Only port 0 gets a value: the set waits for the timeout, then goes ahead
    // with an error value in place of the missing input
    let ctx = ModuleContext::new();
    process(&ma, &sync_id, &ctx, "0", 1).await;
    expect_nothing(&probes[0], Duration::from_millis(300)).await;

    let (out_ctx, value) = recv_probe_with_timeout(&probes[0], PAST_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(value, Value::integer(1));
    assert_eq!(out_ctx.id(), ctx.id());
    let (out_ctx, value) = recv_probe(&probes[1]).await.unwrap();
    assert_missing(&value, 1);
    assert_eq!(out_ctx.id(), ctx.id());

    // Without flows to tell sets apart, the late input starts the next set
    let late = ModuleContext::new();
    process(&ma, &sync_id, &late, "1", 2).await;
    let (_, value) = recv_probe_with_timeout(&probes[0], PAST_TIMEOUT)
        .await
        .unwrap();
    assert_missing(&value, 0);
    let (out_ctx, value) = recv_probe(&probes[1]).await.unwrap();
    assert_eq!(value, Value::integer(2));
    assert_eq!(out_ctx.id(), late.id());

    ma.quit();
}

#[tokio::test]
async fn test_sync_timeout_context_mode() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probes) = setup_sync_with_probes(
        &ma,
        2,
        &[
            ("use_ctx", Value::boolean(true)),
            ("timeout_sec", Value::integer(1)),
        ],
    )
    .await;

    let ctx = ModuleContext::new();
    process(&ma, &sync_id, &ctx, "1", 1).await;
    expect_nothing(&probes[1], Duration::from_millis(300)).await;

    let (out_ctx, value) = recv_probe_with_timeout(&probes[0], PAST_TIMEOUT)
        .await
        .unwrap();
    assert_missing(&value, 0);
    assert_eq!(out_ctx.id(), ctx.id());
    let (out_ctx, value) = recv_probe(&probes[1]).await.unwrap();
    assert_eq!(value, Value::integer(1));
    assert_eq!(out_ctx.id(), ctx.id());

    // The input that arrives after its set went ahead is dropped: it neither
    // completes anything nor times out as a set of its own
    process(&ma, &sync_id, &ctx, "0", 2).await;
    expect_nothing(&probes[0], Duration::from_millis(1500)).await;
    expect_nothing(&probes[1], Duration::from_millis(10)).await;

    ma.quit();
}

#[tokio::test]
async fn test_sync_timeout_not_cut_short_by_ttl() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probes) = setup_sync_with_probes(
        &ma,
        2,
        &[
            ("use_ctx", Value::boolean(true)),
            ("timeout_sec", Value::integer(1)),
            ("ttl_sec", Value::integer(1)),
        ],
    )
    .await;

    // The waiting value is still there when the set times out, although its
    // ttl is no longer than the timeout
    let ctx = ModuleContext::new();
    process(&ma, &sync_id, &ctx, "0", 1).await;
    let (_, value) = recv_probe_with_timeout(&probes[0], PAST_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(value, Value::integer(1));
    let (_, value) = recv_probe(&probes[1]).await.unwrap();
    assert_missing(&value, 1);

    ma.quit();
}

#[tokio::test]
async fn test_sync_timeout_leaves_complete_sets_alone() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probes) = setup_sync_with_probes(
        &ma,
        2,
        &[
            ("use_ctx", Value::boolean(true)),
            ("timeout_sec", Value::integer(1)),
        ],
    )
    .await;

    let ctx = ModuleContext::new();
    process(&ma, &sync_id, &ctx, "0", 1).await;
    process(&ma, &sync_id, &ctx, "1", 2).await;
    let (_, value) = recv_probe(&probes[0]).await.unwrap();
    assert_eq!(value, Value::integer(1));
    let (_, value) = recv_probe(&probes[1]).await.unwrap();
    assert_eq!(value, Value::integer(2));

    // Nothing more comes out when the timeout of the completed set passes, and
    // the flow can go through again
    expect_nothing(&probes[0], Duration::from_millis(1500)).await;
    process(&ma, &sync_id, &ctx, "0", 3).await;
    process(&ma, &sync_id, &ctx, "1", 4).await;
    let (_, value) = recv_probe(&probes[0]).await.unwrap();
    assert_eq!(value, Value::integer(3));
    let (_, value) = recv_probe(&probes[1]).await.unwrap();
    assert_eq!(value, Value::integer(4));

    ma.quit();
}

#[tokio::test]
async fn test_sync_min_inputs_fifo() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probes) =
        setup_sync_with_probes(&ma, 3, &[("min_inputs", Value::integer(2))]).await;

    // The second input lets the set go ahead without waiting for the third
    let ctx = ModuleContext::new();
    process(&ma, &sync_id, &ctx, "2", 1).await;
    expect_nothing(&probes[2], Duration::from_millis(100)).await;
    process(&ma, &sync_id, &ctx, "0", 2).await;

    let (_, value) = recv_probe(&probes[0]).await.unwrap();
    assert_eq!(value, Value::integer(2));
    let (_, value) = recv_probe(&probes[1]).await.unwrap();
    assert_missing(&value, 1);
    let (_, value) = recv_probe(&probes[2]).await.unwrap();
    assert_eq!(value, Value::integer(1));

    ma.quit();
}

#[tokio::test]
async fn test_sync_min_inputs_context_mode() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probes) = setup_sync_with_probes(
        &ma,
        3,
        &[
            ("use_ctx", Value::boolean(true)),
            ("min_inputs", Value::integer(2)),
        ],
    )
    .await;

    // Another flow in between does not count towards this flow's inputs
    let ctx = ModuleContext::new();
    let other = ModuleContext::new();
    process(&ma, &sync_id, &ctx, "0", 1).await;
    process(&ma, &sync_id, &other, "1", 9).await;
    expect_nothing(&probes[0], Duration::from_millis(100)).await;
    process(&ma, &sync_id, &ctx, "1", 2).await;

    let (out_ctx, value) = recv_probe(&probes[0]).await.unwrap();
    assert_eq!(value, Value::integer(1));
    assert_eq!(out_ctx.id(), ctx.id());
    let (out_ctx, value) = recv_probe(&probes[1]).await.unwrap();
    assert_eq!(value, Value::integer(2));
    assert_eq!(out_ctx.id(), ctx.id());
    let (out_ctx, value) = recv_probe(&probes[2]).await.unwrap();
    assert_missing(&value, 2);
    assert_eq!(out_ctx.id(), ctx.id());

    // The third input of the flow that went ahead is dropped
    process(&ma, &sync_id, &ctx, "2", 3).await;
    expect_nothing(&probes[2], Duration::from_millis(100)).await;

    ma.quit();
}

#[tokio::test]
async fn test_sync_stop_cancels_timeout() {
    let ma = test_utils::setup_modular_agent().await;
    let (sync_id, probes) =
        setup_sync_with_probes(&ma, 2, &[("timeout_sec", Value::integer(1))]).await;

    process(&ma, &sync_id, &ModuleContext::new(), "0", 1).await;
    {
        let module = ma.get_module(&sync_id).unwrap();
        module.lock().await.stop().await.unwrap();
    }

    expect_nothing(&probes[0], Duration::from_millis(1500)).await;
    expect_nothing(&probes[1], Duration::from_millis(10)).await;

    ma.quit();
}
