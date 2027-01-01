//! Test ports for MA/docs/17 sections 2–4. All deliveries use ordinary Core wires.
use std::time::Duration;

use modular_agent_core::{
    AsModule, ConnectionSpec, EdgePolicy, ModularAgent, ModuleContext, ModuleData, ModuleOutput,
    ModuleSpec, Result, SequenceWriter, StreamReceiver, StreamStart, Value, async_trait,
    modular_agent,
};
use modular_agent_std::stream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};

pub const LIMIT: Duration = Duration::from_secs(5);
pub const EXT_IN: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
pub const FROM_ARRAY: &str = "modular_agent_std::stream::FromArrayModule";
pub const TAKE: &str = "modular_agent_std::stream::TakeModule";
pub const DISTRIBUTE: &str = "modular_agent_std::stream::DistributeModule";
pub const COLLECT: &str = "modular_agent_std::stream::CollectModule";

// On a paused single-thread runtime this timer advances only after runnable
// tasks drain. Check even a silent step before another wire can overtake it.
pub async fn settle() {
    sleep(Duration::from_millis(1)).await;
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Start,
    Item(Value),
    End,
    Abandoned,
}
use Event::*;

pub fn framed(values: impl IntoIterator<Item = Value>) -> Vec<Event> {
    std::iter::once(Start)
        .chain(values.into_iter().map(Item))
        .chain(std::iter::once(End))
        .collect()
}

type Record = (usize, Event);
pub struct Log(mpsc::UnboundedReceiver<Record>);

impl Log {
    pub async fn next(&mut self) -> Record {
        timeout(LIMIT, self.0.recv())
            .await
            .expect("missing delivery")
            .unwrap()
    }

    pub async fn expect(&mut self, index: usize, events: impl IntoIterator<Item = Event>) {
        for event in events {
            assert_eq!(self.next().await, (index, event));
        }
    }

    pub fn assert_empty(&mut self) {
        assert!(self.0.try_recv().is_err(), "unexpected delivery");
    }

    pub fn drain(&mut self) -> Vec<Record> {
        std::iter::from_fn(|| self.0.try_recv().ok()).collect()
    }
}

#[derive(Clone, Copy)]
pub enum Operation {
    Record,
    Forward,
    Double,
    Even,
    AtLeast(i64),
    TakeTwo,
}

/// Record deliveries before handing them to the receiver under test.
#[modular_agent(title = "Probe", category = "Tests", inputs = ["value"], outputs = ["value"])]
struct Probe {
    data: ModuleData,
    next: usize,
    operation: Operation,
    pause: Option<oneshot::Receiver<()>>,
    log: Option<mpsc::UnboundedSender<Record>>,
}

#[async_trait]
impl AsModule for Probe {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            next: 0,
            operation: Operation::Record,
            pause: None,
            log: None,
        })
    }

    async fn open_stream(&mut self, start: StreamStart) -> Result<Option<Box<dyn StreamReceiver>>> {
        let index = self.next;
        self.next += 1;
        let log = self.log.clone().unwrap();
        log.send((index, Start)).unwrap();
        let inner: Option<Box<dyn StreamReceiver>> = match self.operation {
            Operation::Record => None,
            Operation::Forward => Some(Box::new(self.open_sequence(start.ctx, "value").await?)),
            Operation::TakeTwo => {
                Some(stream::take(self.open_sequence(start.ctx, "value").await?, 2).await?)
            }
            op => {
                let output = self.open_sequence(start.ctx, "value").await?;
                Some(stream::filter_map(output, move |v| {
                    let n = v.as_i64().unwrap();
                    Ok(match op {
                        Operation::Double => Some(Value::integer(2 * n)),
                        Operation::Even => (n % 2 == 0).then_some(v),
                        Operation::AtLeast(min) => (n >= min).then_some(v),
                        _ => unreachable!(),
                    })
                }))
            }
        };
        Ok(Some(Box::new(Recording {
            index,
            log,
            inner,
            pause: self.pause.take(),
            ended: false,
        })))
    }
}

struct Recording {
    index: usize,
    log: mpsc::UnboundedSender<Record>,
    inner: Option<Box<dyn StreamReceiver>>,
    pause: Option<oneshot::Receiver<()>>,
    ended: bool,
}

#[async_trait]
impl StreamReceiver for Recording {
    async fn write(&mut self, value: Value) -> Result<()> {
        self.log.send((self.index, Item(value.clone()))).unwrap();
        if value == Value::integer(2)
            && let Some(resume) = self.pause.take()
        {
            resume.await.unwrap();
        }
        if let Some(inner) = &mut self.inner {
            inner.write(value).await?;
        }
        Ok(())
    }

    async fn finish(mut self: Box<Self>) -> Result<()> {
        self.log.send((self.index, End)).unwrap();
        self.ended = true;
        if let Some(inner) = self.inner.take() {
            inner.finish().await?;
        }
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

pub struct Patch {
    pub ma: ModularAgent,
    pub input: String,
    id: String,
    ctx: ModuleContext,
}

impl Patch {
    pub async fn new() -> Self {
        let ma = ModularAgent::init().unwrap();
        let id = ma.new_patch().unwrap();
        let input = ma
            .add_module(id.clone(), ma.new_module_spec(EXT_IN).unwrap())
            .await
            .unwrap();
        Self {
            ma,
            id,
            input,
            ctx: ModuleContext::new(),
        }
    }

    pub async fn add(&self, def: &str, n: Option<usize>) -> String {
        let mut spec = self.ma.new_module_spec(def).unwrap();
        if let Some(n) = n {
            spec.configs
                .as_mut()
                .unwrap()
                .set("n".into(), Value::integer(n as i64));
        }
        self.ma.add_module(self.id.clone(), spec).await.unwrap()
    }

    pub async fn wire(
        &self,
        source: &str,
        out: &str,
        target: &str,
        input: &str,
        capacity: Option<usize>,
    ) {
        self.ma
            .add_connection(
                &self.id,
                ConnectionSpec {
                    source: source.into(),
                    source_handle: out.into(),
                    target: target.into(),
                    target_handle: input.into(),
                    policy: Some(EdgePolicy::Wait),
                    capacity,
                },
            )
            .await
            .unwrap();
    }

    pub async fn add_from_array(&self) -> String {
        let source = self.add(FROM_ARRAY, None).await;
        self.wire(&self.input, "value", &source, "array", None)
            .await;
        source
    }

    pub async fn probe(
        &self,
        source: &str,
        out: &str,
        operation: Operation,
        capacity: Option<usize>,
    ) -> (String, Log) {
        let id = self.add(Probe::DEF_NAME, None).await;
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let module = self.ma.get_module(&id).unwrap();
            let mut module = module.lock().await;
            let probe = module.as_module_mut::<Probe>().unwrap();
            probe.log = Some(tx);
            probe.operation = operation;
        }
        self.wire(source, out, &id, "value", capacity).await;
        (id, Log(rx))
    }

    pub async fn record(&self, source: &str, out: &str) -> Log {
        self.probe(source, out, Operation::Record, None).await.1
    }

    pub async fn pause_at_two(&self, id: &str) -> oneshot::Sender<()> {
        let (resume, rx) = oneshot::channel();
        self.ma
            .get_module(id)
            .unwrap()
            .lock()
            .await
            .as_module_mut::<Probe>()
            .unwrap()
            .pause = Some(rx);
        resume
    }

    pub async fn collect(&self, source: &str) -> Log {
        let id = self.add(COLLECT, None).await;
        self.wire(source, "value", &id, "value", None).await;
        self.record(&id, "array").await
    }

    pub async fn start(&self) {
        self.ma.start_patch(&self.id).await.unwrap();
    }

    pub async fn open(&self) -> SequenceWriter {
        self.open_from(&self.input).await
    }

    pub async fn open_from(&self, source: &str) -> SequenceWriter {
        self.ma
            .get_module(source)
            .unwrap()
            .lock()
            .await
            .as_ref()
            .open_sequence(self.ctx.clone(), "value")
            .await
            .unwrap()
    }

    pub async fn single(&self, value: Value) {
        self.single_from(&self.input, value).await;
    }

    pub async fn single_from(&self, source: &str, value: Value) {
        self.ma
            .send_module_out(source.into(), self.ctx.clone(), "value".into(), value)
            .await
            .unwrap();
    }

    pub async fn stop(self) {
        self.ma.shutdown(LIMIT).await.unwrap();
    }
}
