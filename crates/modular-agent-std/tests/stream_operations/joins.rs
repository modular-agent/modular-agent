//! Section 3. Control arrival order across independent Core input queues.
use super::patch::{Event::*, *};
use super::properties::{choices, run, schedule, streams};
use super::{array, numbers};
use modular_agent_core::{
    AsModule, ModularAgent, ModuleContext, ModuleData, ModuleOutput, ModuleSpec, Result,
    SequenceWriter, Value, async_trait, modular_agent, value_array,
};
use modular_agent_std::stream::MatchByKey;
use proptest::{collection::vec, prelude::*};

const ZIP: &str = "modular_agent_std::stream::ZipModule";
const MERGE: &str = "modular_agent_std::stream::MergeModule";
const LATEST: &str = "modular_agent_std::stream::CombineLatestModule";

fn item(n: i64) -> Event {
    Item(Value::integer(n))
}

async fn deliver(p: &Patch, source: &str, writer: &mut Option<SequenceWriter>, event: &Event) {
    match event {
        Start => *writer = Some(p.open_from(source).await),
        Item(v) => writer.as_mut().unwrap().write(v.clone()).await.unwrap(),
        End => writer.take().unwrap().finish().await.unwrap(),
        Abandoned => drop(writer.take()),
    }
    settle().await;
}

#[tokio::test(start_paused = true)]
async fn take_and_filter_share_one_collect() {
    for shared in [true, false] {
        let p = Patch::new().await;
        let second = p.add(EXT_IN, None).await;
        let take = p.add(TAKE, Some(2)).await;
        p.wire(&p.input, "value", &take, "value", None).await;
        let (filter, _input) = p.probe(&second, "value", Operation::Even, None).await;
        // A forwarding probe records branch arrivals. Connect Collect either
        // to its single output or to the two branches directly.
        let (relay, mut arrivals) = p.probe(&filter, "value", Operation::Forward, None).await;
        p.wire(&take, "value", &relay, "value", None).await;
        let collect = p.add(COLLECT, None).await;
        let sources = if shared {
            vec![relay]
        } else {
            vec![take, filter]
        };
        for source in sources {
            p.wire(&source, "value", &collect, "value", None).await;
        }
        let mut output = p.record(&collect, "array").await;
        p.start().await;
        let mut writers = [None, None];
        // Feed the same values to both branches, Filter first at each step.
        for event in framed(numbers(&[1, 2, 3, 4])) {
            deliver(&p, &second, &mut writers[0], &event).await;
            deliver(&p, &p.input, &mut writers[1], &event).await;
        }
        assert_eq!(
            arrivals.drain(),
            [
                (0, Start),
                (1, Start),
                (1, item(1)),
                (0, item(2)),
                (1, item(2)),
                (1, End),
                (0, item(4)),
                (0, End),
            ]
        );
        output.expect(0, framed([array(&[1, 2])])).await;
        output.expect(1, framed([array(&[2, 4])])).await;
        output.assert_empty();
        p.stop().await;
    }
}

async fn collect_over(inputs: &[Vec<i64>], order: &[usize]) {
    let arrivals = schedule(inputs, order);
    for shared in [true, false] {
        let p = Patch::new().await;
        let collect = p.add(COLLECT, None).await;
        let mut sources = Vec::new();
        let wires = if shared { 1 } else { inputs.len() };
        for _ in 0..wires {
            let source = p.add(EXT_IN, None).await;
            p.wire(&source, "value", &collect, "value", None).await;
            sources.push(source);
        }
        let mut output = p.record(&collect, "array").await;
        p.start().await;
        let mut writers: Vec<_> = inputs.iter().map(|_| None).collect();
        let mut finished = 0;
        for (id, event) in &arrivals {
            let wire = if shared { 0 } else { *id };
            deliver(&p, &sources[wire], &mut writers[*id], event).await;
            if *event == End {
                output.expect(finished, framed([array(&inputs[*id])])).await;
                finished += 1;
            }
            output.assert_empty();
        }
        p.stop().await;
    }
}

async fn two_inputs(p: &Patch, right: &str, def: &str) -> Log {
    let id = p.add(def, None).await;
    p.wire(&p.input, "value", &id, "left", None).await;
    p.wire(right, "value", &id, "right", None).await;
    p.record(&id, "value").await
}

// Derive each expected prefix from the complete input histories, including
// values already consumed by Zip. No queues or pair handles from Std.
#[derive(Default)]
struct History {
    seen: [Vec<i64>; 2],
    ended: [bool; 2],
    merged: Vec<Value>,
    latest: Vec<Value>,
    actual: [Vec<Event>; 3],
}

impl History {
    fn observe(&mut self, side: usize, event: &Event) {
        match event {
            Start => {}
            Item(v) => {
                self.seen[side].push(v.as_i64().unwrap());
                self.merged.push(v.clone());
                if let (Some(&a), Some(&b)) = (self.seen[0].last(), self.seen[1].last()) {
                    self.latest.push(array(&[a, b]));
                }
            }
            End => self.ended[side] = true,
            Abandoned => unreachable!(),
        }
    }

    fn expected(&self) -> [Vec<Event>; 3] {
        fn trace(values: impl IntoIterator<Item = Value>, done: bool) -> Vec<Event> {
            std::iter::once(Start)
                .chain(values.into_iter().map(Item))
                .chain(done.then_some(End))
                .collect()
        }
        let [a, b] = &self.seen;
        let [left, right] = self.ended;
        let zipped = a.iter().zip(b).map(|(&x, &y)| array(&[x, y]));
        let exhausted = (left && a.len() <= b.len()) || (right && b.len() <= a.len());
        let empty = (left && a.is_empty()) || (right && b.is_empty());
        [
            trace(zipped, exhausted),
            trace(self.merged.iter().cloned(), left && right),
            trace(self.latest.iter().cloned(), empty || (left && right)),
        ]
    }
}

async fn check_joins(left: usize, right: usize, arrivals: Vec<(usize, Event)>) {
    let p = Patch::new().await;
    let other = p.add(EXT_IN, None).await;
    let sources = [&p.input, &other];
    let mut logs = [
        two_inputs(&p, &other, ZIP).await,
        two_inputs(&p, &other, MERGE).await,
        two_inputs(&p, &other, LATEST).await,
    ];
    p.start().await;
    let mut writers: Vec<_> = (0..left + right).map(|_| None).collect();
    let mut next = [0, 0];
    let mut group = vec![0; writers.len()];
    let mut histories: Vec<_> = (0..left.max(right)).map(|_| History::default()).collect();
    for (id, event) in arrivals {
        let side = usize::from(id >= left);
        if event == Start {
            group[id] = next[side];
            next[side] += 1;
        }
        deliver(&p, sources[side], &mut writers[id], &event).await;
        let i = group[id];
        let history = &mut histories[i];
        history.observe(side, &event);
        for (log, trace) in logs.iter_mut().zip(&mut history.actual) {
            for (index, arrival) in log.drain() {
                assert_eq!(index, i, "another pair changed at {id} {event:?}");
                trace.push(arrival);
            }
        }
        assert_eq!(
            history.actual,
            history.expected(),
            "pair {i} at {id} {event:?}"
        );
    }
    p.stop().await;
}

#[tokio::test(start_paused = true)]
async fn second_pair_finishes_before_first_and_only_zip_stops_at_right_end() {
    check_joins(
        2,
        2,
        vec![
            (0, Start),
            (0, item(1)),
            (1, Start),
            (1, item(9)),
            (1, End),
            (2, Start),
            (2, item(10)),
            (3, Start),
            (3, item(90)),
            (3, End),
            (0, item(2)),
            (2, item(20)),
            (2, End),
            (0, item(3)),
            (0, End),
        ],
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn empty_and_unstarted_peers_are_distinct() {
    check_joins(
        1,
        1,
        vec![(0, Start), (0, item(1)), (0, End), (1, Start), (1, End)],
    )
    .await;
    check_joins(
        2,
        2,
        vec![
            (2, Start),
            (2, End),
            (3, Start),
            (3, item(20)),
            (3, End),
            (0, Start),
            (0, item(1)),
            (0, End),
            (1, Start),
            (1, item(2)),
            (1, End),
        ],
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn abandonment_keeps_the_next_pair_aligned() {
    let p = Patch::new().await;
    let right = p.add(EXT_IN, None).await;
    let mut output = two_inputs(&p, &right, ZIP).await;
    p.start().await;
    let a = p.open().await;
    let mut b = p.open().await;
    b.write(Value::integer(2)).await.unwrap();
    b.finish().await.unwrap();
    output.expect(0, [Start]).await;
    output.expect(1, [Start]).await;
    drop(a);
    output.expect(0, [Abandoned]).await;
    p.single_from(&right, Value::integer(10)).await;
    p.single_from(&right, Value::integer(20)).await;
    output.expect(1, [Item(array(&[2, 20])), End]).await;
    settle().await;
    output.assert_empty();
    p.stop().await;
}

#[tokio::test(start_paused = true)]
async fn starts_span_flows_but_not_module_restarts() {
    let p = Patch::new().await;
    let right = p.add(EXT_IN, None).await;
    let zip = p.add(ZIP, None).await;
    p.wire(&p.input, "value", &zip, "left", None).await;
    p.wire(&right, "value", &zip, "right", None).await;
    let mut output = p.record(&zip, "value").await;
    p.start().await;
    p.single(Value::integer(1)).await;
    output.expect(0, [Start]).await;
    p.ma.stop_module(&zip).await.unwrap();
    output.expect(0, [Abandoned]).await;
    p.ma.start_module(&zip).await.unwrap();

    p.ma.send_module_out(
        right,
        ModuleContext::new(),
        "value".into(),
        Value::integer(20),
    )
    .await
    .unwrap();
    output.expect(1, [Start]).await;
    p.single(Value::integer(2)).await;
    output.expect(1, [Item(array(&[2, 20])), End]).await;
    settle().await;
    output.assert_empty();
    p.stop().await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_output_open_still_counts_as_a_start() {
    let p = Patch::new().await;
    let right = p.add(EXT_IN, None).await;
    let merge = p.add(MERGE, None).await;
    p.wire(&p.input, "value", &merge, "left", None).await;
    p.wire(&right, "value", &merge, "right", None).await;
    let mut fast = p.record(&merge, "value").await;
    let (slow, mut received) = p.probe(&merge, "value", Operation::Record, Some(1)).await;
    let resume = p.pause_at_two(&slow).await;
    p.start().await;

    // Pause on 2 and fill the slow queue with 3. The next output opens
    // on the fast branch while it is still waiting on the slow one.
    let mut first = p.open().await;
    first.write(Value::integer(2)).await.unwrap();
    received.expect(0, [Start, item(2)]).await;
    first.write(Value::integer(3)).await.unwrap();
    fast.expect(0, [Start, item(2), item(3)]).await;
    let second = p.open().await;
    fast.expect(1, [Start]).await;
    drop(second);
    fast.expect(1, [Abandoned]).await;
    resume.send(()).unwrap();
    first.finish().await.unwrap();
    p.open_from(&right).await.finish().await.unwrap();
    fast.expect(0, [End]).await;

    p.single(Value::integer(4)).await;
    fast.expect(2, [Start, item(4)]).await;
    p.single_from(&right, Value::integer(20)).await;
    p.single_from(&right, Value::integer(40)).await;
    fast.expect(2, [item(40), End]).await;
    settle().await;
    fast.assert_empty();
    p.stop().await;
}

// Only this example knows how the sender encodes (batch, position, payload).
#[modular_agent(title = "Match", category = "Tests", inputs = ["left", "right"], outputs = ["value"])]
struct Match {
    data: ModuleData,
    pending: MatchByKey<(i64, i64)>,
}

#[async_trait]
impl AsModule for Match {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            pending: MatchByKey::default(),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        let fields = value.as_array().unwrap();
        let key = (fields[0].as_i64().unwrap(), fields[1].as_i64().unwrap());
        if let Some(pair) = self.pending.insert(&port, key, fields[2].clone())? {
            self.output(ctx, "value", pair).await?;
        }
        Ok(())
    }
}

async fn check_matches(arrivals: Vec<(usize, usize, Value)>, expected: Vec<(usize, Value)>) {
    let p = Patch::new().await;
    let right = p.add(EXT_IN, None).await;
    let sources = [&p.input, &right];
    let mut output = two_inputs(&p, &right, Match::DEF_NAME).await;
    p.start().await;
    let mut expected = expected.into_iter().enumerate().peekable();
    for (step, (side, position, payload)) in arrivals.into_iter().enumerate() {
        let key = position as i64;
        let value = Value::array(value_array![
            Value::integer(key / 2),
            Value::integer(key % 2),
            payload
        ]);
        p.single_from(sources[side], value).await;
        settle().await;
        if let Some((index, (_, pair))) = expected.next_if(|(_, (at, _))| *at == step) {
            output.expect(index, framed([pair])).await;
        }
        output.assert_empty();
    }
    assert!(expected.next().is_none());
    p.stop().await;
}

#[tokio::test(start_paused = true)]
async fn reversed_replies_use_position_even_with_the_same_call_id() {
    let a = Value::string("A(x)");
    let b = Value::string("B(x)");
    let kyoto = Value::string("Kyoto");
    let sapporo = Value::string("Sapporo");
    let requests = [(0, 0, a.clone()), (0, 1, b.clone())];
    let replies = [(1, 1, sapporo.clone()), (1, 0, kyoto.clone())];
    let first = Value::array(value_array![b, sapporo]);
    let second = Value::array(value_array![a, kyoto]);
    check_matches(
        [requests.clone(), replies.clone()].concat(),
        vec![(2, first.clone()), (3, second.clone())],
    )
    .await;
    check_matches([replies, requests].concat(), vec![(2, second), (3, first)]).await;
}

#[test]
fn duplicate_keys_do_not_replace_pending_values() {
    let mut pending = MatchByKey::default();
    for _ in 0..2 {
        assert_eq!(pending.insert("left", 0, Value::integer(1)).unwrap(), None);
        assert!(pending.insert("left", 0, Value::integer(2)).is_err());
        assert_eq!(
            pending.insert("right", 0, Value::integer(3)).unwrap(),
            Some(array(&[1, 3]))
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn changing_the_number_of_wires_preserves_completion_order(
        inputs in streams(), order in choices()
    ) {
        run(collect_over(&inputs, &order));
    }

    #[test]
    fn joins_match_the_observed_prefix_after_every_arrival(
        left in streams(), right in streams(), order in choices()
    ) {
        let (a, b) = (left.len(), right.len());
        let inputs: Vec<_> = left.into_iter().chain(right).collect();
        run(check_joins(a, b, schedule(&inputs, &order)));
    }

    #[test]
    fn keyed_values_match_in_any_arrival_order(
        priorities in vec((any::<u16>(), any::<u16>()), 0..=12)
    ) {
        let mut arrivals = Vec::new();
        let mut expected = Vec::new();
        for (position, (request, response)) in priorities.into_iter().enumerate() {
            let a = (request, position, 0);
            let b = (response, position, 1);
            arrivals.extend([a, b]);
            expected.push(a.max(b));
        }
        arrivals.sort();
        let matches = arrivals.iter().enumerate().filter_map(|(step, &arrival)| {
            let (_, pos, _) = arrival;
            let n = pos as i64;
            (arrival == expected[pos]).then(|| (step, array(&[n, n + 100])))
        }).collect();
        let values = arrivals.into_iter().map(|(_, pos, side)| {
            (side, pos, Value::integer((pos + 100 * side) as i64))
        }).collect();
        run(check_matches(values, matches));
    }
}
