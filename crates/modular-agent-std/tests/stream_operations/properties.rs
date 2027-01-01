//! Input generators and schedules for interleaved streams.
use super::{array, numbers, patch::*};
use modular_agent_core::{SequenceWriter, Value};
use proptest::{collection::vec, prelude::*};
use tokio::time::timeout;

pub(super) const MAX_VALUES: usize = 12;
pub(super) const MAX_STREAMS: usize = 6;

pub(super) fn streams() -> impl Strategy<Value = Vec<Vec<i64>>> {
    vec(vec(-8i64..=8, 0..=MAX_VALUES), 0..=MAX_STREAMS)
}

pub(super) fn choices() -> impl Strategy<Value = Vec<usize>> {
    vec(0..2 * MAX_STREAMS, 0..=2 * MAX_STREAMS * (MAX_VALUES + 2))
}

// Only the driver knows the source index. Removing a finished iterator
// keeps every generated schedule valid during shrinking.
pub(super) fn schedule(inputs: &[Vec<i64>], choices: &[usize]) -> Vec<(usize, Event)> {
    let mut live: Vec<_> = inputs
        .iter()
        .map(|s| framed(numbers(s)).into_iter())
        .enumerate()
        .collect();
    let mut arrivals = Vec::new();
    let mut choices = choices.iter().copied();
    while !live.is_empty() {
        let i = choices.next().unwrap_or(0) % live.len();
        let (id, events) = &mut live[i];
        let event = events.next().unwrap();
        let done = event == Event::End;
        arrivals.push((*id, event));
        if done {
            live.remove(i);
        }
    }
    arrivals
}

type Traces = Vec<Vec<Event>>;

#[derive(Debug, PartialEq)]
struct Results {
    taken: Traces,
    doubled: Traces,
    selected: Traces,
    distributed: Vec<Traces>,
    collected: Traces,
}

impl Log {
    // The last, empty input is a FIFO barrier. Recover stream identity by
    // start order (by end order for Collect's newly opened singletons).
    async fn traces(mut self, order: &[usize], barrier: Vec<Event>) -> Traces {
        let mut traces = vec![Vec::new(); order.len()];
        let (index, event) = loop {
            let (index, event) = self.next().await;
            if index == order.len() {
                break (index, event);
            }
            traces[order[index]].push(event);
        };
        assert_eq!(event, Event::Start);
        self.expect(index, barrier.into_iter().skip(1)).await;
        self.assert_empty();
        traces
    }
}

async fn observe(
    inputs: &[Vec<i64>],
    choices: &[usize],
    limit: usize,
    connected: &[bool],
) -> Results {
    let p = Patch::new().await;
    let take = p.add(TAKE, Some(limit)).await;
    let distribute = p.add(DISTRIBUTE, Some(connected.len())).await;
    for target in [&take, &distribute] {
        p.wire(&p.input, "value", target, "value", None).await;
    }
    let short = p.record(&take, "value").await;
    let (map, _raw) = p.probe(&p.input, "value", Operation::Double, None).await;
    let (filter, mapped) = p.probe(&map, "value", Operation::AtLeast(4), None).await;
    let filtered = p.record(&filter, "value").await;
    let mut ports = Vec::new();
    for (port, &wired) in connected.iter().enumerate() {
        if wired {
            ports.push(p.record(&distribute, &port.to_string()).await);
        }
    }
    let aggregate = p.collect(&p.input).await;
    p.start().await;

    let mut writers: Vec<Option<SequenceWriter>> = (0..inputs.len()).map(|_| None).collect();
    let mut opened = Vec::new();
    let mut finished = Vec::new();
    for (id, event) in schedule(inputs, choices) {
        let writer = &mut writers[id];
        match event {
            Event::Start => {
                opened.push(id);
                *writer = Some(p.open().await);
            }
            Event::Item(v) => writer.as_mut().unwrap().write(v).await.unwrap(),
            Event::End => {
                finished.push(id);
                writer.take().unwrap().finish().await.unwrap();
            }
            Event::Abandoned => unreachable!(),
        }
    }
    p.open().await.finish().await.unwrap();

    let taken = short.traces(&opened, framed([])).await;
    let doubled = mapped.traces(&opened, framed([])).await;
    let selected = filtered.traces(&opened, framed([])).await;
    let collected = aggregate.traces(&finished, framed([array(&[])])).await;
    let mut distributed = Vec::new();
    for port in ports {
        distributed.push(port.traces(&opened, framed([])).await);
    }
    p.stop().await;
    Results {
        taken,
        doubled,
        selected,
        distributed,
        collected,
    }
}

async fn compare(inputs: &[Vec<i64>], choices: &[usize], limit: usize, connected: &[bool]) {
    let expected = Results {
        taken: inputs
            .iter()
            .map(|s| framed(numbers(s).take(limit)))
            .collect(),
        doubled: inputs
            .iter()
            .map(|s| framed(s.iter().map(|n| Value::integer(n * 2))))
            .collect(),
        selected: inputs
            .iter()
            .map(|s| {
                framed(
                    s.iter()
                        .map(|n| n * 2)
                        .filter(|&n| n >= 4)
                        .map(Value::integer),
                )
            })
            .collect(),
        collected: inputs.iter().map(|s| framed([array(s)])).collect(),
        distributed: connected
            .iter()
            .enumerate()
            .filter(|&(_, &wired)| wired)
            .map(|(port, _)| {
                inputs
                    .iter()
                    .map(|s| framed(numbers(s).skip(port).step_by(connected.len())))
                    .collect()
            })
            .collect(),
    };
    let isolated = observe(inputs, &[], limit, connected).await;
    assert_eq!(isolated, expected);
    assert_eq!(observe(inputs, choices, limit, connected).await, isolated);
}

#[tokio::test]
async fn overlapping_counters_and_accumulators_are_independent() {
    // Start a, 1, start b, 2, 10, 20, end b, end a.
    compare(
        &[vec![1, 2], vec![10, 20]],
        &[0, 0, 1, 0, 1, 1, 1],
        2,
        &[true, true],
    )
    .await;
}

async fn branches(arrays: &[Vec<i64>], limit: usize, threshold: i64) {
    let p = Patch::new().await;
    let source = p.add_from_array().await;
    let take = p.add(TAKE, Some(limit)).await;
    p.wire(&source, "value", &take, "value", None).await;
    let (map, mut expanded) = p.probe(&source, "value", Operation::Double, None).await;
    let (filter, mut doubled) = p
        .probe(&map, "value", Operation::AtLeast(threshold), None)
        .await;
    let mut prefixes = p.record(&take, "value").await;
    let mut selected = p.record(&filter, "value").await;
    let mut collected = p.collect(&source).await;
    p.start().await;
    let mut input = p.open().await;
    for values in arrays {
        input.write(array(values)).await.unwrap();
    }
    input.finish().await.unwrap();
    // A final empty array also exercises the no-input case.
    p.single(array(&[])).await;
    for (i, s) in arrays
        .iter()
        .map(Vec::as_slice)
        .chain([&[][..]])
        .enumerate()
    {
        expanded.expect(i, framed(numbers(s))).await;
        collected.expect(i, framed([array(s)])).await;
        prefixes.expect(i, framed(numbers(s).take(limit))).await;
        let mapped = s.iter().map(|n| n * 2);
        doubled
            .expect(i, framed(mapped.clone().map(Value::integer)))
            .await;
        selected
            .expect(
                i,
                framed(mapped.filter(|&n| n >= threshold).map(Value::integer)),
            )
            .await;
    }
    p.stop().await;
    for mut log in [expanded, collected, prefixes, doubled, selected] {
        log.assert_empty();
    }
}

pub(super) fn run(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            timeout(LIMIT, test).await.expect("patch stalled");
        });
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn overlapping_matches_isolated_execution(
        inputs in streams(),
        choices in choices(),
        limit in 0..=MAX_VALUES + 1,
        connected in vec(any::<bool>(), 1..=6),
    ) {
        run(compare(&inputs, &choices, limit, &connected));
    }

    #[test]
    fn branches_keep_independent_boundaries(
        arrays in streams(), limit in 0..=MAX_VALUES + 1, threshold in -18i64..=18
    ) {
        run(branches(&arrays, limit, threshold));
    }
}
