extern crate modular_agent_core as ma;

use std::sync::atomic::Ordering;
use std::time::Duration;

use ma::test_utils::{ProbeReceiver, TestProbeModule};
use ma::{
    ChannelKey, ChannelScope, Error, InstanceLifetime, ModularAgent, ModularAgentEvent,
    ModuleConfigs, ModuleContext, Value,
};
use serial_test::serial;

use crate::common::modules::{
    AddModule, CONFIG_ADD, CONFIG_DELAY_MS, CONFIG_HOLD, CounterModule, FreshContextModule,
    KeyByVarModule, PORT_COUNT, PORT_IN, PORT_OUT, SlowForwardModule, TRACKED_ALIVE,
    TrackedForwardModule, VAR_KEY,
};
use crate::common::net::Net;

const EXT_IN_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
const EXT_OUT_DEF: &str = "modular_agent_core::channel_module::ExternalChannelOutModule";
const LOCAL_IN_DEF: &str = "modular_agent_core::channel_module::LocalChannelInModule";
const LOCAL_OUT_DEF: &str = "modular_agent_core::channel_module::LocalChannelOutModule";

const PROBE_IN: &str = "value";

/// How long to wait before concluding that nothing arrives.
const QUIET: Duration = Duration::from_millis(200);

async fn setup() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

/// A context whose flow the Key By Var module keys with `key`.
fn keyed(key: &str) -> ModuleContext {
    ModuleContext::new().with_var(VAR_KEY.to_string(), Value::string(key))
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

/// source -> Key By Var -> `module` -> probe, where only `module` is copied
/// for each instance. Returns the source and the probe's receiver.
async fn keyed_net(net: &Net, module: &str, out_port: &str) -> (String, ProbeReceiver) {
    let source = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
    let key = net.module(KeyByVarModule::DEF_NAME, &[]).await;
    let probe = net.shared(TestProbeModule::DEF_NAME, &[]).await;
    net.connect((&source, PORT_OUT), (&key, PORT_IN)).await;
    net.connect((&key, PORT_OUT), (module, PORT_IN)).await;
    net.connect((module, out_port), (&probe, PROBE_IN)).await;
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
        net.emit_in(&source, keyed(key), Value::integer(0)).await;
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
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let probe = net.shared(TestProbeModule::DEF_NAME, &[]).await;
    net.connect((&ext_in, "value"), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&probe, PROBE_IN))
        .await;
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
    let source = other.shared(SlowForwardModule::DEF_NAME, &[]).await;
    let key = other.module(KeyByVarModule::DEF_NAME, &[]).await;
    let ext_out = other
        .module(EXT_OUT_DEF, &[("name", Value::string("instance_in"))])
        .await;
    other.connect((&source, PORT_OUT), (&key, PORT_IN)).await;
    other.connect((&key, PORT_OUT), (&ext_out, "value")).await;
    other.start().await;

    other.emit_in(&source, keyed("a"), Value::integer(0)).await;
    let (ctx, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(2));
    assert_eq!(ctx.key().unwrap().patch_id(), other.patch_id);

    assert_eq!(instance_count(&net), 0);
    assert_eq!(instance_count(&other), 0);

    other.stop().await;
    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_flow_returns_to_its_instance_through_a_shared_module() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let source = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
    let key = net.module(KeyByVarModule::DEF_NAME, &[]).await;
    let first = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let shared = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let probe = net.shared(TestProbeModule::DEF_NAME, &[]).await;
    net.connect((&source, PORT_OUT), (&key, PORT_IN)).await;
    net.connect((&key, PORT_OUT), (&first, PORT_IN)).await;
    net.connect((&first, PORT_OUT), (&shared, PORT_IN)).await;
    net.connect((&shared, PORT_OUT), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&probe, PROBE_IN))
        .await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // Counted in one counter, the three "a" would not restart at "b".
    for (key, expected) in [("a", 1), ("a", 2), ("b", 1), ("a", 3)] {
        net.emit_in(&source, keyed(key), Value::integer(0)).await;
        let (_, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "key {key}");
    }
    // The primary instance has seen none of them.
    net.emit(&source, Value::integer(0)).await;
    let (_, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_flow_started_inside_an_instance_carries_its_key() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let source = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
    let key = net.module(KeyByVarModule::DEF_NAME, &[]).await;
    let fresh = net.module(FreshContextModule::DEF_NAME, &[]).await;
    let shared = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let probe = net.shared(TestProbeModule::DEF_NAME, &[]).await;
    net.connect((&source, PORT_OUT), (&key, PORT_IN)).await;
    net.connect((&key, PORT_OUT), (&fresh, PORT_IN)).await;
    net.connect((&fresh, PORT_OUT), (&shared, PORT_IN)).await;
    net.connect((&shared, PORT_OUT), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&probe, PROBE_IN))
        .await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    for (key, expected) in [("a", 1), ("a", 2), ("b", 1)] {
        net.emit_in(&source, keyed(key), Value::integer(0)).await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "key {key}");
        assert_eq!(ctx.key().unwrap().id().value, key);
    }
    // In the primary instance a new flow stays without a key.
    net.emit(&source, Value::integer(0)).await;
    let (ctx, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));
    assert!(ctx.key().is_none());

    net.stop().await;
    ma.quit();
}

/// source -> `module` -> probe, where only `module` is copied for each
/// instance and nothing keys the flow.
async fn scoped_net(net: &Net, module: &str, out_port: &str) -> (String, ProbeReceiver) {
    let source = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
    let probe = net.shared(TestProbeModule::DEF_NAME, &[]).await;
    net.connect((&source, PORT_OUT), (module, PORT_IN)).await;
    net.connect((module, out_port), (&probe, PROBE_IN)).await;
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
    let add = net
        .module(AddModule::DEF_NAME, &[(CONFIG_ADD, Value::integer(1))])
        .await;
    let (source, probe) = keyed_net(&net, &add, PORT_OUT).await;

    let send = |ctx: ModuleContext| {
        let (net, source, probe) = (net.clone(), source.clone(), probe.clone());
        async move {
            net.emit_in(&source, ctx, Value::integer(0)).await;
            probe.recv().await.unwrap().1
        }
    };

    assert_eq!(send(keyed("a")).await, Value::integer(1));

    let mut configs = ModuleConfigs::new();
    configs.set(CONFIG_ADD.to_string(), Value::integer(10));
    ma.set_module_configs(add.clone(), configs).await.unwrap();

    // The primary instance has the edit by the time it takes a value.
    assert_eq!(send(ModuleContext::new()).await, Value::integer(10));
    // An instance made before the edit runs as it was made.
    assert_eq!(send(keyed("a")).await, Value::integer(1));
    // One made after it is a copy of the edited patch.
    assert_eq!(send(keyed("b")).await, Value::integer(10));

    // A config edit leaves the structure alone; adding a module does not.
    let stale = |ma: &ModularAgent| -> Vec<(String, bool)> {
        ma.get_patch_instances(&net.patch_id)
            .unwrap()
            .into_iter()
            .map(|instance| (instance.id.value, instance.stale))
            .collect()
    };
    assert_eq!(stale(&ma), [("a".into(), false), ("b".into(), false)]);
    net.module(SlowForwardModule::DEF_NAME, &[]).await;
    assert_eq!(stale(&ma), [("a".into(), true), ("b".into(), true)]);
    assert_eq!(send(keyed("c")).await, Value::integer(10));
    assert_eq!(
        stale(&ma),
        [("a".into(), true), ("b".into(), true), ("c".into(), false)]
    );

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_config_connection_from_a_shared_module_reaches_the_primary_instance_only() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let add = net
        .module(AddModule::DEF_NAME, &[(CONFIG_ADD, Value::integer(1))])
        .await;
    let config_source = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
    net.connect(
        (&config_source, PORT_OUT),
        (&add, &format!("config:{CONFIG_ADD}")),
    )
    .await;
    let (source, probe) = keyed_net(&net, &add, PORT_OUT).await;

    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    // Keyed or not, a config value carries no context.
    net.emit_in(&config_source, keyed("a"), Value::integer(10))
        .await;
    net.emit(&source, Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(10));
    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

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

    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    net.emit_in(&source, keyed("b"), Value::integer(0)).await;
    expect_quiet(&probe).await;
    assert!(matches!(
        ma.create_scoped_instance(&net.patch_id).await,
        Err(Error::TooManyInstances(1))
    ));
    assert_eq!(instance_count(&net), 1);

    // The instance that exists keeps working.
    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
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
        net.emit_in(&source, keyed(key), Value::integer(0)).await;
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
    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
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

    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    probe.recv().await.unwrap();
    let instances = ma.get_patch_instances(&net.patch_id).unwrap();
    let copy = instances[0].modules.values().next().unwrap();

    assert!(matches!(
        ma.remove_module(&net.patch_id, copy).await,
        Err(Error::ModuleNotInPatch(_))
    ));
    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn local_channels_are_separate_for_each_instance() {
    let ma = setup().await;
    let mut events = ma.subscribe();
    let net = Net::new(&ma);
    let source = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
    let key = net.module(KeyByVarModule::DEF_NAME, &[]).await;
    let name = [("name", Value::string("ch"))];
    let local_out = net.module(LOCAL_OUT_DEF, &name).await;
    let local_in = net.module(LOCAL_IN_DEF, &name).await;
    let probe = net.shared(TestProbeModule::DEF_NAME, &[]).await;
    net.connect((&source, PORT_OUT), (&key, PORT_IN)).await;
    net.connect((&key, PORT_OUT), (&local_out, "value")).await;
    net.connect((&local_in, "value"), (&probe, PROBE_IN)).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // With one channel for the whole patch, every Local In would hear each
    // value: the primary one and a copy per instance.
    for (key, n) in [("a", 1), ("b", 2), ("a", 3)] {
        net.emit_in(&source, keyed(key), Value::integer(n)).await;
        let (ctx, value) = probe.recv().await.unwrap();
        assert_eq!(value, Value::integer(n));
        assert_eq!(ctx.key().unwrap().id().value, key);
        expect_quiet(&probe).await;
    }
    net.emit(&source, Value::integer(4)).await;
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
    assert_eq!(ma.get_channel_value(&channel), Some(Value::integer(3)));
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

    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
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
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    let (_, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));

    // The probe is the only module fed by the counter.
    let to_probe = ma
        .get_patch_spec(&net.patch_id)
        .await
        .unwrap()
        .connections
        .into_iter()
        .find(|connection| connection.source == counter)
        .unwrap();
    ma.remove_connection(&net.patch_id, &to_probe)
        .await
        .unwrap();

    // Gone from the primary instance at once, kept by the instance made
    // before, absent from the one made after.
    net.emit(&source, Value::integer(0)).await;
    expect_quiet(&probe).await;
    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));
    net.emit_in(&source, keyed("b"), Value::integer(0)).await;
    expect_quiet(&probe).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn values_for_a_node_an_instance_does_not_have_are_discarded() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let (source, probe) = keyed_net(&net, &counter, PORT_COUNT).await;

    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    // A second per-instance node, fed by the same shared module.
    let key = ma
        .get_patch_spec(&net.patch_id)
        .await
        .unwrap()
        .connections
        .into_iter()
        .find(|connection| connection.target == counter)
        .unwrap()
        .source;
    let added = net
        .module(AddModule::DEF_NAME, &[(CONFIG_ADD, Value::integer(100))])
        .await;
    let added_probe = net.shared(TestProbeModule::DEF_NAME, &[]).await;
    net.connect((&key, PORT_OUT), (&added, PORT_IN)).await;
    net.connect((&added, PORT_OUT), (&added_probe, PROBE_IN))
        .await;
    ma.start_module(&added).await.unwrap();
    ma.start_module(&added_probe).await.unwrap();
    let added_probe = net.probe_receiver(&added_probe).await;

    // Instance "a" was made without the node; the rest of it still runs.
    net.emit_in(&source, keyed("a"), Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));
    expect_quiet(&added_probe).await;

    // The primary instance and a new one have it.
    net.emit(&source, Value::integer(0)).await;
    assert_eq!(added_probe.recv().await.unwrap().1, Value::integer(100));
    net.emit_in(&source, keyed("b"), Value::integer(0)).await;
    assert_eq!(added_probe.recv().await.unwrap().1, Value::integer(100));

    // Removing a shared module an instance sends to costs it those values
    // and nothing else.
    let old_probe = ma
        .get_patch_spec(&net.patch_id)
        .await
        .unwrap()
        .connections
        .into_iter()
        .find(|connection| connection.source == counter)
        .unwrap()
        .target;
    ma.remove_module(&net.patch_id, &old_probe).await.unwrap();
    net.emit_in(&source, keyed("b"), Value::integer(0)).await;
    assert_eq!(added_probe.recv().await.unwrap().1, Value::integer(100));

    net.stop().await;
    ma.quit();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn values_arriving_at_once_for_a_new_key_share_one_instance() {
    const SOURCES: usize = 8;
    const PER_SOURCE: i64 = 25;

    let ma = setup().await;
    let net = Net::new(&ma);
    let key = net.module(KeyByVarModule::DEF_NAME, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let probe = net.shared(TestProbeModule::DEF_NAME, &[]).await;
    net.connect((&key, PORT_OUT), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&probe, PROBE_IN))
        .await;
    let mut sources = Vec::new();
    for _ in 0..SOURCES {
        let source = net.shared(SlowForwardModule::DEF_NAME, &[]).await;
        net.connect((&source, PORT_OUT), (&key, PORT_IN)).await;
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
                    net.emit_in(&source, keyed("x"), Value::integer(0)).await;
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
