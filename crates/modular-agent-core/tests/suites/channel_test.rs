extern crate modular_agent_core as ma;

use std::time::Duration;

use ma::test_utils::{ProbeReceiver, TestProbeModule, probe_receiver};
use ma::{ChannelKey, ConnectionSpec, ModularAgent, ModularAgentEvent, ModuleContext, Value};

use crate::common;
use common::modules::{AnnounceStartModule, BlockingStartModule, FailStartModule, PORT_OUT};

const EXT_IN_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
const LOCAL_IN_DEF: &str = "modular_agent_core::channel_module::LocalChannelInModule";

/// How long to wait before concluding that nothing arrives.
const QUIET: Duration = Duration::from_millis(200);

async fn init() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

async fn add_module(
    ma: &ModularAgent,
    patch_id: &str,
    def_name: &str,
    name: Option<&str>,
) -> String {
    let mut spec = ma.new_module_spec(def_name).unwrap();
    if let Some(name) = name {
        spec.configs
            .as_mut()
            .unwrap()
            .set("name".to_string(), Value::string(name));
    }
    ma.add_module(patch_id.to_string(), spec).await.unwrap()
}

/// Adds a probe to the patch, fed by `source`'s `source_port`.
async fn add_probe(
    ma: &ModularAgent,
    patch_id: &str,
    source: &str,
    source_port: &str,
) -> ProbeReceiver {
    let probe_id = add_module(ma, patch_id, TestProbeModule::DEF_NAME, None).await;
    ma.add_connection(
        patch_id,
        ConnectionSpec {
            source: source.to_string(),
            source_handle: source_port.into(),
            target: probe_id.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    probe_receiver(ma, &probe_id).await.unwrap()
}

/// Adds an In module listening to `name`, and a probe on its output.
async fn add_in_and_probe(
    ma: &ModularAgent,
    patch_id: &str,
    def_name: &str,
    name: &str,
) -> (String, ProbeReceiver) {
    let in_id = add_module(ma, patch_id, def_name, Some(name)).await;
    let probe = add_probe(ma, patch_id, &in_id, "value").await;
    (in_id, probe)
}

async fn recv_value(probe: &ProbeReceiver) -> Value {
    probe.recv().await.unwrap().1
}

async fn assert_quiet(probe: &ProbeReceiver) {
    assert!(
        probe.recv_with_timeout(QUIET).await.is_err(),
        "the probe received a value it should not have"
    );
}

/// A value written to a channel goes through the In module like any other
/// input, so the module reports it with `ModuleIn`.
#[tokio::test]
async fn channel_write_arrives_at_in_modules_as_input() {
    let ma = init().await;
    let patch_id = ma.new_patch().unwrap();
    let (ext_in, ext_probe) = add_in_and_probe(&ma, &patch_id, EXT_IN_DEF, "ch_in_ext").await;
    let (local_in, local_probe) = add_in_and_probe(&ma, &patch_id, LOCAL_IN_DEF, "x").await;
    ma.start_patch(&patch_id).await.unwrap();

    let mut inputs = ma.subscribe_to_event(|envelope| match envelope.event {
        ModularAgentEvent::ModuleIn(module_id, port) => Some((module_id, port)),
        _ => None,
    });

    ma.write_channel(
        &ChannelKey::global("ch_in_ext"),
        ModuleContext::new(),
        Value::integer(1),
    )
    .await;
    assert_eq!(recv_value(&ext_probe).await, Value::integer(1));
    assert_eq!(inputs.recv().await.unwrap(), (ext_in, "value".to_string()));
    // The probe's own input.
    inputs.recv().await.unwrap();

    ma.write_channel(
        &ChannelKey::patch(&patch_id, "x"),
        ModuleContext::new(),
        Value::integer(2),
    )
    .await;
    assert_eq!(recv_value(&local_probe).await, Value::integer(2));
    assert_eq!(
        inputs.recv().await.unwrap(),
        (local_in, "value".to_string())
    );

    ma.quit();
}

/// The scope is part of the key: no process-wide name reaches a channel of
/// a patch, and the same name in two patches is two channels.
#[tokio::test]
async fn channel_scopes_do_not_mix() {
    let ma = init().await;
    let patch_a = ma.new_patch().unwrap();
    let patch_b = ma.new_patch().unwrap();
    let (_, probe_a) = add_in_and_probe(&ma, &patch_a, LOCAL_IN_DEF, "x").await;
    let (_, probe_b) = add_in_and_probe(&ma, &patch_b, LOCAL_IN_DEF, "x").await;
    ma.start_patch(&patch_a).await.unwrap();
    ma.start_patch(&patch_b).await.unwrap();

    for name in ["x".to_string(), format!("%{patch_a}/x")] {
        ma.write_channel(
            &ChannelKey::global(name),
            ModuleContext::new(),
            Value::integer(1),
        )
        .await;
    }
    assert_quiet(&probe_a).await;

    ma.write_channel(
        &ChannelKey::patch(&patch_a, "x"),
        ModuleContext::new(),
        Value::integer(2),
    )
    .await;
    assert_eq!(recv_value(&probe_a).await, Value::integer(2));
    assert_quiet(&probe_b).await;

    ma.quit();
}

#[tokio::test]
async fn channel_keeps_its_last_value_until_its_patch_is_removed() {
    let ma = init().await;
    let patch_id = ma.new_patch().unwrap();
    let global = ChannelKey::global("ch_value_global");
    let local = ChannelKey::patch(&patch_id, "x");

    assert_eq!(ma.get_channel_value(&global), None);
    for value in [1, 2] {
        ma.write_channel(&global, ModuleContext::new(), Value::integer(value))
            .await;
        ma.write_channel(&local, ModuleContext::new(), Value::integer(value * 10))
            .await;
    }
    assert_eq!(ma.get_channel_value(&global), Some(Value::integer(2)));
    assert_eq!(ma.get_channel_value(&local), Some(Value::integer(20)));

    // Stopping keeps the values for the next start.
    ma.start_patch(&patch_id).await.unwrap();
    ma.stop_patch(&patch_id).await.unwrap();
    assert_eq!(ma.get_channel_value(&local), Some(Value::integer(20)));

    ma.remove_patch(&patch_id).await.unwrap();
    assert_eq!(ma.get_channel_value(&local), None);
    assert_eq!(ma.get_channel_value(&global), Some(Value::integer(2)));

    ma.quit();
}

/// What a module emits from start() is lost when its target starts after
/// it; what it emits from patch_started() is not.
///
/// Multi-threaded, with a module that is slow to start between the two: a
/// patch_started() sent before the probe is up would run on another worker
/// in the meantime and be lost as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_started_runs_after_every_module_is_started() {
    let ma = init().await;
    let patch_id = ma.new_patch().unwrap();
    // In start order: the announcer, the slow one, the probe.
    let announce_id = add_module(&ma, &patch_id, AnnounceStartModule::DEF_NAME, None).await;
    add_module(&ma, &patch_id, BlockingStartModule::DEF_NAME, None).await;
    let probe = add_probe(&ma, &patch_id, &announce_id, PORT_OUT).await;

    ma.start_patch(&patch_id).await.unwrap();
    assert_eq!(recv_value(&probe).await, Value::string("patch_started"));
    assert_quiet(&probe).await;

    // Started by itself, with the probe already running: both arrive, in
    // this order.
    ma.stop_module(&announce_id).await.unwrap();
    ma.start_module(&announce_id).await.unwrap();
    assert_eq!(recv_value(&probe).await, Value::string("start"));
    assert_eq!(recv_value(&probe).await, Value::string("patch_started"));

    // Already running: nothing is started, so nothing is announced.
    ma.start_module(&announce_id).await.unwrap();
    assert_quiet(&probe).await;

    ma.quit();
}

#[tokio::test]
async fn patch_started_skips_a_module_whose_start_failed() {
    let ma = init().await;
    let patch_id = ma.new_patch().unwrap();
    let failing = add_module(&ma, &patch_id, FailStartModule::DEF_NAME, None).await;
    let probe = add_probe(&ma, &patch_id, &failing, PORT_OUT).await;

    ma.start_patch(&patch_id).await.unwrap();
    assert_quiet(&probe).await;

    ma.quit();
}
