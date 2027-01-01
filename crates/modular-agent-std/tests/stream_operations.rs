//! MA/docs/17 sections 2–4, with the normal Core and Std module registry.
#[path = "stream_operations/expressions.rs"]
mod expressions;
#[path = "stream_operations/feedback.rs"]
mod feedback;
#[path = "stream_operations/joins.rs"]
mod joins;
#[path = "stream_operations/patch.rs"]
mod patch;
#[path = "stream_operations/properties.rs"]
mod properties;
#[path = "stream_operations/script.rs"]
mod script;

use modular_agent_core::{ModularAgentEvent, Value, value_array};
use patch::{Event::*, Operation::*, *};
use tokio::time::{Duration, timeout};

fn numbers(values: &[i64]) -> impl Iterator<Item = Value> + '_ {
    values.iter().copied().map(Value::integer)
}

fn array(values: &[i64]) -> Value {
    Value::array(numbers(values).collect())
}

#[tokio::test]
async fn arrays_open_streams_but_an_empty_input_opens_none() {
    let p = Patch::new().await;
    let source = p.add_from_array().await;
    let mut expanded = p.record(&source, "value").await;
    let mut round_trip = p.collect(&source).await;
    let mut direct = p.collect(&p.input).await;
    p.start().await;

    // The direct path also acts as a witness to the empty input.
    p.open().await.finish().await.unwrap();
    direct.expect(0, framed([array(&[])])).await;

    let mut input = p.open().await;
    input.write(array(&[1, 2])).await.unwrap();
    expanded.expect(0, framed(numbers(&[1, 2]))).await;
    round_trip.expect(0, framed([array(&[1, 2])])).await;
    input.write(array(&[3])).await.unwrap();
    input.finish().await.unwrap();
    expanded.expect(1, framed(numbers(&[3]))).await;
    round_trip.expect(1, framed([array(&[3])])).await;
    direct
        .expect(
            1,
            framed([Value::array(value_array![array(&[1, 2]), array(&[3])])]),
        )
        .await;

    p.single(array(&[])).await;
    expanded.expect(2, [Start, End]).await;
    round_trip.expect(2, framed([array(&[])])).await;
    direct
        .expect(2, framed([Value::array(value_array![array(&[])])]))
        .await;
    p.stop().await;
    expanded.assert_empty();
    round_trip.assert_empty();
    direct.assert_empty();
}

#[tokio::test]
async fn transforms_keep_empty_outputs_and_take_finishes_early() {
    let p = Patch::new().await;
    let (double, _map_input) = p.probe(&p.input, "value", Double, None).await;
    let (filter, _filter_input) = p.probe(&p.input, "value", AtLeast(4), None).await;
    let mut doubled = p.record(&double, "value").await;
    let mut filtered = p.record(&filter, "value").await;
    let mut empty = p.collect(&filter).await;
    let mut prefixes = Vec::new();
    for n in [0, 2] {
        let take = p.add(TAKE, Some(n)).await;
        p.wire(&p.input, "value", &take, "value", None).await;
        prefixes.push(p.collect(&take).await);
    }
    p.start().await;
    let mut input = p.open().await;
    prefixes[0].expect(0, framed([array(&[])])).await;
    filtered.expect(0, [Start]).await;
    for v in numbers(&[1, 2]) {
        input.write(v).await.unwrap();
    }
    prefixes[1].expect(0, framed([array(&[1, 2])])).await;
    input.write(Value::integer(3)).await.unwrap();
    doubled
        .expect(
            0,
            [
                Start,
                Item(Value::integer(2)),
                Item(Value::integer(4)),
                Item(Value::integer(6)),
            ],
        )
        .await;
    filtered.assert_empty();
    empty.assert_empty();
    input.finish().await.unwrap();
    doubled.expect(0, [End]).await;
    filtered.expect(0, [End]).await;
    empty.expect(0, framed([array(&[])])).await;
    p.stop().await;
    for mut prefix in prefixes {
        prefix.assert_empty();
    }
}

#[tokio::test]
async fn branches_share_one_generation() {
    let p = Patch::new().await;
    let source = p.add_from_array().await;
    let mut generated = p.record(&source, "value").await;
    let take = p.add(TAKE, Some(2)).await;
    p.wire(&source, "value", &take, "value", None).await;
    let (filter, mut received) = p.probe(&source, "value", Even, None).await;
    let mut prefix = p.collect(&take).await;
    let mut evens = p.collect(&filter).await;
    p.start().await;
    let values = [1, 2, 3, 4];
    p.single(array(&values)).await;
    generated.expect(0, framed(numbers(&values))).await;
    received.expect(0, framed(numbers(&values))).await;
    prefix.expect(0, framed([array(&[1, 2])])).await;
    evens.expect(0, framed([array(&[2, 4])])).await;
    p.stop().await;
    for mut log in [generated, received, prefix, evens] {
        log.assert_empty();
    }
}

#[tokio::test]
async fn changing_n_only_affects_new_streams() {
    let p = Patch::new().await;
    let take = p.add(TAKE, Some(2)).await;
    let distribute = p.add(DISTRIBUTE, Some(2)).await;
    for id in [&take, &distribute] {
        p.wire(&p.input, "value", id, "value", None).await;
    }
    let mut prefix = p.record(&take, "value").await;
    let mut first = p.record(&distribute, "0").await;
    p.start().await;
    let mut a = p.open().await;
    for log in [&mut prefix, &mut first] {
        log.expect(0, [Start]).await;
    }
    for id in [&take, &distribute] {
        p.ma.update_module_spec(id, &serde_json::json!({ "configs": { "n": 1 } }))
            .await
            .unwrap();
    }
    let spec = p.ma.get_module_spec(&distribute).await.unwrap();
    assert_eq!(spec.outputs.unwrap(), ["0"]);
    let mut b = p.open().await;
    for writer in [&mut a, &mut b] {
        for v in numbers(&[1, 2]) {
            writer.write(v).await.unwrap();
        }
    }
    a.finish().await.unwrap();
    b.finish().await.unwrap();
    prefix.expect(1, [Start]).await;
    prefix
        .expect(0, [Item(Value::integer(1)), Item(Value::integer(2)), End])
        .await;
    prefix.expect(1, [Item(Value::integer(1)), End]).await;
    first.expect(1, [Start]).await;
    first.expect(0, [Item(Value::integer(1))]).await;
    first.expect(1, numbers(&[1, 2]).map(Item)).await;
    first.expect(0, [End]).await;
    first.expect(1, [End]).await;
    p.stop().await;
    prefix.assert_empty();
    first.assert_empty();
}

#[tokio::test]
async fn abandoning_a_prefix_keeps_the_other_collection_live() {
    let p = Patch::new().await;
    let mut output = p.collect(&p.input).await;
    p.start().await;
    let mut a = p.open().await;
    a.write(Value::integer(1)).await.unwrap();
    let mut b = p.open().await;
    b.write(Value::integer(10)).await.unwrap();
    // A completed third stream proves Collect has consumed both prefixes.
    p.open().await.finish().await.unwrap();
    output.expect(0, framed([array(&[])])).await;
    drop(a);
    b.write(Value::integer(20)).await.unwrap();
    b.finish().await.unwrap();
    output.expect(1, framed([array(&[10, 20])])).await;
    p.stop().await;
    output.assert_empty();
}

#[tokio::test]
async fn disconnecting_a_port_does_not_change_round_robin() {
    for connected in [true, false] {
        let p = Patch::new().await;
        let distribute = p.add(DISTRIBUTE, Some(2)).await;
        p.wire(&p.input, "value", &distribute, "value", None).await;
        let mut first = p.record(&distribute, "0").await;
        let mut second = if connected {
            Some(p.record(&distribute, "1").await)
        } else {
            None
        };
        p.start().await;
        let mut input = p.open().await;
        for v in ["A", "B", "C"] {
            input.write(Value::string(v)).await.unwrap();
        }
        input.finish().await.unwrap();
        first.expect(0, framed(["A", "C"].map(Value::string))).await;
        if let Some(log) = &mut second {
            log.expect(0, framed([Value::string("B")])).await;
        }
        p.stop().await;
        first.assert_empty();
    }
}

// Virtual time advances to the stall notification only once runnable
// work drains. Pause and resume are both driven by messages.
#[tokio::test(start_paused = true)]
async fn wait_retries_only_the_full_branch() {
    for capacity in 1..=3 {
        let p = Patch::new().await;
        p.ma.set_stall_threshold(Duration::from_millis(10));
        let source = p.add_from_array().await;
        let mut generated = p.record(&source, "value").await;
        let (take, mut slow) = p.probe(&source, "value", TakeTwo, Some(capacity)).await;
        let resume = p.pause_at_two(&take).await;
        let (filter, mut fast) = p.probe(&source, "value", Even, None).await;
        let mut prefix = p.collect(&take).await;
        let mut evens = p.collect(&filter).await;
        let sender = p.ma.get_module(&source).unwrap();
        let mut stalled = p.ma.subscribe_to_event(move |e| match e.event {
            ModularAgentEvent::DeliveryStalled {
                source: from,
                target,
                ..
            } if from == source && target == take => Some(()),
            _ => None,
        });
        p.start().await;
        p.single(array(&[1, 2, 3, 4])).await;

        let events = framed(numbers(&[1, 2, 3, 4]));
        slow.expect(0, events[..3].iter().cloned()).await;
        if capacity < 3 {
            timeout(LIMIT, stalled.recv())
                .await
                .expect("missing stall")
                .unwrap();
            assert!(sender.try_lock().is_err());
        }
        // Core tries all available destinations before waiting on a full
        // queue, so even the blocked event is visible on the fast wire.
        let split = if capacity == 1 { 5 } else { 6 };
        generated.expect(0, events[..split].iter().cloned()).await;
        fast.expect(0, events[..split].iter().cloned()).await;
        if capacity > 1 {
            evens.expect(0, framed([array(&[2, 4])])).await;
        } else {
            evens.assert_empty();
        }
        if capacity == 3 {
            assert!(sender.try_lock().is_ok());
            assert!(stalled.try_recv().is_err());
        }
        prefix.assert_empty();
        generated.assert_empty();
        fast.assert_empty();

        resume.send(()).unwrap();
        slow.expect(0, events[3..].iter().cloned()).await;
        generated.expect(0, events[split..].iter().cloned()).await;
        fast.expect(0, events[split..].iter().cloned()).await;
        prefix.expect(0, framed([array(&[1, 2])])).await;
        if capacity == 1 {
            evens.expect(0, framed([array(&[2, 4])])).await;
        }
        p.stop().await;
        for mut log in [generated, slow, fast, prefix, evens] {
            log.assert_empty();
        }
    }
}
