#![recursion_limit = "256"]
//! Delivery under load: full queues, cycles and merges.
//!
//! Not part of the default test run. Run it with
//! `cargo test -p modular-agent-core --features test-utils --test stress_test`.

// The shared test modules serve main_test too; this target uses a few.
#[allow(dead_code)]
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use modular_agent_core::test_utils::ProbeReceiver;
use modular_agent_core::{ModularAgent, ModularAgentEvent, Value};

use common::modules::{
    AddModule, CONFIG_ADD, CONFIG_DELAY_MS, CountdownModule, PORT_DONE, PORT_IN, PORT_LOOP,
    PORT_OUT, SlowForwardModule,
};
use common::net::Net;

/// Long enough that only a hang runs into it.
const HANG: Duration = Duration::from_secs(30);

async fn setup() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

async fn recv_i64(probe: &ProbeReceiver) -> i64 {
    let (_, value) = probe
        .recv_with_timeout(HANG)
        .await
        .expect("delivery stopped");
    value.as_i64().unwrap()
}

/// Eight producers push through queues of two into one module. Every value
/// arrives, and each connection keeps its own order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merged_producers_through_full_queues_lose_nothing_and_keep_order() {
    const PRODUCERS: i64 = 8;
    const VALUES: i64 = 2000;
    const TAG: i64 = 1_000_000;

    let ma = setup().await;
    ma.set_edge_capacity(2);
    let net = Net::new(&ma);

    let merge = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    net.connect((&merge, PORT_OUT), (&probe, "value")).await;
    let mut sources = Vec::new();
    for _ in 0..PRODUCERS {
        let source = net.source().await;
        net.connect((&source, PORT_OUT), (&merge, PORT_IN)).await;
        sources.push(source);
    }
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    for (producer, source) in sources.into_iter().enumerate() {
        let net = net.clone();
        tokio::spawn(async move {
            for seq in 0..VALUES {
                net.emit(&source, Value::integer(producer as i64 * TAG + seq))
                    .await;
            }
        });
    }

    let mut next = vec![0; PRODUCERS as usize];
    for _ in 0..PRODUCERS * VALUES {
        let value = recv_i64(&probe).await;
        let (producer, seq) = ((value / TAG) as usize, value % TAG);
        assert_eq!(seq, next[producer], "producer {producer} out of order");
        next[producer] += 1;
    }
    assert!(next.iter().all(|&count| count == VALUES));

    ma.quit();
}

/// One source feeds a fast branch and a slow one that merge again. The slow
/// branch makes the source wait; neither branch loses or reorders a value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn diamond_with_a_slow_branch_delivers_everything_on_both() {
    const VALUES: i64 = 300;
    const SLOW_TAG: i64 = 1_000_000;

    let ma = setup().await;
    ma.set_edge_capacity(2);
    let net = Net::new(&ma);

    let source = net.source().await;
    let fast = net.module(AddModule::DEF_NAME, &[]).await;
    let slow = net
        .module(
            SlowForwardModule::DEF_NAME,
            &[(CONFIG_DELAY_MS, Value::integer(1))],
        )
        .await;
    let slow_tag = net
        .module(
            AddModule::DEF_NAME,
            &[(CONFIG_ADD, Value::integer(SLOW_TAG))],
        )
        .await;
    let probe = net.probe().await;
    net.chain(&source, &fast, &probe).await;
    net.connect((&source, PORT_OUT), (&slow, PORT_IN)).await;
    net.chain(&slow, &slow_tag, &probe).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    tokio::spawn({
        let net = net.clone();
        async move {
            for n in 0..VALUES {
                net.emit(&source, Value::integer(n)).await;
            }
        }
    });

    let (mut fast_next, mut slow_next) = (0, 0);
    for _ in 0..VALUES * 2 {
        let value = recv_i64(&probe).await;
        let next = if value >= SLOW_TAG {
            &mut slow_next
        } else {
            &mut fast_next
        };
        assert_eq!(value % SLOW_TAG, *next);
        *next += 1;
    }
    assert_eq!((fast_next, slow_next), (VALUES, VALUES));

    ma.quit();
}

/// Builds source -> a <-> b, with both `done` ports on one probe.
async fn countdown_cycle(net: &Net) -> (String, ProbeReceiver) {
    let source = net.source().await;
    let a = net.module(CountdownModule::DEF_NAME, &[]).await;
    let b = net.module(CountdownModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    net.connect((&source, PORT_OUT), (&a, PORT_IN)).await;
    net.connect((&a, PORT_LOOP), (&b, PORT_IN)).await;
    net.connect((&b, PORT_LOOP), (&a, PORT_IN)).await;
    net.connect((&a, PORT_DONE), (&probe, "value")).await;
    net.connect((&b, PORT_DONE), (&probe, "value")).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;
    (source, probe)
}

/// A cycle whose queues have room for what circulates runs to completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cycle_with_room_runs_every_value_to_the_end() {
    const TOKENS: i64 = 100;
    const HOPS: i64 = 500;

    let ma = setup().await;
    let net = Net::new(&ma);
    let (source, probe) = countdown_cycle(&net).await;

    for _ in 0..TOKENS {
        net.emit(&source, Value::integer(HOPS)).await;
    }
    for _ in 0..TOKENS {
        assert_eq!(recv_i64(&probe).await, 0);
    }

    ma.quit();
}

/// A cycle of `wait` connections holding more than its queues can take
/// stops moving. That is reported rather than silent, and stopping the
/// patch releases everything that was waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saturated_cycle_is_reported_and_released_by_stop() {
    let ma = setup().await;
    ma.set_edge_capacity(1);
    ma.set_stall_threshold(Duration::from_millis(50));
    let mut events = ma.subscribe();
    let net = Net::new(&ma);
    let (source, probe) = countdown_cycle(&net).await;

    // Values that never leave the cycle: two being processed and two queued
    // fill it, and the rest back up into the source.
    let inject = tokio::spawn({
        let net = net.clone();
        async move {
            for _ in 0..8 {
                net.emit(&source, Value::integer(i64::MAX)).await;
            }
        }
    });

    tokio::time::timeout(HANG, async {
        loop {
            let envelope = events.recv().await.expect("event channel closed");
            if matches!(envelope.event, ModularAgentEvent::DeliveryStalled { .. }) {
                break;
            }
        }
    })
    .await
    .expect("a saturated cycle was not reported");
    assert!(!inject.is_finished());

    tokio::time::timeout(HANG, net.stop())
        .await
        .expect("stop hung on a saturated cycle");
    tokio::time::timeout(HANG, inject)
        .await
        .expect("a producer was still waiting after stop")
        .unwrap();
    assert!(
        probe
            .recv_with_timeout(Duration::from_millis(100))
            .await
            .is_err()
    );

    ma.quit();
}

/// Stopping and restarting a patch while a producer is waiting on a full
/// queue neither hangs nor leaves the restarted modules deaf.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_under_load_keeps_delivering() {
    const RESTARTS: usize = 50;
    const SENTINEL: i64 = -1;

    let ma = setup().await;
    ma.set_edge_capacity(2);
    let net = Net::new(&ma);

    let source = net.source().await;
    let forward = net
        .module(
            SlowForwardModule::DEF_NAME,
            &[(CONFIG_DELAY_MS, Value::integer(1))],
        )
        .await;
    let probe = net.probe().await;
    net.chain(&source, &forward, &probe).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    let running = Arc::new(AtomicBool::new(true));
    let flood = tokio::spawn({
        let net = net.clone();
        let source = source.clone();
        let running = running.clone();
        async move {
            let mut n = 0;
            while running.load(Ordering::Relaxed) {
                net.emit(&source, Value::integer(n)).await;
                n += 1;
            }
        }
    });

    tokio::time::timeout(HANG, async {
        for _ in 0..RESTARTS {
            tokio::time::sleep(Duration::from_millis(5)).await;
            net.stop().await;
            net.start().await;
        }
    })
    .await
    .expect("restart hung under load");

    running.store(false, Ordering::Relaxed);
    tokio::time::timeout(HANG, flood)
        .await
        .expect("the producer hung")
        .unwrap();

    net.emit(&source, Value::integer(SENTINEL)).await;
    while recv_i64(&probe).await != SENTINEL {}

    ma.quit();
}

/// Restarting only the consumer, as fast as possible, while its producer
/// waits on a queue of one: the loop being replaced and its successor
/// overlap, and whatever is sent after the last restart must still arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn consumer_restart_hands_the_queue_over_to_the_new_loop() {
    const ROUNDS: usize = 300;

    let ma = setup().await;
    ma.set_edge_capacity(1);
    let net = Net::new(&ma);

    let source = net.source().await;
    let forward = net.module(SlowForwardModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    net.chain(&source, &forward, &probe).await;
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    for round in 0..ROUNDS as i64 {
        let flood = tokio::spawn({
            let net = net.clone();
            let source = source.clone();
            async move {
                for _ in 0..20 {
                    net.emit(&source, Value::integer(-1)).await;
                }
            }
        });
        ma.stop_module(&forward).await.unwrap();
        ma.start_module(&forward).await.unwrap();
        tokio::time::timeout(HANG, flood)
            .await
            .expect("the producer hung across a restart")
            .unwrap();

        net.emit(&source, Value::integer(round)).await;
        while recv_i64(&probe).await != round {}
    }

    ma.quit();
}
