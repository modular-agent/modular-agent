extern crate modular_agent_core as ma;

use std::time::Duration;

use ma::test_utils::ProbeReceiver;
use ma::{
    CancellationToken, EdgePolicy, EventEnvelope, ModularAgent, ModularAgentEvent, ModuleContext,
    ModuleOutput, QueueDepth, Value,
};
use tokio::sync::broadcast;

use crate::common::modules::{
    AddModule, CONFIG_ADD, CONFIG_DELAY_MS, LatestSlowForwardModule, PORT_IN, PORT_OUT,
    SlowForwardModule, StuckSleepModule,
};
use crate::common::net::Net;

async fn setup() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

fn delay(ms: i64) -> [(&'static str, Value); 1] {
    [(CONFIG_DELAY_MS, Value::integer(ms))]
}

/// Receives until the probe stays quiet for `quiet`.
async fn drain(probe: &ProbeReceiver, quiet: Duration) -> Vec<Value> {
    let mut values = Vec::new();
    while let Ok((_, value)) = probe.recv_with_timeout(quiet).await {
        values.push(value);
    }
    values
}

async fn next_event(events: &mut broadcast::Receiver<EventEnvelope>) -> ModularAgentEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("timed out waiting for event")
        .expect("event channel closed")
        .event
}

/// A consumer that stops taking input makes the module feeding it wait, and
/// nothing else: a flow that shares no connection with it keeps running.
#[tokio::test]
async fn slow_consumer_holds_back_only_the_module_that_feeds_it() {
    let ma = setup().await;
    ma.set_edge_capacity(4);
    let net = Net::new(&ma);

    let busy_source = net.source().await;
    let stuck = net.module(StuckSleepModule::DEF_NAME, &[]).await;
    net.connect((&busy_source, PORT_OUT), (&stuck, PORT_IN))
        .await;

    let other_source = net.source().await;
    let forward = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    net.chain(&other_source, &forward, &probe).await;

    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // One value is being processed for 30 s and four fill the queue, so the
    // producer waits on the sixth.
    let flood = tokio::spawn({
        let net = net.clone();
        async move {
            for n in 0..100 {
                net.emit(&busy_source, Value::integer(n)).await;
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!flood.is_finished());

    for n in 0..20 {
        net.emit(&other_source, Value::integer(n)).await;
        let (_, value) = probe.recv().await.unwrap();
        assert_eq!(value, Value::integer(n));
    }
    assert!(!flood.is_finished());

    // Stopping the consumer releases the producer waiting on it.
    net.stop().await;
    tokio::time::timeout(Duration::from_secs(5), flood)
        .await
        .expect("producer still waiting after its consumer stopped")
        .unwrap();

    ma.quit();
}

#[tokio::test]
async fn stalled_connection_is_reported_with_its_depth() {
    let ma = setup().await;
    ma.set_edge_capacity(2);
    ma.set_stall_threshold(Duration::from_millis(50));
    let mut events = ma.subscribe();
    let net = Net::new(&ma);

    let source = net.source().await;
    let stuck = net.module(StuckSleepModule::DEF_NAME, &[]).await;
    net.connect((&source, PORT_OUT), (&stuck, PORT_IN)).await;
    net.start().await;

    let flood = tokio::spawn({
        let net = net.clone();
        let source = source.clone();
        async move {
            for n in 0..10 {
                net.emit(&source, Value::integer(n)).await;
            }
        }
    });

    // The depth is sampled on its own clock, so the two reports come in
    // either order.
    let mut stalled = None;
    let mut depths = None;
    while stalled.is_none() || depths.is_none() {
        match next_event(&mut events).await {
            ModularAgentEvent::DeliveryStalled {
                source,
                source_handle,
                target,
                target_handle,
            } => stalled = Some((source, source_handle, target, target_handle)),
            // Keep the latest: an early sample may see the queue half full.
            ModularAgentEvent::QueueDepths(sampled) if sampled[0].depth == 2 => {
                depths = Some(sampled)
            }
            _ => {}
        }
    }
    assert_eq!(
        stalled,
        Some((
            source.clone(),
            PORT_OUT.to_string(),
            stuck.clone(),
            PORT_IN.to_string()
        ))
    );
    assert_eq!(
        depths.unwrap(),
        [QueueDepth {
            source: source.clone(),
            source_handle: PORT_OUT.to_string(),
            target: stuck,
            target_handle: PORT_IN.to_string(),
            depth: 2,
            capacity: 2,
        }]
    );

    net.stop().await;
    flood.await.unwrap();
    ma.quit();
}

#[tokio::test]
async fn latest_only_connection_delivers_only_the_newest_value() {
    let ma = setup().await;
    let net = Net::new(&ma);

    let source = net.source().await;
    let slow = net.module(SlowForwardModule::DEF_NAME, &delay(100)).await;
    let probe = net.probe().await;
    net.connect_with(
        (&source, PORT_OUT),
        (&slow, PORT_IN),
        Some(EdgePolicy::DropOld),
        Some(1),
    )
    .await;
    net.connect((&slow, PORT_OUT), (&probe, "value")).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    // Never waits: each value replaces the one still queued.
    for n in 1..=20 {
        net.emit(&source, Value::integer(n)).await;
    }

    // At most the value the consumer had already taken, then the newest.
    let received = drain(&probe, Duration::from_millis(500)).await;
    assert_eq!(received.last(), Some(&Value::integer(20)));
    assert!(received.len() <= 2, "received {received:?}");

    ma.quit();
}

#[tokio::test]
async fn port_default_policy_applies_unless_the_connection_sets_its_own() {
    let ma = setup().await;
    let net = Net::new(&ma);

    // No setting on the connection: the port's "latest only" default.
    let source = net.source().await;
    let latest = net
        .module(LatestSlowForwardModule::DEF_NAME, &delay(100))
        .await;
    let latest_probe = net.probe().await;
    net.chain(&source, &latest, &latest_probe).await;

    // The connection's own setting wins over the port's default.
    let explicit_source = net.source().await;
    let explicit = net
        .module(LatestSlowForwardModule::DEF_NAME, &delay(5))
        .await;
    let explicit_probe = net.probe().await;
    net.connect_with(
        (&explicit_source, PORT_OUT),
        (&explicit, PORT_IN),
        Some(EdgePolicy::Wait),
        Some(32),
    )
    .await;
    net.connect((&explicit, PORT_OUT), (&explicit_probe, "value"))
        .await;

    net.start().await;
    let latest_probe = net.probe_receiver(&latest_probe).await;
    let explicit_probe = net.probe_receiver(&explicit_probe).await;

    for n in 1..=20 {
        net.emit(&source, Value::integer(n)).await;
        net.emit(&explicit_source, Value::integer(n)).await;
    }

    let received = drain(&latest_probe, Duration::from_millis(500)).await;
    assert_eq!(received.last(), Some(&Value::integer(20)));
    assert!(received.len() <= 2, "received {received:?}");

    let received = drain(&explicit_probe, Duration::from_millis(500)).await;
    let expected: Vec<Value> = (1..=20).map(Value::integer).collect();
    assert_eq!(received, expected);

    ma.quit();
}

#[tokio::test]
async fn queued_inputs_of_an_aborted_flow_are_dropped_unless_marked() {
    let ma = setup().await;
    let net = Net::new(&ma);

    let source = net.source().await;
    let slow = net.module(SlowForwardModule::DEF_NAME, &delay(100)).await;
    let probe = net.probe().await;
    net.chain(&source, &slow, &probe).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    let token = CancellationToken::new();
    let ctx = ModuleContext::new().with_cancel_token(token.clone());
    for n in 0..5 {
        net.emit_in(&source, ctx.clone(), Value::integer(n)).await;
    }
    // The first value is being processed and four are queued behind it.
    tokio::time::sleep(Duration::from_millis(20)).await;
    token.cancel();

    // The queued four are never processed, and what the first one produces
    // is dropped at the next module. Only the marked value gets through.
    net.emit_in(&source, ctx.with_wind_down(), Value::string("final"))
        .await;
    let (ctx, value) = probe
        .recv_with_timeout(Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(value, Value::string("final"));
    assert!(ctx.is_cancelled() && ctx.is_wind_down());
    assert!(
        probe
            .recv_with_timeout(Duration::from_millis(300))
            .await
            .is_err()
    );

    ma.quit();
}

#[tokio::test]
async fn explicit_streams_only_pass_values_to_configs_and_ordinary_modules() {
    let ma = setup().await;
    let net = Net::new(&ma);
    let source = net.source().await;
    let add = net.module(AddModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    net.connect(
        (&source, CONFIG_ADD),
        (&add, &format!("config:{CONFIG_ADD}")),
    )
    .await;
    net.chain(&source, &add, &probe).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;
    let source = ma.get_module(&source).unwrap();
    let ctx = ModuleContext::new();
    let mut events = ma.subscribe();
    let mut config = source
        .lock()
        .await
        .as_ref()
        .open_sequence(ctx.clone(), CONFIG_ADD)
        .await
        .unwrap();
    config.write(Value::integer(10)).await.unwrap();
    config.finish().await.unwrap();
    let mut data = source
        .lock()
        .await
        .as_ref()
        .open_sequence(ctx.clone(), PORT_OUT)
        .await
        .unwrap();
    for n in [1, 2] {
        data.write(Value::integer(n)).await.unwrap();
    }
    data.finish().await.unwrap();
    for n in [11, 12] {
        let (received, value) = probe.recv().await.unwrap();
        assert_eq!(received.id(), ctx.id());
        assert_eq!(value, Value::integer(n));
    }
    let mut configs = Vec::new();
    while let Ok(envelope) = events.try_recv() {
        if let ModularAgentEvent::ModuleConfigUpdated(id, key, value) = envelope.event {
            configs.push((id, key, value));
        }
    }
    assert_eq!(configs, [(add, CONFIG_ADD.to_string(), Value::integer(10))]);
    net.stop().await;
    ma.quit();
}

/// A config sent before a value is applied before that value is processed.
/// The reverse is not promised: a config sent after a value may overtake it
/// while the value waits in its queue, so each result reflects a config at
/// least as new as the one sent just before its value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_sent_before_a_value_is_applied_before_it() {
    const ROUNDS: i64 = 500;

    let ma = setup().await;
    let net = Net::new(&ma);

    let source = net.source().await;
    let add = net.module(AddModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    let config_port = format!("config:{CONFIG_ADD}");
    net.connect((&source, CONFIG_ADD), (&add, &config_port))
        .await;
    net.chain(&source, &add, &probe).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    for n in 0..ROUNDS {
        ma.send_module_out(
            source.clone(),
            ModuleContext::new(),
            CONFIG_ADD.to_string(),
            Value::integer(n),
        )
        .await
        .unwrap();
        net.emit(&source, Value::integer(0)).await;
    }

    for n in 0..ROUNDS {
        let (_, value) = probe
            .recv_with_timeout(Duration::from_secs(5))
            .await
            .unwrap();
        let applied = value.as_i64().unwrap();
        assert!(
            (n..ROUNDS).contains(&applied),
            "value {n} was processed with config {applied}"
        );
    }

    ma.quit();
}
