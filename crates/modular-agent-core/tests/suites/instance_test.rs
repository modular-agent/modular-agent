extern crate modular_agent_core as ma;

use std::sync::atomic::Ordering;
use std::time::Duration;

use ma::test_utils::ProbeReceiver;
use ma::{
    ChannelKey, ChannelScope, ConnectionSpec, Error, InstanceId, InstanceLifetime, ModularAgent,
    ModularAgentEvent, ModuleConfigs, ModuleContext, PatchSpec, Value,
};
use serial_test::serial;

use crate::common::modules::{
    CONFIG_DELAY_MS, CONFIG_HOLD, CONFIG_VALUE, CounterModule, EmitConfigModule,
    FreshContextModule, PORT_COUNT, PORT_IN, PORT_OUT, SlowForwardModule, TRACKED_ALIVE,
    TrackedForwardModule,
};
use crate::common::net::Net;

const EXT_IN_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
const EXT_OUT_DEF: &str = "modular_agent_core::channel_module::ExternalChannelOutModule";
const LOCAL_IN_DEF: &str = "modular_agent_core::channel_module::LocalChannelInModule";
const LOCAL_OUT_DEF: &str = "modular_agent_core::channel_module::LocalChannelOutModule";
const ENTER_DEF: &str = "modular_agent_core::instance_module::EnterInstanceModule";
const EXIT_DEF: &str = "modular_agent_core::instance_module::ExitInstanceModule";

const PROBE_IN: &str = "value";

/// The port Enter Instance and Exit Instance take values on and pass them
/// on from.
const VALUE: &str = "value";

/// The path the Enter Instance modules of these tests read the key at.
const KEY: &str = "key";

/// How long to wait before concluding that nothing arrives.
const QUIET: Duration = Duration::from_millis(200);

async fn setup() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

fn json(value: serde_json::Value) -> Value {
    Value::from_json(value).unwrap()
}

/// A value an Enter Instance reading `key` runs in the instance `key` names.
fn keyed(key: &str) -> Value {
    json(serde_json::json!({ (KEY): key }))
}

/// A value that tells one config or message from another.
fn numbered(n: i64) -> Value {
    json(serde_json::json!({ "n": n }))
}

async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting until {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn instance_count(net: &Net) -> usize {
    net.ma.get_patch_instances(&net.patch_id).unwrap().len()
}

async fn expect_quiet(probe: &ProbeReceiver) {
    assert!(probe.recv_with_timeout(QUIET).await.is_err());
}

/// An Exit Instance feeding a probe: the way out of the instances for
/// `module`'s `out_port`. Returns the probe.
async fn exit_to_probe(net: &Net, module: &str, out_port: &str) -> String {
    let exit = net.module(EXIT_DEF, &[]).await;
    let probe = net.probe().await;
    net.connect((module, out_port), (&exit, VALUE)).await;
    net.connect((&exit, VALUE), (&probe, PROBE_IN)).await;
    probe
}

/// source -> Enter Instance -> `target`, with the Enter Instance reading the
/// key at `key_path`. Returns the source. With an empty path, what the
/// source emits runs in the primary instance.
async fn entry(net: &Net, key_path: &str, target: (&str, &str)) -> String {
    let source = net.source().await;
    let enter = net
        .module(ENTER_DEF, &[("key", Value::string(key_path))])
        .await;
    net.connect((&source, PORT_OUT), (&enter, VALUE)).await;
    net.connect((&enter, VALUE), target).await;
    source
}

/// source -> Enter Instance -> `module` -> Exit Instance -> probe, where only
/// `module` is copied for each instance and the Enter Instance reads the key
/// at `key`. Returns the source and the probe's receiver.
async fn keyed_net(net: &Net, module: &str, out_port: &str) -> (String, ProbeReceiver) {
    let source = entry(net, KEY, (module, PORT_IN)).await;
    let probe = exit_to_probe(net, module, out_port).await;
    net.start().await;
    (source, net.probe_receiver(&probe).await)
}

#[tokio::test]
async fn each_key_gets_an_instance_with_state_of_its_own() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    for (key, expected) in [("a", 1), ("a", 2), ("b", 1), ("a", 3), ("b", 2)] {
        net.emit(&source, keyed(key)).await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "key {key}");
        let ctx_key = ctx.key().expect("the flow keeps its key");
        assert_eq!(ctx_key.patch_id(), net.patch_id);
        assert_eq!(ctx_key.id().value, key);
    }

    let node_id = ma.get_module_spec(&counter).await.unwrap().node_id;
    let instances = ma.get_patch_instances(&net.patch_id).unwrap();
    assert_eq!(
        instances
            .iter()
            .map(|instance| instance.id.value.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    let mut copies = Vec::new();
    for instance in &instances {
        assert_eq!(instance.id.lifetime, InstanceLifetime::Persistent);
        assert!(!instance.stale);
        // Only the per-instance node is copied.
        assert_eq!(instance.modules.len(), 1);
        copies.push(instance.modules[&node_id].clone());
    }
    assert_ne!(copies[0], copies[1]);
    assert!(!copies.contains(&counter));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
#[serial(external_group)]
async fn flows_without_a_key_of_the_patch_run_in_the_primary_instance() {
    let ma = setup().await;

    let net = Net::new(&ma);
    let ext_in = net
        .module(EXT_IN_DEF, &[("name", Value::string("instance_in"))])
        .await;
    let enter = net.module(ENTER_DEF, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.connect((&ext_in, "value"), (&enter, VALUE)).await;
    net.connect((&enter, VALUE), (&counter, PORT_IN)).await;
    let probe = exit_to_probe(&net, &counter, PORT_COUNT).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // No key at all.
    ma.write_channel(
        &ChannelKey::global("instance_in"),
        ModuleContext::new(),
        Value::integer(0),
    )
    .await;
    let (ctx, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));
    assert!(ctx.key().is_none());

    // The key of another patch, which hands the flow over.
    let other = Net::new(&ma);
    let exit = other.module(EXIT_DEF, &[]).await;
    let ext_out = other
        .module(EXT_OUT_DEF, &[("name", Value::string("instance_in"))])
        .await;
    let source = entry(&other, KEY, (&exit, VALUE)).await;
    other.connect((&exit, VALUE), (&ext_out, "value")).await;
    other.start().await;

    other.emit(&source, keyed("a")).await;
    let (ctx, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(2));
    assert_eq!(ctx.key().unwrap().patch_id(), other.patch_id);

    assert_eq!(instance_count(&net), 0);
    assert_eq!(instance_count(&other), 0);

    other.stop().await;
    net.stop().await;
    ma.quit();
}

/// `from` -> Exit Instance -> a shared module -> Enter Instance -> `to`: the
/// way a flow leaves its instance and comes back.
async fn through_a_shared_module(net: &Net, from: &str, to: &str) {
    let exit = net.module(EXIT_DEF, &[]).await;
    let shared = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let enter = net.module(ENTER_DEF, &[]).await;
    net.connect((from, PORT_OUT), (&exit, VALUE)).await;
    net.connect((&exit, VALUE), (&shared, PORT_IN)).await;
    net.connect((&shared, PORT_OUT), (&enter, VALUE)).await;
    net.connect((&enter, VALUE), (to, PORT_IN)).await;
}

#[tokio::test]
async fn a_flow_returns_to_its_instance_through_a_shared_module() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let first = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let source = entry(&net, KEY, (&first, PORT_IN)).await;
    let primary = entry(&net, "", (&first, PORT_IN)).await;
    through_a_shared_module(&net, &first, &counter).await;
    let probe = exit_to_probe(&net, &counter, PORT_COUNT).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // Counted in one counter, the three "a" would not restart at "b".
    for (key, expected) in [("a", 1), ("a", 2), ("b", 1), ("a", 3)] {
        net.emit(&source, keyed(key)).await;
        let (_, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "key {key}");
    }
    // The primary instance has seen none of them.
    net.emit(&primary, Value::integer(0)).await;
    let (_, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_flow_started_inside_an_instance_carries_its_key() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let fresh = net.module(FreshContextModule::DEF_NAME, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let source = entry(&net, KEY, (&fresh, PORT_IN)).await;
    let primary = entry(&net, "", (&fresh, PORT_IN)).await;
    through_a_shared_module(&net, &fresh, &counter).await;
    let probe = exit_to_probe(&net, &counter, PORT_COUNT).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    for (key, expected) in [("a", 1), ("a", 2), ("b", 1)] {
        net.emit(&source, keyed(key)).await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "key {key}");
        assert_eq!(ctx.key().unwrap().id().value, key);
    }
    // In the primary instance a new flow stays without a key.
    net.emit(&primary, Value::integer(0)).await;
    let (ctx, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));
    assert!(ctx.key().is_none());

    net.stop().await;
    ma.quit();
}

/// source -> Enter Instance -> `module` -> Exit Instance -> probe, where
/// only `module` is copied for each instance and the Enter Instance reads no
/// key, so a flow keeps the one it has.
async fn scoped_net(net: &Net, module: &str, out_port: &str) -> (String, ProbeReceiver) {
    let source = entry(net, "", (module, PORT_IN)).await;
    let probe = exit_to_probe(net, module, out_port).await;
    net.start().await;
    (source, net.probe_receiver(&probe).await)
}

#[tokio::test]
#[serial(tracked_modules)]
async fn a_scoped_instance_goes_with_the_last_reference_to_its_key() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let tracked = net.module(TrackedForwardModule::DEF_NAME, &[]).await;
    let (source, probe) = scoped_net(&net, &tracked, PORT_OUT).await;
    let alive = TRACKED_ALIVE.load(Ordering::SeqCst);

    let scoped = ma.create_scoped_instance(&net.patch_id).await.unwrap();
    assert_eq!(scoped.id().lifetime, InstanceLifetime::Scoped);
    assert_eq!(TRACKED_ALIVE.load(Ordering::SeqCst), alive + 1);
    let instances = ma.get_patch_instances(&net.patch_id).unwrap();
    assert_eq!(instances.len(), 1);
    let copy = instances[0].modules.values().next().unwrap().clone();
    assert!(ma.get_module(&copy).is_some());

    net.emit_in(
        &source,
        scoped.enter(&ModuleContext::new()),
        Value::integer(7),
    )
    .await;
    let (ctx, value) = probe.recv().await.unwrap();
    assert_eq!(value, Value::integer(7));
    assert_eq!(ctx.key().unwrap().id(), scoped.id());

    // The context still holds the key.
    drop(scoped);
    tokio::time::sleep(QUIET).await;
    assert_eq!(instance_count(&net), 1);

    drop(ctx);
    until("the instance is released", || instance_count(&net) == 0).await;
    assert!(ma.get_module(&copy).is_none());
    // Dropped only once its loop has ended as well.
    until("the copy is dropped", || {
        TRACKED_ALIVE.load(Ordering::SeqCst) == alive
    })
    .await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn values_under_way_are_processed_after_the_issuer_lets_go() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let slow = net
        .module(
            SlowForwardModule::DEF_NAME,
            &[(CONFIG_DELAY_MS, Value::integer(100))],
        )
        .await;
    let (source, probe) = scoped_net(&net, &slow, PORT_OUT).await;

    let scoped = ma.create_scoped_instance(&net.patch_id).await.unwrap();
    for n in 0..3 {
        net.emit_in(
            &source,
            scoped.enter(&ModuleContext::new()),
            Value::integer(n),
        )
        .await;
    }
    drop(scoped);

    for n in 0..3 {
        let (_, value) = probe.recv().await.unwrap();
        assert_eq!(value, Value::integer(n));
    }
    until("the instance is released", || instance_count(&net) == 0).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
#[serial(tracked_modules)]
async fn a_held_context_keeps_a_scoped_instance_only_until_the_timeout() {
    let ma = setup().await;
    ma.set_instance_release_timeout(Duration::from_millis(300));
    let net = Net::new(&ma);
    let holder = net
        .module(
            TrackedForwardModule::DEF_NAME,
            &[(CONFIG_HOLD, Value::integer(1))],
        )
        .await;
    let (source, probe) = scoped_net(&net, &holder, PORT_OUT).await;
    let alive = TRACKED_ALIVE.load(Ordering::SeqCst);

    let scoped = ma.create_scoped_instance(&net.patch_id).await.unwrap();
    net.emit_in(
        &source,
        scoped.enter(&ModuleContext::new()),
        Value::integer(1),
    )
    .await;
    drop(probe.recv().await.unwrap());

    // The copy keeps the context, and with it the key.
    drop(scoped);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(instance_count(&net), 1);

    until("the instance is released", || instance_count(&net) == 0).await;
    until("the copy is dropped", || {
        TRACKED_ALIVE.load(Ordering::SeqCst) == alive
    })
    .await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_value_for_a_released_scoped_instance_does_not_bring_it_back() {
    let ma = setup().await;
    ma.set_instance_release_timeout(Duration::from_millis(50));
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let (source, probe) = scoped_net(&net, &counter, PORT_COUNT).await;

    let scoped = ma.create_scoped_instance(&net.patch_id).await.unwrap();
    let ctx = scoped.enter(&ModuleContext::new());
    net.emit_in(&source, ctx.clone(), Value::integer(0)).await;
    let (_, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));

    // `ctx` outlives the instance, like a value held up somewhere.
    drop(scoped);
    until("the instance is released", || instance_count(&net) == 0).await;

    net.emit_in(&source, ctx.clone(), Value::integer(0)).await;
    expect_quiet(&probe).await;
    assert_eq!(instance_count(&net), 0);

    // The primary instance was not given it either.
    net.emit(&source, Value::integer(0)).await;
    let (_, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_edit_reaches_the_primary_instance_and_the_instances_made_after_it() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let emit = net
        .module(EmitConfigModule::DEF_NAME, &[(CONFIG_VALUE, numbered(1))])
        .await;
    let primary = entry(&net, "", (&emit, PORT_IN)).await;
    let (source, probe) = keyed_net(&net, &emit, PORT_OUT).await;

    let send = |source: &str, value: Value| {
        let (net, source, probe) = (net.clone(), source.to_string(), probe.clone());
        async move {
            net.emit(&source, value).await;
            probe.recv().await.unwrap().1
        }
    };

    assert_eq!(send(&source, keyed("a")).await, numbered(1));

    let mut configs = ModuleConfigs::new();
    configs.set(CONFIG_VALUE.to_string(), numbered(10));
    ma.set_module_configs(emit.clone(), configs).await.unwrap();

    // The primary instance has the edit by the time it takes a value.
    assert_eq!(send(&primary, Value::integer(0)).await, numbered(10));
    // An instance made before the edit runs as it was made.
    assert_eq!(send(&source, keyed("a")).await, numbered(1));
    // One made after it is a copy of the edited patch.
    assert_eq!(send(&source, keyed("b")).await, numbered(10));

    // A config edit leaves the structure alone; adding a module does not.
    let stale = |ma: &ModularAgent| -> Vec<(String, bool)> {
        ma.get_patch_instances(&net.patch_id)
            .unwrap()
            .into_iter()
            .map(|instance| (instance.id.value, instance.stale))
            .collect()
    };
    assert_eq!(stale(&ma), [("a".into(), false), ("b".into(), false)]);
    // Neither does moving a node or the viewport: a host redraws, and the
    // instances run what a new one would.
    ma.update_module_spec(&emit, &serde_json::json!({ "x": 10 }))
        .await
        .unwrap();
    ma.update_patch_spec(
        &net.patch_id,
        &serde_json::json!({ "viewport": { "zoom": 2 } }),
    )
    .await
    .unwrap();
    assert_eq!(stale(&ma), [("a".into(), false), ("b".into(), false)]);
    let spare = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    assert_eq!(stale(&ma), [("a".into(), true), ("b".into(), true)]);
    assert_eq!(send(&source, keyed("c")).await, numbered(10));
    assert_eq!(
        stale(&ma),
        [("a".into(), true), ("b".into(), true), ("c".into(), false)]
    );
    // A module's ports are part of what an instance is made from.
    ma.update_module_spec(&spare, &serde_json::json!({ "outputs": ["other"] }))
        .await
        .unwrap();
    assert_eq!(
        stale(&ma),
        [("a".into(), true), ("b".into(), true), ("c".into(), true)]
    );

    net.stop().await;
    ma.quit();
}

/// Waits until `module_id`'s `value` config is `expected`.
async fn until_config_is(ma: &ModularAgent, module_id: &str, expected: &Value) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let spec = ma.get_module_spec(module_id).await.unwrap();
        if spec.configs.unwrap().get(CONFIG_VALUE).ok() == Some(expected) {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "config not applied");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_config_connection_into_an_instance_follows_the_key() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let emit = net
        .module(EmitConfigModule::DEF_NAME, &[(CONFIG_VALUE, numbered(1))])
        .await;
    let config_port = format!("config:{CONFIG_VALUE}");
    let config_source = entry(&net, KEY, (&emit, &config_port)).await;
    let config_primary = entry(&net, "", (&emit, &config_port)).await;
    let primary = entry(&net, "", (&emit, PORT_IN)).await;
    let (source, probe) = keyed_net(&net, &emit, PORT_OUT).await;

    let send = |source: &str, value: Value| {
        let (net, source, probe) = (net.clone(), source.to_string(), probe.clone());
        async move {
            net.emit(&source, value).await;
            probe.recv().await.unwrap().1
        }
    };

    assert_eq!(send(&source, keyed("a")).await, numbered(1));
    let node_id = ma.get_module_spec(&emit).await.unwrap().node_id;
    let copy = ma.get_patch_instances(&net.patch_id).unwrap()[0].modules[&node_id].clone();

    // A config value with a key goes to the copy of the instance.
    let for_a = json(serde_json::json!({ (KEY): "a", "n": 10 }));
    net.emit(&config_source, for_a.clone()).await;
    until_config_is(&ma, &copy, &for_a).await;
    assert_eq!(send(&source, keyed("a")).await, for_a);
    assert_eq!(send(&primary, Value::integer(0)).await, numbered(1));

    // One without a key goes to the primary instance, and to the instances
    // made from it afterwards.
    net.emit(&config_primary, numbered(100)).await;
    until_config_is(&ma, &emit, &numbered(100)).await;
    assert_eq!(send(&primary, Value::integer(0)).await, numbered(100));
    assert_eq!(send(&source, keyed("a")).await, for_a);
    assert_eq!(send(&source, keyed("b")).await, numbered(100));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn at_the_limit_no_further_instance_is_made() {
    let ma = setup().await;
    ma.set_max_instances(1);
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    net.emit(&source, keyed("b")).await;
    expect_quiet(&probe).await;
    assert!(matches!(
        ma.create_scoped_instance(&net.patch_id).await,
        Err(Error::TooManyInstances(1))
    ));
    assert_eq!(instance_count(&net), 1);

    // The instance that exists keeps working.
    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn stopping_the_patch_releases_its_instances() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    for key in ["a", "b"] {
        net.emit(&source, keyed(key)).await;
        probe.recv().await.unwrap();
    }
    let copies: Vec<String> = ma
        .get_patch_instances(&net.patch_id)
        .unwrap()
        .iter()
        .flat_map(|instance| instance.modules.values().cloned())
        .collect();
    assert_eq!(copies.len(), 2);

    net.stop().await;
    assert_eq!(instance_count(&net), 0);
    for copy in &copies {
        assert!(ma.get_module(copy).is_none());
    }
    assert!(matches!(
        ma.create_scoped_instance(&net.patch_id).await,
        Err(Error::PatchNotRunning(_))
    ));

    // A new run starts without them.
    net.start().await;
    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_copy_cannot_be_removed_from_the_patch() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    net.emit(&source, keyed("a")).await;
    probe.recv().await.unwrap();
    let instances = ma.get_patch_instances(&net.patch_id).unwrap();
    let copy = instances[0].modules.values().next().unwrap();

    assert!(matches!(
        ma.remove_module(&net.patch_id, copy).await,
        Err(Error::ModuleNotInPatch(_))
    ));
    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn local_channels_are_separate_for_each_instance() {
    let ma = setup().await;
    let mut events = ma.subscribe();
    let net = Net::new(&ma);
    let name = [("name", Value::string("ch"))];
    let local_out = net.module(LOCAL_OUT_DEF, &name).await;
    let local_in = net.module(LOCAL_IN_DEF, &name).await;
    let source = entry(&net, KEY, (&local_out, "value")).await;
    let primary = entry(&net, "", (&local_out, "value")).await;
    let probe = exit_to_probe(&net, &local_in, "value").await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // With one channel for the whole patch, every Local In would hear each
    // value: the primary one and a copy per instance.
    let message = |key: &str, n: i64| json(serde_json::json!({ (KEY): key, "n": n }));
    for (key, n) in [("a", 1), ("b", 2), ("a", 3)] {
        net.emit(&source, message(key, n)).await;
        let (ctx, value) = probe.recv().await.unwrap();
        assert_eq!(value, message(key, n));
        assert_eq!(ctx.key().unwrap().id().value, key);
        expect_quiet(&probe).await;
    }
    net.emit(&primary, Value::integer(4)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(4));
    expect_quiet(&probe).await;

    let mut scopes = Vec::new();
    while let Ok(envelope) = events.try_recv() {
        if let ModularAgentEvent::ChannelUpdated { channel, .. } = envelope.event {
            scopes.push(match channel.scope {
                ChannelScope::Instance { instance, .. } => instance.value,
                ChannelScope::Patch(_) => "primary".to_string(),
                _ => "global".to_string(),
            });
        }
    }
    assert_eq!(scopes, ["a", "b", "a", "primary"]);

    // The channels of the instances go with them.
    let instance = ma.get_patch_instances(&net.patch_id).unwrap()[0].id.clone();
    let channel = ChannelKey::instance(net.patch_id.clone(), instance, "ch");
    assert_eq!(ma.get_channel_value(&channel), Some(message("a", 3)));
    net.stop().await;
    assert_eq!(ma.get_channel_value(&channel), None);

    ma.quit();
}

#[tokio::test]
async fn a_copy_knows_its_instance() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    net.emit(&source, keyed("a")).await;
    probe.recv().await.unwrap();

    let instances = ma.get_patch_instances(&net.patch_id).unwrap();
    let copy = ma
        .get_module(instances[0].modules.values().next().unwrap())
        .unwrap();
    assert_eq!(copy.lock().await.instance(), Some(&instances[0].id));
    let primary = ma.get_module(&counter).unwrap();
    assert_eq!(primary.lock().await.instance(), None);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_keeps_the_connections_it_was_made_with() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let primary = entry(&net, "", (&counter, PORT_IN)).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    net.emit(&source, keyed("a")).await;
    let (_, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));

    // The Exit Instance is the only module fed by the counter.
    let to_exit = ma
        .get_patch_spec(&net.patch_id)
        .await
        .unwrap()
        .connections
        .into_iter()
        .find(|connection| connection.source == counter)
        .unwrap();
    ma.remove_connection(&net.patch_id, &to_exit).await.unwrap();

    // Gone from the primary instance at once, kept by the instance made
    // before, absent from the one made after.
    net.emit(&primary, Value::integer(0)).await;
    expect_quiet(&probe).await;
    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));
    net.emit(&source, keyed("b")).await;
    expect_quiet(&probe).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn values_for_a_node_an_instance_does_not_have_are_discarded() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let primary = entry(&net, "", (&counter, PORT_IN)).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    // A second per-instance node, fed by the same Enter Instance modules.
    let connections = ma.get_patch_spec(&net.patch_id).await.unwrap().connections;
    let added = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    for connection in &connections {
        if connection.target == counter {
            net.connect((&connection.source, VALUE), (&added, PORT_IN))
                .await;
        }
    }
    let added_probe = exit_to_probe(&net, &added, PORT_OUT).await;
    let added_exit = ma
        .get_patch_spec(&net.patch_id)
        .await
        .unwrap()
        .connections
        .into_iter()
        .find(|connection| connection.source == added)
        .unwrap()
        .target;
    for module in [&added, &added_exit, &added_probe] {
        ma.start_module(module).await.unwrap();
    }
    let added_probe = net.probe_receiver(&added_probe).await;

    // Instance "a" was made without the node; the rest of it still runs.
    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));
    expect_quiet(&added_probe).await;

    // The primary instance and a new one have it.
    net.emit(&primary, Value::integer(0)).await;
    assert_eq!(added_probe.recv().await.unwrap().1, Value::integer(0));
    net.emit(&source, keyed("b")).await;
    assert_eq!(added_probe.recv().await.unwrap().1, keyed("b"));

    // Removing a shared module an instance sends to costs it those values
    // and nothing else.
    let old_exit = connections
        .into_iter()
        .find(|connection| connection.source == counter)
        .unwrap()
        .target;
    ma.remove_module(&net.patch_id, &old_exit).await.unwrap();
    net.emit(&source, keyed("b")).await;
    assert_eq!(added_probe.recv().await.unwrap().1, keyed("b"));

    net.stop().await;
    ma.quit();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn values_arriving_at_once_for_a_new_key_share_one_instance() {
    const SOURCES: usize = 8;
    const PER_SOURCE: i64 = 25;

    let ma = setup().await;
    let net = Net::new(&ma);
    let enter = net.module(ENTER_DEF, &[("key", Value::string(KEY))]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.connect((&enter, VALUE), (&counter, PORT_IN)).await;
    let probe = exit_to_probe(&net, &counter, PORT_COUNT).await;
    let mut sources = Vec::new();
    for _ in 0..SOURCES {
        let source = net.source().await;
        net.connect((&source, PORT_OUT), (&enter, VALUE)).await;
        sources.push(source);
    }
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    let emitters: Vec<_> = sources
        .into_iter()
        .map(|source| {
            let net = net.clone();
            tokio::spawn(async move {
                for _ in 0..PER_SOURCE {
                    net.emit(&source, keyed("x")).await;
                }
            })
        })
        .collect();
    for emitter in emitters {
        emitter.await.unwrap();
    }

    let total = SOURCES as i64 * PER_SOURCE;
    let mut last = 0;
    for _ in 0..total {
        let (_, count) = probe.recv().await.unwrap();
        last = last.max(count.as_i64().unwrap());
    }
    // One counter saw them all.
    assert_eq!(last, total);
    assert_eq!(instance_count(&net), 1);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn nothing_is_per_instance_in_a_patch_without_an_entry() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let source = net.source().await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    net.connect((&source, PORT_OUT), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&probe, PROBE_IN))
        .await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // An instance of such a patch has nothing to copy, so a flow with its
    // key runs in the modules the patch has.
    let scoped = ma.create_scoped_instance(&net.patch_id).await.unwrap();
    assert!(
        ma.get_patch_instances(&net.patch_id).unwrap()[0]
            .modules
            .is_empty()
    );
    for (ctx, expected) in [
        (ModuleContext::new(), 1),
        (scoped.enter(&ModuleContext::new()), 2),
        (ModuleContext::new(), 3),
    ] {
        net.emit_in(&source, ctx, Value::integer(0)).await;
        assert_eq!(probe.recv().await.unwrap().1, Value::integer(expected));
    }
    let sides = ma.get_patch_sides(&net.patch_id).unwrap();
    assert!(sides.per_instance.is_empty());
    assert!(sides.invalid_connections.is_empty());

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_module_is_per_instance_while_it_is_connected_to_one_that_is() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let forward = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let _net = keyed_net(&net, &counter, PORT_COUNT).await;
    let per_instance = || ma.get_patch_sides(&net.patch_id).unwrap().per_instance;

    assert_eq!(per_instance(), [counter.as_str()]);

    net.connect((&counter, PORT_COUNT), (&forward, PORT_IN))
        .await;
    assert_eq!(per_instance(), [counter.as_str(), forward.as_str()]);

    let connection = ConnectionSpec {
        source: counter.clone(),
        source_handle: PORT_COUNT.to_string(),
        target: forward.clone(),
        target_handle: PORT_IN.to_string(),
        ..Default::default()
    };
    ma.remove_connection(&net.patch_id, &connection)
        .await
        .unwrap();
    assert_eq!(per_instance(), [counter.as_str()]);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_spec_lists_the_copies_the_instance_was_made_with() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let emit = net
        .module(EmitConfigModule::DEF_NAME, &[(CONFIG_VALUE, numbered(1))])
        .await;
    let (source, probe) = keyed_net(&net, &emit, PORT_OUT).await;
    net.emit(&source, keyed("a")).await;
    probe.recv().await.unwrap();

    let instance = ma.get_patch_instances(&net.patch_id).unwrap().remove(0);
    let copy = instance.modules.values().next().unwrap().clone();
    let module_ids = |spec: &PatchSpec| -> Vec<String> {
        spec.modules
            .iter()
            .map(|module| module.id.clone())
            .collect()
    };
    let ends = |spec: &PatchSpec| -> Vec<(String, String)> {
        let mut ends: Vec<_> = spec
            .connections
            .iter()
            .map(|connection| (connection.source.clone(), connection.target.clone()))
            .collect();
        ends.sort();
        ends
    };
    let in_instance = |id: String| if id == emit { copy.clone() } else { id };

    // The copy stands where the module it was copied from is in the patch,
    // connections included.
    let patch = ma.get_patch_spec(&net.patch_id).await.unwrap();
    let spec = ma
        .get_instance_spec(&net.patch_id, &instance.id)
        .await
        .unwrap();
    assert_eq!(
        module_ids(&spec),
        expected_modules(&module_ids(&patch), &emit, &copy)
    );
    let mut expected: Vec<(String, String)> = ends(&patch)
        .into_iter()
        .map(|(source, target)| (in_instance(source), in_instance(target)))
        .collect();
    expected.sort();
    assert_eq!(ends(&spec), expected);

    // The copy has the config it was made with, whatever the patch has now.
    let mut configs = ModuleConfigs::new();
    configs.set(CONFIG_VALUE.to_string(), numbered(10));
    ma.set_module_configs(emit.clone(), configs).await.unwrap();
    until_config_is(&ma, &emit, &numbered(10)).await;
    let config_of_copy = |spec: &PatchSpec| {
        let module = spec.modules.iter().find(|module| module.id == copy);
        module
            .and_then(|module| module.configs.as_ref())
            .and_then(|configs| configs.get(CONFIG_VALUE).ok().cloned())
    };
    let spec = ma
        .get_instance_spec(&net.patch_id, &instance.id)
        .await
        .unwrap();
    assert_eq!(config_of_copy(&spec), Some(numbered(1)));

    // A per-instance module the patch gets afterwards is not in the
    // instance, and one it loses still is.
    let added = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    net.connect((&emit, PORT_OUT), (&added, PORT_IN)).await;
    let spec = ma
        .get_instance_spec(&net.patch_id, &instance.id)
        .await
        .unwrap();
    assert_eq!(
        module_ids(&spec),
        expected_modules(&module_ids(&patch), &emit, &copy)
    );
    ma.remove_module(&net.patch_id, &emit).await.unwrap();
    let spec = ma
        .get_instance_spec(&net.patch_id, &instance.id)
        .await
        .unwrap();
    assert!(module_ids(&spec).contains(&copy));
    assert_eq!(config_of_copy(&spec), Some(numbered(1)));
    assert!(ends(&spec).iter().any(|(source, _)| *source == copy));

    let unknown = InstanceId {
        lifetime: InstanceLifetime::Persistent,
        value: "b".to_string(),
    };
    assert!(matches!(
        ma.get_instance_spec(&net.patch_id, &unknown).await,
        Err(Error::InstanceNotFound(_))
    ));

    net.stop().await;
    ma.quit();
}

/// The module ids of a patch with `copy` in the place of `module`.
fn expected_modules(patch: &[String], module: &str, copy: &str) -> Vec<String> {
    patch
        .iter()
        .map(|id| if id == module { copy } else { id }.to_string())
        .collect()
}

#[tokio::test]
async fn making_and_releasing_an_instance_is_announced() {
    let ma = setup().await;
    let mut events = ma.subscribe();
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;
    let mut announced = || {
        let mut count = 0;
        while let Ok(envelope) = events.try_recv() {
            if let ModularAgentEvent::PatchInstancesChanged { patch_id } = envelope.event {
                assert_eq!(patch_id, net.patch_id);
                count += 1;
            }
        }
        count
    };

    net.emit(&source, keyed("a")).await;
    probe.recv().await.unwrap();
    assert_eq!(announced(), 1);

    // A value for an instance the patch has makes none.
    net.emit(&source, keyed("a")).await;
    probe.recv().await.unwrap();
    assert_eq!(announced(), 0);

    net.stop().await;
    assert_eq!(announced(), 1);

    ma.quit();
}

#[tokio::test]
#[serial(external_group)]
async fn a_connection_past_the_entry_or_the_exit_delivers_nothing() {
    let ma = setup().await;
    let mut events = ma.subscribe();
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let primary = entry(&net, "", (&counter, PORT_IN)).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;
    assert!(
        ma.get_patch_sides(&net.patch_id)
            .unwrap()
            .invalid_connections
            .is_empty()
    );

    // Straight from a shared module into the per-instance one, and straight
    // out of it into a shared one.
    let ext_in = net
        .module(EXT_IN_DEF, &[("name", Value::string("past_entry"))])
        .await;
    let ext_out = net
        .module(EXT_OUT_DEF, &[("name", Value::string("past_exit"))])
        .await;
    net.connect((&ext_in, "value"), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&ext_out, "value"))
        .await;
    for module in [&ext_in, &ext_out] {
        ma.start_module(module).await.unwrap();
    }

    let mut invalid: Vec<(String, String)> = ma
        .get_patch_sides(&net.patch_id)
        .unwrap()
        .invalid_connections
        .into_iter()
        .map(|connection| (connection.source, connection.target))
        .collect();
    invalid.sort();
    let mut expected = vec![
        (ext_in.clone(), counter.clone()),
        (counter.clone(), ext_out.clone()),
    ];
    expected.sort();
    assert_eq!(invalid, expected);

    // The value from the shared module is not counted, in any instance.
    ma.write_channel(
        &ChannelKey::global("past_entry"),
        ModuleContext::new(),
        Value::integer(0),
    )
    .await;
    expect_quiet(&probe).await;

    // The valid connections of the same modules deliver as before, and
    // nothing leaves on the invalid one: from the primary instance or from
    // an instance made with the connection in the patch.
    for (source, value, expected) in [
        (&primary, Value::integer(0), 1),
        (&source, keyed("a"), 1),
        (&source, keyed("a"), 2),
    ] {
        net.emit(source, value).await;
        assert_eq!(probe.recv().await.unwrap().1, Value::integer(expected));
    }
    tokio::time::sleep(QUIET).await;
    while let Ok(envelope) = events.try_recv() {
        if let ModularAgentEvent::ChannelUpdated { channel, .. } = envelope.event {
            assert_ne!(channel, ChannelKey::global("past_exit"));
        }
    }

    // Removing the connections leaves nothing invalid.
    for connection in ma
        .get_patch_sides(&net.patch_id)
        .unwrap()
        .invalid_connections
    {
        ma.remove_connection(&net.patch_id, &connection)
            .await
            .unwrap();
    }
    assert!(
        ma.get_patch_sides(&net.patch_id)
            .unwrap()
            .invalid_connections
            .is_empty()
    );

    net.stop().await;
    ma.quit();
}

/// source -> Enter Instance (`key`) -> counter -> Exit Instance -> probe,
/// with a second probe on the Enter Instance's `err` port.
async fn enter_net(net: &Net, key: &str) -> (String, ProbeReceiver, ProbeReceiver) {
    let source = net.source().await;
    let enter = net.module(ENTER_DEF, &[("key", Value::string(key))]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let errors = net.probe().await;
    net.connect((&source, PORT_OUT), (&enter, VALUE)).await;
    net.connect((&enter, VALUE), (&counter, PORT_IN)).await;
    net.connect((&enter, "err"), (&errors, PROBE_IN)).await;
    let probe = exit_to_probe(net, &counter, PORT_COUNT).await;
    net.start().await;
    (
        source,
        net.probe_receiver(&probe).await,
        net.probe_receiver(&errors).await,
    )
}

#[tokio::test]
async fn enter_instance_keys_a_flow_with_what_the_value_has_at_the_path() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let (source, probe, errors) = enter_net(&net, "message.thread").await;

    for (thread, expected) in [
        (serde_json::json!("a"), 1),
        (serde_json::json!("b"), 1),
        (serde_json::json!("a"), 2),
        // An integer names the instance by its digits.
        (serde_json::json!(7), 1),
        (serde_json::json!("7"), 2),
    ] {
        let value = json(serde_json::json!({ "message": { "thread": thread } }));
        net.emit(&source, value).await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "thread {thread}");
        let key = ctx.key().unwrap();
        assert_eq!(key.patch_id(), net.patch_id);
        assert_eq!(key.id().lifetime, InstanceLifetime::Persistent);
    }
    assert_eq!(
        ma.get_patch_instances(&net.patch_id)
            .unwrap()
            .iter()
            .map(|instance| instance.id.value.as_str())
            .collect::<Vec<_>>(),
        ["a", "b", "7"]
    );
    expect_quiet(&errors).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn enter_instance_turns_away_a_value_without_the_key_it_is_set_to_read() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let (source, probe, errors) = enter_net(&net, "thread").await;

    // No key, an empty one, and one that cannot name an instance.
    for value in [
        serde_json::json!({ "text": "hello" }),
        serde_json::json!({ "thread": "" }),
        serde_json::json!({ "thread": null }),
        serde_json::json!({ "thread": ["a"] }),
        serde_json::json!("a"),
    ] {
        net.emit(&source, json(value)).await;
        assert!(matches!(errors.recv().await.unwrap().1, Value::Error(_)));
    }
    // None of them reached the primary instance instead.
    expect_quiet(&probe).await;
    assert_eq!(instance_count(&net), 0);

    // A flow that already runs in an instance of the patch stays in it.
    net.emit(&source, json(serde_json::json!({ "thread": "a" })))
        .await;
    let (ctx, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));
    net.emit_in(&source, ctx, json(serde_json::json!({ "text": "again" })))
        .await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn enter_instance_without_a_path_leaves_a_flow_where_it_runs() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let (source, probe, errors) = enter_net(&net, "").await;

    // Whatever the value holds, the flow has no instance: the primary one.
    for expected in 1..=2 {
        net.emit(&source, json(serde_json::json!({ "thread": "a" })))
            .await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected));
        assert!(ctx.key().is_none());
    }
    assert_eq!(instance_count(&net), 0);
    expect_quiet(&errors).await;

    net.stop().await;
    ma.quit();
}
