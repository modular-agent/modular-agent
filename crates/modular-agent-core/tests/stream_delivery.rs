//! MA/docs/17 section 1, through the public API without the test-utils feature.
use std::time::Duration;

use modular_agent_core::{
    AsModule, ChannelKey, ConnectionSpec, EdgePolicy, Error, ModularAgent, ModularAgentEvent,
    ModuleContext, ModuleData, ModuleOutput, ModuleSpec, Result, SequenceWriter, StreamReceiver,
    StreamStart, Value, async_trait, modular_agent,
};
use proptest::{collection::vec, prelude::*};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

const EXT_IN: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
const EXT_OUT: &str = "modular_agent_core::channel_module::ExternalChannelOutModule";
const LOCAL_IN: &str = "modular_agent_core::channel_module::LocalChannelInModule";
const LOCAL_OUT: &str = "modular_agent_core::channel_module::LocalChannelOutModule";
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
enum Event {
    Start,
    Item(Value),
    End,
    Abandoned,
}
use Event::*;
type Record = (usize, Event);

fn number(n: i64) -> Event {
    Item(Value::integer(n))
}

/// Records each input stream in order of opening.
///
/// # Ports
/// - Input `value`: The values to record.
#[modular_agent(title = "Recorder", category = "Tests", inputs = ["value"])]
struct Recorder {
    data: ModuleData,
    next: usize,
    log: mpsc::UnboundedSender<Record>,
    records: Option<mpsc::UnboundedReceiver<Record>>,
    pause: Option<oneshot::Receiver<()>>,
}

#[async_trait]
impl AsModule for Recorder {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let (log, records) = mpsc::unbounded_channel();
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            next: 0,
            log,
            records: Some(records),
            pause: None,
        })
    }

    async fn open_stream(&mut self, start: StreamStart) -> Result<Option<Box<dyn StreamReceiver>>> {
        assert_eq!(start.port, "value");
        let index = self.next;
        self.next += 1;
        self.log.send((index, Start)).unwrap();
        Ok(Some(Box::new(Recording {
            index,
            log: self.log.clone(),
            pause: self.pause.take(),
            ended: false,
        })))
    }
}

struct Recording {
    index: usize,
    log: mpsc::UnboundedSender<Record>,
    pause: Option<oneshot::Receiver<()>>,
    ended: bool,
}

#[async_trait]
impl StreamReceiver for Recording {
    async fn write(&mut self, value: Value) -> Result<()> {
        self.log.send((self.index, Item(value))).unwrap();
        if let Some(pause) = self.pause.take() {
            pause.await.unwrap();
        }
        Ok(())
    }

    async fn finish(mut self: Box<Self>) -> Result<()> {
        self.ended = true;
        self.log.send((self.index, End)).unwrap();
        Ok(())
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self.log.send((self.index, Abandoned));
        }
    }
}

async fn add(ma: &ModularAgent, patch: &str, def: &str, name: &str) -> String {
    let mut spec = ma.new_module_spec(def).unwrap();
    if !name.is_empty() {
        spec.configs
            .as_mut()
            .unwrap()
            .set("name".into(), Value::string(name));
    }
    ma.add_module(patch.into(), spec).await.unwrap()
}

fn wire(source: String, target: String) -> ConnectionSpec {
    ConnectionSpec {
        source,
        source_handle: "value".into(),
        target,
        target_handle: "value".into(),
        ..Default::default()
    }
}

struct Patch {
    ma: ModularAgent,
    id: String,
    wire: ConnectionSpec,
    records: mpsc::UnboundedReceiver<Record>,
}

impl Patch {
    // input -> ExtIn --- one bounded wire ---> Recorder
    async fn new(capacity: usize, policy: EdgePolicy) -> Self {
        let ma = ModularAgent::init().unwrap();
        ma.set_edge_capacity(capacity);
        let id = ma.new_patch().unwrap();
        let source = add(&ma, &id, EXT_IN, "input").await;
        let target = add(&ma, &id, Recorder::DEF_NAME, "").await;
        let mut wire = wire(source, target);
        wire.policy = Some(policy);
        ma.add_connection(&id, wire.clone()).await.unwrap();
        let records = ma
            .get_module(&wire.target)
            .unwrap()
            .lock()
            .await
            .as_module_mut::<Recorder>()
            .unwrap()
            .records
            .take()
            .unwrap();
        ma.start_patch(&id).await.unwrap();
        Self {
            ma,
            id,
            wire,
            records,
        }
    }

    async fn pause_first_value(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        self.ma
            .get_module(&self.wire.target)
            .unwrap()
            .lock()
            .await
            .as_module_mut::<Recorder>()
            .unwrap()
            .pause = Some(rx);
        tx
    }

    // Open the output directly, as a module would. The writer does not
    // borrow the module or keep its lock while the stream is open.
    async fn open(&self, ctx: &ModuleContext) -> SequenceWriter {
        let source = self.ma.get_module(&self.wire.source).unwrap();
        source
            .lock()
            .await
            .as_ref()
            .open_sequence(ctx.clone(), "value")
            .await
            .unwrap()
    }

    async fn single(&self, ctx: &ModuleContext, value: Value) {
        self.ma
            .send_module_out(self.wire.source.clone(), ctx.clone(), "value".into(), value)
            .await
            .unwrap();
    }

    async fn expect(&mut self, expected: &[Record]) {
        for record in expected {
            let actual = timeout(LIMIT, self.records.recv())
                .await
                .expect("missing event")
                .unwrap();
            assert_eq!(&actual, record);
        }
        assert!(
            self.records.try_recv().is_err(),
            "unexpected extra delivery"
        );
    }

    async fn stop(mut self) {
        self.ma.shutdown(LIMIT).await.unwrap();
        assert!(
            self.records.try_recv().is_err(),
            "unexpected event at shutdown"
        );
    }
}

#[tokio::test]
async fn five_distinct_input_histories() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let ctx = ModuleContext::new();
    patch.expect(&[]).await;

    patch.open(&ctx).await.finish().await.unwrap();
    patch.expect(&[(0, Start), (0, End)]).await;

    let a = Value::string("A");
    let b = Value::string("B");
    patch.single(&ctx, a.clone()).await;
    patch
        .expect(&[(1, Start), (1, Item(a.clone())), (1, End)])
        .await;

    patch.single(&ctx, a.clone()).await;
    patch.single(&ctx, b.clone()).await;
    patch
        .expect(&[
            (2, Start),
            (2, Item(a.clone())),
            (2, End),
            (3, Start),
            (3, Item(b.clone())),
            (3, End),
        ])
        .await;

    let mut stream = patch.open(&ctx).await;
    stream.write(a.clone()).await.unwrap();
    stream.write(b.clone()).await.unwrap();
    stream.finish().await.unwrap();
    patch
        .expect(&[(4, Start), (4, Item(a)), (4, Item(b)), (4, End)])
        .await;
    patch.stop().await;
}

#[tokio::test]
async fn application_stream_events_remain_ordinary_values() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let ctx = ModuleContext::new();
    let done = Value::from(modular_agent_core::StreamEvent::Done);
    let mut writer = patch.open(&ctx).await;
    writer.write(done.clone()).await.unwrap();
    writer.write(Value::integer(1)).await.unwrap();
    writer.finish().await.unwrap();
    patch
        .expect(&[(0, Start), (0, Item(done)), (0, number(1)), (0, End)])
        .await;
    patch
        .ma
        .try_send_module_out(
            patch.wire.source.clone(),
            ctx,
            "value".into(),
            Value::integer(2),
        )
        .unwrap();
    patch.expect(&[(1, Start), (1, number(2)), (1, End)]).await;
    patch.stop().await;
}

#[tokio::test]
async fn first_value_arrives_before_the_second_is_produced() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let mut stream = patch
        .ma
        .open_channel_sequence(&ChannelKey::global("input"), ModuleContext::new())
        .await
        .unwrap();
    patch.expect(&[(0, Start)]).await;
    stream.write(Value::string("A")).await.unwrap();
    // No timer: the receiver acknowledges A before the producer creates B.
    patch.expect(&[(0, Item(Value::string("A")))]).await;
    stream.write(Value::string("B")).await.unwrap();
    patch.expect(&[(0, Item(Value::string("B")))]).await;
    stream.finish().await.unwrap();
    patch.expect(&[(0, End)]).await;
    patch.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_streams_share_one_wire_and_one_flow() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let ctx = ModuleContext::new();
    let mut a = patch.open(&ctx).await;
    a.write(Value::integer(1)).await.unwrap();
    let mut b = patch.open(&ctx).await;
    b.write(Value::integer(10)).await.unwrap();
    a.write(Value::integer(2)).await.unwrap();
    a.finish().await.unwrap();
    patch
        .expect(&[
            (0, Start),
            (0, number(1)),
            (1, Start),
            (1, number(10)),
            (0, number(2)),
            (0, End),
        ])
        .await;
    b.write(Value::integer(20)).await.unwrap();
    b.finish().await.unwrap();
    patch.expect(&[(1, number(20)), (1, End)]).await;
    patch.stop().await;
}

#[tokio::test]
async fn capacity_one_protects_boundaries_and_applies_policy_only_to_data() {
    for policy in [EdgePolicy::Wait, EdgePolicy::DropNew, EdgePolicy::DropOld] {
        let mut patch = Patch::new(1, policy).await;
        let resume = patch.pause_first_value().await;
        let mut stream = patch.open(&ModuleContext::new()).await;
        patch.expect(&[(0, Start)]).await;
        stream.write(Value::integer(1)).await.unwrap();
        patch.expect(&[(0, number(1))]).await;
        stream.write(Value::integer(2)).await.unwrap();
        let (sent_third, mut third) = oneshot::channel();
        let send = async move {
            stream.write(Value::integer(3)).await.unwrap();
            sent_third.send(()).unwrap();
            stream.finish().await.unwrap();
        };
        tokio::pin!(send);
        // Wait blocks on 3. Both drop policies block on End.
        tokio::select! {
            biased;
            _ = &mut send => panic!("a full queue accepted End"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(third.try_recv().is_ok(), policy != EdgePolicy::Wait);
        resume.send(()).unwrap();
        timeout(LIMIT, send).await.unwrap();
        match policy {
            EdgePolicy::Wait => {
                patch
                    .expect(&[(0, number(2)), (0, number(3)), (0, End)])
                    .await
            }
            EdgePolicy::DropNew => patch.expect(&[(0, number(2)), (0, End)]).await,
            EdgePolicy::DropOld => patch.expect(&[(0, number(3)), (0, End)]).await,
        }
        patch.stop().await;
    }
}

#[tokio::test]
async fn abandoning_a_writer_releases_only_its_receiver_without_an_end() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let ctx = ModuleContext::new();
    let a = patch.open(&ctx).await;
    let mut b = patch.open(&ctx).await;
    patch.expect(&[(0, Start), (1, Start)]).await;
    drop(a);
    patch.expect(&[(0, Abandoned)]).await;
    b.write(Value::integer(10)).await.unwrap();
    b.finish().await.unwrap();
    patch.expect(&[(1, number(10)), (1, End)]).await;
    patch.stop().await;
}

#[tokio::test]
async fn stopping_source_abandons_only_unfinished_streams() {
    let mut patch = Patch::new(4, EdgePolicy::Wait).await;
    let resume = patch.pause_first_value().await;
    let ctx = ModuleContext::new();
    let mut done = patch.open(&ctx).await;
    done.write(Value::integer(1)).await.unwrap();
    patch.expect(&[(0, Start), (0, number(1))]).await;
    done.finish().await.unwrap();
    patch.ma.stop_module(&patch.wire.source).await.unwrap();
    resume.send(()).unwrap();
    patch.expect(&[(0, End)]).await;

    patch.ma.start_module(&patch.wire.source).await.unwrap();
    let pending = patch.open(&ctx).await;
    patch.expect(&[(1, Start)]).await;
    patch.ma.stop_module(&patch.wire.source).await.unwrap();
    patch.expect(&[(1, Abandoned)]).await;
    assert!(matches!(pending.finish().await, Err(Error::Cancelled)));
    patch.stop().await;
}

#[tokio::test]
async fn abort_does_not_finish_a_busy_single_value_stream() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let resume = patch.pause_first_value().await;
    let ctx = ModuleContext::new();
    patch.single(&ctx, Value::integer(1)).await;
    patch.expect(&[(0, Start), (0, number(1))]).await;
    assert!(patch.ma.abort_context(ctx.id()));
    patch.expect(&[(0, Abandoned)]).await;
    assert!(resume.send(()).is_err());
    patch.stop().await;
}

#[tokio::test]
async fn abort_releases_a_busy_receiver_and_a_blocked_writer() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let resume = patch.pause_first_value().await;
    let ctx = ModuleContext::new();
    let mut stream = patch.open(&ctx).await;
    stream.write(Value::integer(1)).await.unwrap();
    patch.expect(&[(0, Start), (0, number(1))]).await;
    stream.write(Value::integer(2)).await.unwrap();
    let end = stream.finish();
    tokio::pin!(end);
    tokio::select! {
        biased;
        _ = &mut end => panic!("End passed a full queue"),
        _ = std::future::ready(()) => {}
    }
    assert!(patch.ma.abort_context(ctx.id()));
    assert!(matches!(
        timeout(LIMIT, end).await.unwrap(),
        Err(Error::Cancelled)
    ));
    patch.expect(&[(0, Abandoned)]).await;
    assert!(resume.send(()).is_err());
    patch.single(&ModuleContext::new(), Value::integer(3)).await;
    patch.expect(&[(1, Start), (1, number(3)), (1, End)]).await;
    patch.stop().await;
}

#[tokio::test]
async fn abort_releases_idle_streams_and_preserves_wind_down() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let ctx = ModuleContext::new();
    let stream = patch.open(&ctx).await;
    patch.expect(&[(0, Start)]).await;
    assert!(patch.ma.abort_context(ctx.id()));
    patch.expect(&[(0, Abandoned)]).await;
    let mut closing = patch.open(&ctx.with_wind_down()).await;
    assert!(matches!(stream.finish().await, Err(Error::Cancelled)));
    closing.write(Value::integer(5)).await.unwrap();
    closing.finish().await.unwrap();
    patch.expect(&[(1, Start), (1, number(5)), (1, End)]).await;
    patch.stop().await;
}

#[tokio::test]
async fn detached_and_restarted_consumers_never_resume_an_old_stream() {
    for detach in [false, true] {
        let mut patch = Patch::new(1, EdgePolicy::Wait).await;
        let ctx = ModuleContext::new();
        let mut stream = patch.open(&ctx).await;
        patch.expect(&[(0, Start)]).await;
        if detach {
            patch
                .ma
                .remove_connection(&patch.id, &patch.wire)
                .await
                .unwrap();
            patch
                .ma
                .add_connection(&patch.id, patch.wire.clone())
                .await
                .unwrap();
        } else {
            patch.ma.stop_module(&patch.wire.target).await.unwrap();
            patch.ma.start_module(&patch.wire.target).await.unwrap();
        }
        patch.expect(&[(0, Abandoned)]).await;
        stream.write(Value::integer(0)).await.unwrap();
        stream.finish().await.unwrap();
        patch.single(&ctx, Value::integer(1)).await;
        patch.expect(&[(1, Start), (1, number(1)), (1, End)]).await;
        patch.stop().await;
    }
}

#[tokio::test]
async fn external_and_local_channels_forward_boundaries_but_publish_only_data() {
    for (out, input) in [(EXT_OUT, EXT_IN), (LOCAL_OUT, LOCAL_IN)] {
        let mut patch = Patch::new(1, EdgePolicy::Wait).await;
        let ma = &patch.ma;
        // Insert an Out -> channel -> In pair between the source and recorder.
        ma.stop_patch(&patch.id).await.unwrap();
        ma.remove_connection(&patch.id, &patch.wire).await.unwrap();
        let output_id = add(ma, &patch.id, out, "bridge").await;
        let input_id = add(ma, &patch.id, input, "bridge").await;
        ma.add_connection(&patch.id, wire(patch.wire.source.clone(), output_id))
            .await
            .unwrap();
        ma.add_connection(&patch.id, wire(input_id, patch.wire.target.clone()))
            .await
            .unwrap();
        ma.start_patch(&patch.id).await.unwrap();
        let bridge = if out == EXT_OUT {
            ChannelKey::global("bridge")
        } else {
            ChannelKey::patch(&patch.id, "bridge")
        };
        let mut events = ma.subscribe();
        let ctx = ModuleContext::new();
        let key = ChannelKey::global("input");
        patch
            .ma
            .open_channel_sequence(&key, ctx.clone())
            .await
            .unwrap()
            .finish()
            .await
            .unwrap();
        patch.expect(&[(0, Start), (0, End)]).await;
        assert!(patch.ma.get_channel_value(&bridge).is_none());
        assert!(events.try_recv().is_err());

        let mut a = patch
            .ma
            .open_channel_sequence(&key, ctx.clone())
            .await
            .unwrap();
        let mut b = patch
            .ma
            .open_channel_sequence(&key, ctx.clone())
            .await
            .unwrap();
        a.write(Value::integer(1)).await.unwrap();
        b.write(Value::integer(10)).await.unwrap();
        b.finish().await.unwrap();
        a.write(Value::integer(2)).await.unwrap();
        a.finish().await.unwrap();
        patch.ma.write_channel(&key, ctx, Value::integer(3)).await;
        patch
            .expect(&[
                (1, Start),
                (2, Start),
                (1, number(1)),
                (2, number(10)),
                (2, End),
                (1, number(2)),
                (1, End),
                (3, Start),
                (3, number(3)),
                (3, End),
            ])
            .await;
        assert_eq!(patch.ma.get_channel_value(&bridge), Some(Value::integer(3)));
        let mut updates = Vec::new();
        let mut inputs = 0;
        while let Ok(envelope) = events.try_recv() {
            match envelope.event {
                ModularAgentEvent::ChannelUpdated { channel, value } if channel == bridge => {
                    updates.push(value)
                }
                ModularAgentEvent::ModuleIn(_, _) => inputs += 1,
                _ => {}
            }
        }
        assert_eq!(updates, [1, 10, 2, 3].map(Value::integer));
        assert_eq!(inputs, 4 * 4); // four real values at each of the four modules
        patch.stop().await;
    }
}

#[tokio::test]
async fn subscription_starts_with_the_next_stream() {
    let mut patch = Patch::new(1, EdgePolicy::Wait).await;
    let input = ChannelKey::global("input");
    let ctx = ModuleContext::new();
    let mut first = patch
        .ma
        .open_channel_sequence(&input, ctx.clone())
        .await
        .unwrap();
    patch.expect(&[(0, Start)]).await;
    patch.ma.unsubscribe_channel(&input, &patch.wire.source);
    patch.expect(&[(0, Abandoned)]).await;
    patch
        .ma
        .subscribe_channel(&input, &patch.wire.source, "value")
        .unwrap();
    first.write(Value::integer(1)).await.unwrap();
    first.finish().await.unwrap();
    patch.ma.write_channel(&input, ctx, Value::integer(2)).await;
    patch.expect(&[(1, Start), (1, number(2)), (1, End)]).await;
    patch.stop().await;
}

// Only the driver knows source indices. Receivers number streams by observed start order.
const MAX_VALUES: usize = 12;
const MAX_STREAMS: usize = 6;

fn framed(values: &[i64]) -> Vec<Event> {
    std::iter::once(Start)
        .chain(values.iter().copied().map(number))
        .chain(std::iter::once(End))
        .collect()
}

fn schedule(inputs: &[Vec<i64>], choices: &[usize]) -> Vec<Record> {
    let mut live: Vec<_> = inputs
        .iter()
        .map(|s| framed(s).into_iter())
        .enumerate()
        .collect();
    let mut order = choices.iter().copied();
    let mut arrivals = Vec::new();
    while !live.is_empty() {
        let index = order.next().unwrap_or(0) % live.len();
        let (source, events) = &mut live[index];
        let event = events.next().unwrap();
        let done = event == End;
        arrivals.push((*source, event));
        if done {
            live.remove(index);
        }
    }
    arrivals
}

async fn observe(inputs: &[Vec<i64>], order: &[usize], capacity: usize) -> Vec<Vec<Event>> {
    let mut patch = Patch::new(capacity, EdgePolicy::Wait).await;
    let ctx = ModuleContext::new();
    let mut writers: Vec<Option<SequenceWriter>> = (0..inputs.len()).map(|_| None).collect();
    let mut opened = Vec::new();
    let arrivals = schedule(inputs, order);
    for (source, event) in &arrivals {
        let writer = &mut writers[*source];
        match event {
            Start => {
                opened.push(*source);
                *writer = Some(patch.open(&ctx).await);
            }
            Item(v) => writer.as_mut().unwrap().write(v.clone()).await.unwrap(),
            End => writer.take().unwrap().finish().await.unwrap(),
            Abandoned => unreachable!(),
        }
    }
    // A trailing single send acts as a FIFO barrier, including for zero streams.
    patch.single(&ctx, Value::unit()).await;
    let mut traces = vec![Vec::new(); inputs.len()];
    for expected in arrivals {
        let (index, event) = patch.records.recv().await.unwrap();
        let source = opened[index];
        assert_eq!((source, &event), (expected.0, &expected.1));
        traces[source].push(event);
    }
    let last = inputs.len();
    patch
        .expect(&[(last, Start), (last, Item(Value::unit())), (last, End)])
        .await;
    patch.stop().await;
    traces
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn overlapping_matches_isolated_delivery(
        inputs in vec(vec(-8i64..=8, 0..=MAX_VALUES), 0..=MAX_STREAMS),
        choices in vec(0..2 * MAX_STREAMS, 0..=2 * MAX_STREAMS * (MAX_VALUES + 2)),
        capacity in 1usize..=4,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            timeout(LIMIT, async {
                let isolated = observe(&inputs, &[], capacity).await;
                let overlapping = observe(&inputs, &choices, capacity).await;
                let expected: Vec<_> = inputs.iter().map(|s| framed(s)).collect();
                assert_eq!(isolated, expected);
                assert_eq!(overlapping, isolated);
            }).await.expect("delivery stalled");
        });
    }
}
