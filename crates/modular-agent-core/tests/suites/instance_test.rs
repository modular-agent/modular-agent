extern crate modular_agent_core as ma;

use std::sync::atomic::Ordering;
use std::time::Duration;

use ma::test_utils::ProbeReceiver;
use ma::{
    ChannelKey, ChannelScope, Error, InstanceId, InstanceLifetime, ModularAgent, ModularAgentEvent,
    ModuleConfigs, ModuleContext, PatchSpec, Value,
};
use serial_test::serial;

use crate::common::modules::{
    AddModule, CONFIG_DELAY_MS, CONFIG_HOLD, CONFIG_VALUE, CancelWaitModule, CounterModule,
    EmitConfigModule, FreshContextModule, PORT_COUNT, PORT_IN, PORT_OUT, SavedCounterModule,
    SlowForwardModule, TRACKED_ALIVE, TrackedForwardModule,
};
use crate::common::net::{Net, instance_count, until};

const EXT_IN_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
const EXT_OUT_DEF: &str = "modular_agent_core::channel_module::ExternalChannelOutModule";
const LOCAL_IN_DEF: &str = "modular_agent_core::channel_module::LocalChannelInModule";
const LOCAL_OUT_DEF: &str = "modular_agent_core::channel_module::LocalChannelOutModule";

const PROBE_IN: &str = "value";

/// The path the keyed frames of these tests read the key at.
const KEY: &str = "key";

/// How long to wait before concluding that nothing arrives.
const QUIET: Duration = Duration::from_millis(200);

/// The idle timeout of the tests that have instances released for being
/// idle.
const IDLE: Duration = Duration::from_millis(200);

async fn setup() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

fn json(value: serde_json::Value) -> Value {
    Value::from_json(value).unwrap()
}

/// A value that names the instance `key` of a frame reading its key at
/// [`KEY`].
fn keyed(key: &str) -> Value {
    json(serde_json::json!({ (KEY): key }))
}

/// A value that tells one config or message from another.
fn numbered(n: i64) -> Value {
    json(serde_json::json!({ "n": n }))
}

async fn expect_quiet(probe: &ProbeReceiver) {
    assert!(probe.recv_with_timeout(QUIET).await.is_err());
}

/// A module outside the frames that feeds `target`. Returns it.
async fn feed(net: &Net, target: (&str, &str)) -> String {
    let source = net.source().await;
    net.connect((&source, PORT_OUT), target).await;
    source
}

/// A probe outside the frames on `module`'s `out_port`. Returns it.
async fn probe_on(net: &Net, module: &str, out_port: &str) -> String {
    let probe = net.probe().await;
    net.connect((module, out_port), (&probe, PROBE_IN)).await;
    probe
}

/// A context in the instance `key` of `frame`, the way a module outside the
/// frame names one. `module` is any module of the patch.
async fn in_instance(net: &Net, module: &str, frame: &str, key: &str) -> ModuleContext {
    let module = net.ma.get_module(module).unwrap();
    let module = module.lock().await;
    module.keyed(&ModuleContext::new(), frame, key.to_string())
}

struct Framed {
    frame: String,
    source: String,
    probe: ProbeReceiver,
}

/// source -> [`module`] -> probe, with `module` alone in a frame that reads
/// its key at `key`, and the patch started.
async fn framed_net(net: &Net, key: &str, module: &str, out_port: &str) -> Framed {
    let frame = net.frame(key, &[module]).await;
    let source = feed(net, (module, PORT_IN)).await;
    let probe = probe_on(net, module, out_port).await;
    net.start().await;
    Framed {
        frame,
        source,
        probe: net.probe_receiver(&probe).await,
    }
}

#[tokio::test]
async fn each_key_gets_an_instance_with_state_of_its_own() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

    for (key, expected) in [("a", 1), ("a", 2), ("b", 1), ("a", 3), ("b", 2)] {
        net.emit(&source, keyed(key)).await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "key {key}");
        let ctx_key = ctx.key().expect("the flow keeps its key");
        assert_eq!(ctx_key.patch_id(), net.patch_id);
        assert_eq!(ctx_key.frame_id(), frame);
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
        assert_eq!(instance.frame, frame);
        assert_eq!(instance.id.lifetime, InstanceLifetime::Persistent);
        assert!(!instance.stale);
        // Only the module in the frame is copied.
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
async fn a_flow_without_a_key_of_the_frame_runs_in_the_modules_of_the_spec() {
    let ma = setup().await;

    let net = Net::new(&ma);
    let ext_in = net
        .module(EXT_IN_DEF, &[("name", Value::string("instance_in"))])
        .await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.frame("", &[&counter]).await;
    net.connect((&ext_in, "value"), (&counter, PORT_IN)).await;
    let probe = probe_on(&net, &counter, PORT_COUNT).await;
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
    let forward = other.module(SlowForwardModule::DEF_NAME, &[]).await;
    let ext_out = other
        .module(EXT_OUT_DEF, &[("name", Value::string("instance_in"))])
        .await;
    other.frame(KEY, &[&forward]).await;
    let source = feed(&other, (&forward, PORT_IN)).await;
    other
        .connect((&forward, PORT_OUT), (&ext_out, "value"))
        .await;
    other.start().await;

    other.emit(&source, keyed("a")).await;
    let (ctx, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(2));
    assert_eq!(ctx.key().unwrap().patch_id(), other.patch_id);

    assert_eq!(instance_count(&net), 0);
    assert_eq!(instance_count(&other), 1);

    other.stop().await;
    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_flow_that_left_its_instance_returns_to_it_without_a_key_in_the_value() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let first = net.module(CounterModule::DEF_NAME, &[]).await;
    let second = net.module(CounterModule::DEF_NAME, &[]).await;
    let frame = net.frame(KEY, &[&first, &second]).await;
    let source = feed(&net, (&first, PORT_IN)).await;
    // The count leaves the frame and comes back: an integer, with no key.
    let outside = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    net.connect((&first, PORT_COUNT), (&outside, PORT_IN)).await;
    net.connect((&outside, PORT_OUT), (&second, PORT_IN)).await;
    let probe = probe_on(&net, &second, PORT_COUNT).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // Counted in one counter, the three "a" would not restart at "b".
    for (key, expected) in [("a", 1), ("a", 2), ("b", 1), ("a", 3)] {
        net.emit(&source, keyed(key)).await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "key {key}");
        let ctx_key = ctx.key().unwrap();
        assert_eq!(ctx_key.frame_id(), frame);
        assert_eq!(ctx_key.id().value, key);
    }
    assert_eq!(instance_count(&net), 2);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_flow_started_inside_an_instance_carries_its_key() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let fresh = net.module(FreshContextModule::DEF_NAME, &[]).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, KEY, &fresh, PORT_OUT).await;

    for key in ["a", "a", "b"] {
        net.emit(&source, keyed(key)).await;
        let (ctx, _) = probe.recv().await.unwrap();
        let ctx_key = ctx.key().unwrap();
        assert_eq!(ctx_key.frame_id(), frame);
        assert_eq!(ctx_key.id().value, key);
    }
    net.stop().await;

    // Started by a module of the spec, a flow stays without a key.
    let net = Net::new(&ma);
    let fresh = net.module(FreshContextModule::DEF_NAME, &[]).await;
    let Framed { source, probe, .. } = framed_net(&net, "", &fresh, PORT_OUT).await;
    net.emit(&source, Value::integer(0)).await;
    let (ctx, _) = probe.recv().await.unwrap();
    assert!(ctx.key().is_none());

    net.stop().await;
    ma.quit();
}

#[tokio::test]
#[serial(tracked_modules)]
async fn a_scoped_instance_goes_with_the_last_reference_to_its_key() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let tracked = net.module(TrackedForwardModule::DEF_NAME, &[]).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, "", &tracked, PORT_OUT).await;
    let alive = TRACKED_ALIVE.load(Ordering::SeqCst);

    let scoped = ma
        .create_scoped_instance(&net.patch_id, &frame)
        .await
        .unwrap();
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
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, "", &slow, PORT_OUT).await;

    let scoped = ma
        .create_scoped_instance(&net.patch_id, &frame)
        .await
        .unwrap();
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
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, "", &holder, PORT_OUT).await;
    let alive = TRACKED_ALIVE.load(Ordering::SeqCst);

    let scoped = ma
        .create_scoped_instance(&net.patch_id, &frame)
        .await
        .unwrap();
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
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, "", &counter, PORT_COUNT).await;

    let scoped = ma
        .create_scoped_instance(&net.patch_id, &frame)
        .await
        .unwrap();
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

    // The modules of the spec were not given it either.
    net.emit(&source, Value::integer(0)).await;
    let (_, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_edit_reaches_the_modules_of_the_spec_and_the_instances_made_after_it() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let emit = net
        .module(EmitConfigModule::DEF_NAME, &[(CONFIG_VALUE, numbered(1))])
        .await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, "", &emit, PORT_OUT).await;

    // In the instance `key` names, or with `None` in the modules of the spec.
    let send = |key: Option<&'static str>| {
        let (net, source, frame, probe) =
            (net.clone(), source.clone(), frame.clone(), probe.clone());
        async move {
            let ctx = match key {
                Some(key) => in_instance(&net, &source, &frame, key).await,
                None => ModuleContext::new(),
            };
            net.emit_in(&source, ctx, Value::integer(0)).await;
            probe.recv().await.unwrap().1
        }
    };

    assert_eq!(send(Some("a")).await, numbered(1));

    let mut configs = ModuleConfigs::new();
    configs.set(CONFIG_VALUE.to_string(), numbered(10));
    ma.set_module_configs(emit.clone(), configs).await.unwrap();

    // The module of the spec has the edit by the time it takes a value.
    assert_eq!(send(None).await, numbered(10));
    // An instance made before the edit runs as it was made.
    assert_eq!(send(Some("a")).await, numbered(1));
    // One made after it is a copy of the edited patch.
    assert_eq!(send(Some("b")).await, numbered(10));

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
    assert_eq!(send(Some("c")).await, numbered(10));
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
    // So is which modules are in the frame.
    assert_eq!(send(Some("d")).await, numbered(10));
    ma.set_module_frame(&net.patch_id, &spare, Some(frame.clone()))
        .await
        .unwrap();
    assert_eq!(stale(&ma)[3], ("d".into(), true));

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
async fn a_config_connection_into_a_frame_follows_the_key() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let emit = net
        .module(EmitConfigModule::DEF_NAME, &[(CONFIG_VALUE, numbered(1))])
        .await;
    let config_port = format!("config:{CONFIG_VALUE}");
    let config_source = feed(&net, (&emit, &config_port)).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, "", &emit, PORT_OUT).await;

    // From `from`, in the instance `key` names or in none.
    let send = |from: &String, key: Option<&'static str>, value: Value| {
        let (net, from, frame) = (net.clone(), from.clone(), frame.clone());
        async move {
            let ctx = match key {
                Some(key) => in_instance(&net, &from, &frame, key).await,
                None => ModuleContext::new(),
            };
            net.emit_in(&from, ctx, value).await;
        }
    };
    let answer = |key: Option<&'static str>| {
        let (send, probe) = (send(&source, key, Value::integer(0)), probe.clone());
        async move {
            send.await;
            probe.recv().await.unwrap().1
        }
    };

    assert_eq!(answer(Some("a")).await, numbered(1));
    let node_id = ma.get_module_spec(&emit).await.unwrap().node_id;
    let copy = ma.get_patch_instances(&net.patch_id).unwrap()[0].modules[&node_id].clone();

    // A config value in an instance goes to the instance's copy.
    send(&config_source, Some("a"), numbered(10)).await;
    until_config_is(&ma, &copy, &numbered(10)).await;
    assert_eq!(answer(Some("a")).await, numbered(10));
    assert_eq!(answer(None).await, numbered(1));

    // One in no instance goes to the module of the spec, and to the
    // instances made from it afterwards.
    send(&config_source, None, numbered(100)).await;
    until_config_is(&ma, &emit, &numbered(100)).await;
    assert_eq!(answer(None).await, numbered(100));
    assert_eq!(answer(Some("a")).await, numbered(10));
    assert_eq!(answer(Some("b")).await, numbered(100));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn at_the_limit_no_further_instance_is_made() {
    let ma = setup().await;
    ma.set_max_instances(1);
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    net.emit(&source, keyed("b")).await;
    expect_quiet(&probe).await;
    assert!(matches!(
        ma.create_scoped_instance(&net.patch_id, &frame).await,
        Err(Error::TooManyInstances(1))
    ));
    assert_eq!(instance_count(&net), 1);

    // The instance that exists keeps working.
    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));

    net.stop().await;
    ma.quit();
}

async fn released(net: &Net) {
    until("the idle instances are released", || {
        instance_count(net) == 0
    })
    .await;
}

#[tokio::test]
async fn an_idle_instance_is_released_and_leaves_room_for_another() {
    let ma = setup().await;
    ma.set_max_instances(2);
    ma.set_instance_idle_timeout(IDLE);
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed { source, probe, .. } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

    // Five keys under a limit of two. "a" comes back to an instance made
    // again, whose counter, not being saved, starts over.
    for keys in [["a", "b"], ["c", "d"], ["a", "e"]] {
        for key in keys {
            net.emit(&source, keyed(key)).await;
            let (ctx, count) = probe.recv().await.unwrap();
            assert_eq!(count, Value::integer(1), "key {key}");
            assert_eq!(ctx.key().unwrap().id().value, key);
        }
        assert_eq!(instance_count(&net), 2);
        released(&net).await;
    }

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_made_again_has_its_saved_values() {
    let ma = setup().await;
    ma.set_instance_idle_timeout(IDLE);
    let net = Net::new(&ma);
    ma.rename_patch(&net.patch_id, "Idle/Saved".to_string())
        .await
        .unwrap();
    let counter = net.module(SavedCounterModule::DEF_NAME, &[]).await;
    let Framed { source, probe, .. } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

    for expected in 1..=2 {
        net.emit(&source, keyed("a")).await;
        assert_eq!(probe.recv().await.unwrap().1, Value::integer(expected));
    }
    released(&net).await;

    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(3));
    net.emit(&source, keyed("b")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_processing_a_value_is_not_released() {
    let ma = setup().await;
    ma.set_instance_idle_timeout(IDLE);
    let net = Net::new(&ma);
    let delay_ms = (IDLE * 4).as_millis() as i64;
    let slow = net
        .module(
            SlowForwardModule::DEF_NAME,
            &[(CONFIG_DELAY_MS, Value::integer(delay_ms))],
        )
        .await;
    let Framed { source, probe, .. } = framed_net(&net, KEY, &slow, PORT_OUT).await;

    // Released while the copy sleeps, the instance would take the value
    // with it.
    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, keyed("a"));
    assert_eq!(instance_count(&net), 1);

    released(&net).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_is_released_after_a_process_that_failed() {
    let ma = setup().await;
    ma.set_instance_idle_timeout(IDLE);
    let net = Net::new(&ma);
    let add = net.module(AddModule::DEF_NAME, &[]).await;
    let Framed { source, probe, .. } = framed_net(&net, KEY, &add, PORT_OUT).await;

    // Not an integer: process() returns an error.
    net.emit(&source, keyed("a")).await;
    expect_quiet(&probe).await;

    released(&net).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_is_released_after_a_flow_that_was_aborted() {
    let ma = setup().await;
    ma.set_instance_idle_timeout(IDLE);
    let net = Net::new(&ma);
    let waiting = net.module(CancelWaitModule::DEF_NAME, &[]).await;
    let Framed { source, probe, .. } = framed_net(&net, KEY, &waiting, PORT_OUT).await;

    net.emit(&source, keyed("a")).await;
    let (ctx, value) = probe.recv().await.unwrap();
    assert_eq!(value, Value::string("started"));

    // Waiting for the abort, the copy is still processing.
    tokio::time::sleep(IDLE * 2).await;
    assert_eq!(instance_count(&net), 1);

    assert!(ma.abort_context(ctx.id()));
    assert_eq!(probe.recv().await.unwrap().1, Value::string("aborted"));
    released(&net).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_that_keeps_taking_values_is_not_released() {
    let ma = setup().await;
    ma.set_instance_idle_timeout(IDLE);
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed { source, probe, .. } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

    // Three idle timeouts long. The count would start over in an instance
    // made again.
    for expected in 1..=12 {
        net.emit(&source, keyed("a")).await;
        assert_eq!(probe.recv().await.unwrap().1, Value::integer(expected));
        tokio::time::sleep(IDLE / 4).await;
    }

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn stopping_the_patch_releases_its_instances() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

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
        ma.create_scoped_instance(&net.patch_id, &frame).await,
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
async fn removing_a_frame_releases_its_instances() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));
    let copy = ma.get_patch_instances(&net.patch_id).unwrap()[0]
        .modules
        .values()
        .next()
        .unwrap()
        .clone();

    ma.remove_frame(&net.patch_id, &frame).await.unwrap();
    assert_eq!(instance_count(&net), 0);
    assert!(ma.get_module(&copy).is_none());

    // The counter is in no frame now, and takes every value itself.
    for expected in 1..=2 {
        net.emit(&source, keyed("a")).await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected));
        assert!(ctx.key().is_none());
    }
    assert_eq!(instance_count(&net), 0);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_copy_cannot_be_removed_from_the_patch() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed { source, probe, .. } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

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
    let frame = net.frame(KEY, &[&local_out, &local_in]).await;
    let source = feed(&net, (&local_out, "value")).await;
    let probe = probe_on(&net, &local_in, "value").await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // With one channel for the whole patch, every Local In would hear each
    // value: the one of the spec and a copy per instance.
    let message = |key: &str, n: i64| json(serde_json::json!({ (KEY): key, "n": n }));
    for (key, n) in [("a", 1), ("b", 2), ("a", 3)] {
        net.emit(&source, message(key, n)).await;
        let (ctx, value) = probe.recv().await.unwrap();
        assert_eq!(value, message(key, n));
        assert_eq!(ctx.key().unwrap().id().value, key);
        expect_quiet(&probe).await;
    }

    let mut scopes = Vec::new();
    while let Ok(envelope) = events.try_recv() {
        if let ModularAgentEvent::ChannelUpdated { channel, .. } = envelope.event {
            scopes.push(match channel.scope {
                ChannelScope::Instance {
                    frame_id, instance, ..
                } => {
                    assert_eq!(frame_id, frame);
                    instance.value
                }
                ChannelScope::Patch(_) => "patch".to_string(),
                _ => "global".to_string(),
            });
        }
    }
    assert_eq!(scopes, ["a", "b", "a"]);

    // The channels of the instances go with them.
    let instance = ma.get_patch_instances(&net.patch_id).unwrap()[0].id.clone();
    let channel = ChannelKey::instance(net.patch_id.clone(), frame, instance, "ch");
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
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

    net.emit(&source, keyed("a")).await;
    probe.recv().await.unwrap();

    let instances = ma.get_patch_instances(&net.patch_id).unwrap();
    let copy = ma
        .get_module(instances[0].modules.values().next().unwrap())
        .unwrap();
    {
        let copy = copy.lock().await;
        assert_eq!(copy.instance(), Some(&instances[0].id));
        assert_eq!(copy.instance_frame(), Some(frame.as_str()));
    }
    // The module of the spec is in the frame, and is no instance's.
    let of_spec = ma.get_module(&counter).unwrap();
    let of_spec = of_spec.lock().await;
    assert_eq!(of_spec.instance(), None);
    assert_eq!(of_spec.instance_frame(), None);
    drop(of_spec);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_keeps_the_connections_it_was_made_with() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, "", &counter, PORT_COUNT).await;
    let a = in_instance(&net, &source, &frame, "a").await;
    let b = in_instance(&net, &source, &frame, "b").await;

    net.emit_in(&source, a.clone(), Value::integer(0)).await;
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

    // Gone from the modules of the spec at once, kept by the instance made
    // before, absent from the one made after.
    net.emit(&source, Value::integer(0)).await;
    expect_quiet(&probe).await;
    net.emit_in(&source, a, Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));
    net.emit_in(&source, b, Value::integer(0)).await;
    expect_quiet(&probe).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn values_for_a_node_an_instance_does_not_have_are_discarded() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, "", &counter, PORT_COUNT).await;
    let a = in_instance(&net, &source, &frame, "a").await;
    let b = in_instance(&net, &source, &frame, "b").await;

    net.emit_in(&source, a.clone(), Value::integer(0)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    // A second module in the frame, fed by the same source.
    let added = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    ma.set_module_frame(&net.patch_id, &added, Some(frame.clone()))
        .await
        .unwrap();
    net.connect((&source, PORT_OUT), (&added, PORT_IN)).await;
    let added_probe = probe_on(&net, &added, PORT_OUT).await;
    for module in [&added, &added_probe] {
        ma.start_module(module).await.unwrap();
    }
    let added_probe = net.probe_receiver(&added_probe).await;

    // Instance "a" was made without the node; the rest of it still runs.
    net.emit_in(&source, a, Value::integer(1)).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));
    expect_quiet(&added_probe).await;

    // The modules of the spec and a new instance have it.
    net.emit(&source, Value::integer(2)).await;
    assert_eq!(added_probe.recv().await.unwrap().1, Value::integer(2));
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));
    net.emit_in(&source, b.clone(), Value::integer(3)).await;
    assert_eq!(added_probe.recv().await.unwrap().1, Value::integer(3));
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));

    // Removing a module outside the frame that an instance sends to costs
    // it those values and nothing else.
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
    net.emit_in(&source, b, Value::integer(4)).await;
    assert_eq!(added_probe.recv().await.unwrap().1, Value::integer(4));

    net.stop().await;
    ma.quit();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn values_arriving_at_once_for_a_new_key_share_one_instance() {
    const SOURCES: usize = 8;
    const PER_SOURCE: i64 = 25;

    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.frame(KEY, &[&counter]).await;
    let probe = probe_on(&net, &counter, PORT_COUNT).await;
    let mut sources = Vec::new();
    for _ in 0..SOURCES {
        sources.push(feed(&net, (&counter, PORT_IN)).await);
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
async fn an_instance_of_a_frame_without_modules_has_nothing_to_copy() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let source = net.source().await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    net.connect((&source, PORT_OUT), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&probe, PROBE_IN))
        .await;
    let empty = net.frame("", &[]).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // No connection enters the frame, so a flow with a key of it runs in the
    // modules the patch has.
    let scoped = ma
        .create_scoped_instance(&net.patch_id, &empty)
        .await
        .unwrap();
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
    assert_eq!(ma.target_frame(&source, PORT_OUT).unwrap(), None);

    assert!(matches!(
        ma.create_scoped_instance(&net.patch_id, "no-such-frame")
            .await,
        Err(Error::FrameNotFound(_))
    ));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn an_instance_copies_the_modules_that_are_in_its_frame() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let forward = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    // Connected to the counter, and copied only while it is in the frame.
    net.connect((&counter, PORT_COUNT), (&forward, PORT_IN))
        .await;
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, KEY, &counter, PORT_COUNT).await;
    let node_ids = |key: &'static str| {
        let (net, source, probe) = (net.clone(), source.clone(), probe.clone());
        async move {
            net.emit(&source, keyed(key)).await;
            probe.recv().await.unwrap();
            let instances = net.ma.get_patch_instances(&net.patch_id).unwrap();
            let instance = instances
                .iter()
                .find(|instance| instance.id.value == key)
                .unwrap();
            let mut node_ids: Vec<String> = instance.modules.keys().cloned().collect();
            node_ids.sort();
            node_ids
        }
    };
    let node_id = |module: &str| {
        let (ma, module) = (ma.clone(), module.to_string());
        async move { ma.get_module_spec(&module).await.unwrap().node_id }
    };
    let counter_node = node_id(&counter).await;
    let mut both = vec![counter_node.clone(), node_id(&forward).await];
    both.sort();

    assert_eq!(node_ids("a").await, [counter_node.as_str()]);

    ma.set_module_frame(&net.patch_id, &forward, Some(frame.clone()))
        .await
        .unwrap();
    assert_eq!(node_ids("b").await, both);

    ma.set_module_frame(&net.patch_id, &forward, None)
        .await
        .unwrap();
    assert_eq!(node_ids("c").await, [counter_node.as_str()]);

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
    let Framed {
        frame,
        source,
        probe,
    } = framed_net(&net, KEY, &emit, PORT_OUT).await;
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
    let instance_spec = || async {
        ma.get_instance_spec(&net.patch_id, &frame, &instance.id)
            .await
            .unwrap()
    };

    // The copy stands where the module it was copied from is in the patch,
    // frame and connections included.
    let patch = ma.get_patch_spec(&net.patch_id).await.unwrap();
    let spec = instance_spec().await;
    assert_eq!(
        module_ids(&spec),
        expected_modules(&module_ids(&patch), &emit, &copy)
    );
    let of_copy = spec.modules.iter().find(|module| module.id == copy);
    assert_eq!(of_copy.unwrap().frame.as_ref(), Some(&frame));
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
    assert_eq!(config_of_copy(&instance_spec().await), Some(numbered(1)));

    // A module the frame gets afterwards is not in the instance, and one it
    // loses still is.
    let added = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    ma.set_module_frame(&net.patch_id, &added, Some(frame.clone()))
        .await
        .unwrap();
    net.connect((&emit, PORT_OUT), (&added, PORT_IN)).await;
    assert_eq!(
        module_ids(&instance_spec().await),
        expected_modules(&module_ids(&patch), &emit, &copy)
    );
    ma.remove_module(&net.patch_id, &emit).await.unwrap();
    let spec = instance_spec().await;
    assert!(module_ids(&spec).contains(&copy));
    assert_eq!(config_of_copy(&spec), Some(numbered(1)));
    assert!(ends(&spec).iter().any(|(source, _)| *source == copy));

    let unknown = InstanceId {
        lifetime: InstanceLifetime::Persistent,
        value: "b".to_string(),
    };
    assert!(matches!(
        ma.get_instance_spec(&net.patch_id, &frame, &unknown).await,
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
    let Framed { source, probe, .. } = framed_net(&net, KEY, &counter, PORT_COUNT).await;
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

    // A value for an instance the frame has makes none.
    net.emit(&source, keyed("a")).await;
    probe.recv().await.unwrap();
    assert_eq!(announced(), 0);

    net.stop().await;
    assert_eq!(announced(), 1);

    ma.quit();
}

#[tokio::test]
#[serial(external_group)]
async fn every_connection_between_a_frame_and_the_rest_delivers() {
    let ma = setup().await;
    let mut events = ma.subscribe();
    let net = Net::new(&ma);
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let Framed { source, probe, .. } = framed_net(&net, KEY, &counter, PORT_COUNT).await;

    // Further ways in and out, straight from and to modules that cannot be
    // in a frame.
    let ext_in = net
        .module(EXT_IN_DEF, &[("name", Value::string("into_frame"))])
        .await;
    let ext_out = net
        .module(EXT_OUT_DEF, &[("name", Value::string("out_of_frame"))])
        .await;
    net.connect((&ext_in, "value"), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&ext_out, "value"))
        .await;
    for module in [&ext_in, &ext_out] {
        ma.start_module(module).await.unwrap();
    }
    let written = |events: &mut tokio::sync::broadcast::Receiver<ma::EventEnvelope>| {
        let mut values = Vec::new();
        while let Ok(envelope) = events.try_recv() {
            if let ModularAgentEvent::ChannelUpdated { channel, value } = envelope.event
                && channel == ChannelKey::global("out_of_frame")
            {
                values.push(value);
            }
        }
        values
    };

    // An instance made after the connections were added has them both.
    net.emit(&source, keyed("a")).await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(1));
    ma.write_channel(
        &ChannelKey::global("into_frame"),
        ModuleContext::new(),
        keyed("a"),
    )
    .await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));
    until("the counts are written", || {
        ma.get_channel_value(&ChannelKey::global("out_of_frame")) == Some(Value::integer(2))
    })
    .await;
    assert_eq!(written(&mut events), [Value::integer(1), Value::integer(2)]);

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn two_frames_have_instances_of_their_own_for_the_same_key() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let left = net.module(CounterModule::DEF_NAME, &[]).await;
    let right = net.module(CounterModule::DEF_NAME, &[]).await;
    let left_frame = net.frame(KEY, &[&left]).await;
    let right_frame = net.frame(KEY, &[&right]).await;
    let both = net.source().await;
    net.connect((&both, PORT_OUT), (&left, PORT_IN)).await;
    net.connect((&both, PORT_OUT), (&right, PORT_IN)).await;
    let only_left = feed(&net, (&left, PORT_IN)).await;
    let left_probe = probe_on(&net, &left, PORT_COUNT).await;
    let right_probe = probe_on(&net, &right, PORT_COUNT).await;
    net.start().await;
    let left_probe = net.probe_receiver(&left_probe).await;
    let right_probe = net.probe_receiver(&right_probe).await;

    for expected in 1..=2 {
        net.emit(&both, keyed("a")).await;
        for (probe, frame) in [(&left_probe, &left_frame), (&right_probe, &right_frame)] {
            let (ctx, count) = probe.recv().await.unwrap();
            assert_eq!(count, Value::integer(expected));
            assert_eq!(ctx.key().unwrap().frame_id(), *frame);
        }
    }
    // With one instance "a" for the patch, the right counter would be at 3
    // too.
    net.emit(&only_left, keyed("a")).await;
    assert_eq!(left_probe.recv().await.unwrap().1, Value::integer(3));
    net.emit(&both, keyed("a")).await;
    assert_eq!(left_probe.recv().await.unwrap().1, Value::integer(4));
    assert_eq!(right_probe.recv().await.unwrap().1, Value::integer(3));

    let instances: Vec<(String, String)> = ma
        .get_patch_instances(&net.patch_id)
        .unwrap()
        .into_iter()
        .map(|instance| (instance.frame, instance.id.value))
        .collect();
    assert_eq!(
        instances,
        [(left_frame.clone(), "a".into()), (right_frame, "a".into())]
    );

    assert_eq!(
        ma.target_frame(&only_left, PORT_OUT).unwrap(),
        Some(left_frame)
    );
    assert!(matches!(
        ma.target_frame(&both, PORT_OUT),
        Err(Error::AmbiguousFrame(_))
    ));

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_connection_from_one_frame_into_another_reads_the_key_of_the_other() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let forward = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    let first = net.frame(KEY, &[&forward]).await;
    let second = net.frame("n", &[&counter]).await;
    let source = feed(&net, (&forward, PORT_IN)).await;
    net.connect((&forward, PORT_OUT), (&counter, PORT_IN)).await;
    let probe = probe_on(&net, &counter, PORT_COUNT).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // The first frame goes by `key`, the second by `n`.
    let value = |key: &str, n: i64| json(serde_json::json!({ (KEY): key, "n": n }));
    for (key, n, expected) in [("a", 1, 1), ("b", 1, 2), ("a", 2, 1), ("b", 2, 2)] {
        net.emit(&source, value(key, n)).await;
        let (ctx, count) = probe.recv().await.unwrap();
        assert_eq!(count, Value::integer(expected), "{key} {n}");
        let ctx_key = ctx.key().unwrap();
        assert_eq!(ctx_key.frame_id(), second);
        assert_eq!(ctx_key.id().value, n.to_string());
    }

    let instances: Vec<(String, String)> = ma
        .get_patch_instances(&net.patch_id)
        .unwrap()
        .into_iter()
        .map(|instance| (instance.frame, instance.id.value))
        .collect();
    assert_eq!(
        instances,
        [
            (first.clone(), "a".into()),
            (first, "b".into()),
            (second.clone(), "1".into()),
            (second, "2".into()),
        ]
    );

    net.stop().await;
    ma.quit();
}

/// source -> forward -> [counter] -> probe, with the counter in a frame that
/// reads its key at `key`, and probes on the forward module's `err` port and
/// on its output.
struct Entered {
    source: String,
    probe: ProbeReceiver,
    errors: ProbeReceiver,
    forwarded: ProbeReceiver,
}

async fn entered_net(net: &Net, key: &str) -> Entered {
    let forward = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let counter = net.module(CounterModule::DEF_NAME, &[]).await;
    net.frame(key, &[&counter]).await;
    let source = feed(net, (&forward, PORT_IN)).await;
    net.connect((&forward, PORT_OUT), (&counter, PORT_IN)).await;
    let errors = probe_on(net, &forward, "err").await;
    let forwarded = probe_on(net, &forward, PORT_OUT).await;
    let probe = probe_on(net, &counter, PORT_COUNT).await;
    net.start().await;
    Entered {
        source,
        probe: net.probe_receiver(&probe).await,
        errors: net.probe_receiver(&errors).await,
        forwarded: net.probe_receiver(&forwarded).await,
    }
}

#[tokio::test]
async fn a_frame_keys_a_flow_with_what_the_value_has_at_the_path() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let Entered {
        source,
        probe,
        errors,
        ..
    } = entered_net(&net, "message.thread").await;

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
async fn a_frame_turns_away_a_value_without_the_key_it_reads() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let Entered {
        source,
        probe,
        errors,
        forwarded,
    } = entered_net(&net, "thread").await;

    // No key, an empty one, and one that cannot name an instance.
    for value in [
        serde_json::json!({ "text": "hello" }),
        serde_json::json!({ "thread": "" }),
        serde_json::json!({ "thread": null }),
        serde_json::json!({ "thread": ["a"] }),
        serde_json::json!("a"),
    ] {
        let value = json(value);
        net.emit(&source, value.clone()).await;
        // The module that sent it is told, on its `err` port.
        assert!(matches!(errors.recv().await.unwrap().1, Value::Error(_)));
        // The connection that enters no frame delivered it all the same.
        assert_eq!(forwarded.recv().await.unwrap().1, value);
    }
    // None of them reached the modules of the spec instead.
    expect_quiet(&probe).await;
    assert_eq!(instance_count(&net), 0);

    // A flow that already runs in an instance of the frame stays in it.
    net.emit(&source, json(serde_json::json!({ "thread": "a" })))
        .await;
    let (ctx, count) = probe.recv().await.unwrap();
    assert_eq!(count, Value::integer(1));
    net.emit_in(&source, ctx, json(serde_json::json!({ "text": "again" })))
        .await;
    assert_eq!(probe.recv().await.unwrap().1, Value::integer(2));
    expect_quiet(&errors).await;

    // Sent straight into the frame, the output itself fails.
    let direct = ma
        .get_patch_spec(&net.patch_id)
        .await
        .unwrap()
        .connections
        .into_iter()
        .find(|connection| connection.source_handle == PORT_OUT && connection.source != source)
        .unwrap()
        .source;
    let sent = ma
        .send_module_out(
            direct,
            ModuleContext::new(),
            PORT_OUT.to_string(),
            json(serde_json::json!({ "text": "hello" })),
        )
        .await;
    assert!(
        matches!(&sent, Err(Error::FrameKeyMissing { path, .. }) if path == "thread"),
        "{sent:?}"
    );
    expect_quiet(&probe).await;

    net.stop().await;
    ma.quit();
}

#[tokio::test]
async fn a_frame_without_a_key_path_leaves_a_flow_where_it_runs() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let Entered {
        source,
        probe,
        errors,
        ..
    } = entered_net(&net, "").await;

    // Whatever the value holds, the flow is in no instance: the modules of
    // the spec take it.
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
