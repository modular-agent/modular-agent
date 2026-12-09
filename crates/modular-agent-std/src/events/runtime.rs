//! Shared delivery and ownership, independent of operator semantics.
use std::{
    future::pending,
    marker::PhantomData,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use modular_agent_core::*;
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

pub(super) type Emission = (ModuleContext, Value);

/// Operators own their settings and working state. Only Memory can be shared
/// across executions, and must contain values rather than execution capabilities.
/// Callbacks are synchronous: the worker sends their result after locks are released.
pub(super) trait Operator: Send + Sync + Sized + 'static {
    type Settings: Clone + Eq + Send + Sync;
    type Memory: Default + Send + 'static;

    const COMBINED: bool = false;

    fn settings(spec: &mut ModuleSpec) -> Result<Self::Settings>;
    fn new(settings: Self::Settings, memory: Arc<Mutex<Self::Memory>>) -> Self;
    fn ports(_: &Self::Settings) -> Vec<String> {
        vec!["value".into()]
    }
    fn instance_state(_: &Self::Settings) -> bool {
        false
    }

    fn item(
        &mut self,
        ctx: ModuleContext,
        port: usize,
        origin: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>>;

    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn tick(&mut self) -> Option<Emission> {
        None
    }
    /// Called after a timer's output has passed downstream backpressure.
    fn timer_completed(&mut self) {}
    /// Whether this successful input end closes the output.
    fn completes(&self, _port: usize, _ended: &[bool]) -> bool {
        true
    }
    /// Final output on success only. Failure/cancellation never flushes.
    fn finish(&mut self) -> Option<Emission> {
        None
    }
}

struct Event {
    reply: oneshot::Sender<Result<()>>,
    ctx: ModuleContext,
    port: usize,
    origin: InputOrigin,
    notification: StreamNotification,
}

struct Session {
    // Retain the producer until task errors have been recorded, so dropping a
    // failed worker cannot mask the original error with "producer dropped".
    _output: Option<StreamHandle>,
    ports: Vec<String>,
    sender: mpsc::Sender<Event>,
    streams: Vec<Option<StreamId>>,
    ended: Vec<bool>,
    closed: Arc<AtomicBool>,
}

impl Session {
    fn port(&self, name: &str) -> Result<usize> {
        self.ports
            .iter()
            .position(|port| port == name)
            .ok_or_else(|| Error::InvalidValue(format!("invalid input port: {name}")))
    }
}

struct Closed(Arc<AtomicBool>);
impl Drop for Closed {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) struct Engine<O: Operator> {
    settings: O::Settings,
    operator: PhantomData<fn() -> O>,
}

impl<O: Operator> Engine<O> {
    pub(super) fn new(spec: &mut ModuleSpec) -> Result<Self> {
        Ok(Self {
            settings: O::settings(spec)?,
            operator: PhantomData,
        })
    }

    pub(super) fn configure(&mut self, data: &mut ModuleData) -> Result<()> {
        let settings = O::settings(&mut data.spec)?;
        if settings != self.settings {
            self.settings = settings;
            if data.scope.is_closed() {
                return Ok(());
            }
            // Old streams retain their snapshot; only new sessions see the new
            // state cell. Neither cell contains an execution context.
            data.scope
                .with_state::<Arc<Mutex<O::Memory>>, _>("events:memory", |memory| {
                    *memory = Arc::default();
                })?;
            data.scope
                .with_state::<Option<Session>, _>("events:plain", |session| *session = None)?;
        }
        Ok(())
    }

    async fn session(
        &self,
        data: &ModuleData,
        ctx: &ModuleContext,
        stream: bool,
    ) -> Result<Session> {
        let settings = self.settings.clone();
        let ports = O::ports(&settings);
        let memory = if !stream || O::instance_state(&settings) {
            data.scope
                .with_state::<Arc<Mutex<O::Memory>>, _>("events:memory", |m| m.clone())?
        } else {
            Arc::default()
        };
        let output = if stream {
            Some(
                data.ma
                    .open_output_stream(ctx.clone(), &data.id, "value")
                    .await?,
            )
        } else {
            None
        };
        let (sender, receiver) = mpsc::channel(1);
        let closed = Arc::new(AtomicBool::new(false));
        let guard = Closed(closed.clone());
        let worker = Worker {
            operator: O::new(settings, memory),
            output: output.clone(),
            ma: data.ma.clone(),
            module: data.id.clone(),
            ended: vec![false; ports.len()],
        };
        let future = async move {
            let _guard = guard;
            worker.run(receiver).await
        };
        if stream {
            data.scope.spawn_execution_task(
                ctx.execution()
                    .ok_or_else(|| Error::ExecutionContract("missing execution".into()))?,
                future,
            )?;
        } else {
            let future = data.scope.track(future)?;
            let ma = data.ma.clone();
            let module = data.id.clone();
            tokio::spawn(async move {
                if let Err(error) = future.await {
                    if !matches!(error, Error::Cancelled) {
                        ma.emit_module_log(module, ModuleLogLevel::Error, error.to_string());
                    }
                }
            });
        }
        Ok(Session {
            _output: output,
            streams: vec![None; ports.len()],
            ended: vec![false; ports.len()],
            ports,
            sender,
            closed,
        })
    }

    pub(super) async fn process(
        &self,
        data: &ModuleData,
        ctx: ModuleContext,
        port: String,
        value: Value,
    ) -> Result<()> {
        let slot = data
            .scope
            .with_state::<Option<Session>, _>("events:plain", Option::take)?;
        let session = match slot {
            Some(s) if !s.closed.load(Ordering::Acquire) => s,
            _ => self.session(data, &ctx, false).await?,
        };
        let index = session.port(&port);
        let sender = session.sender.clone();
        data.scope
            .with_state::<Option<Session>, _>("events:plain", |s| *s = Some(session))?;
        let index = index?;
        let (reply, done) = oneshot::channel();
        sender
            .send(Event {
                reply,
                origin: InputOrigin::new(port, &ctx, None),
                ctx,
                port: index,
                notification: StreamNotification::Item(value),
            })
            .await
            .map_err(|_| Error::ExecutionClosed)?;
        done.await.map_err(|_| Error::ExecutionClosed)?
    }

    pub(super) async fn stream(
        &self,
        data: &ModuleData,
        ctx: ModuleContext,
        port: String,
        input: StreamInput,
    ) -> Result<()> {
        let scope = ctx
            .execution()
            .ok_or_else(|| Error::ExecutionContract("missing execution".into()))?
            .clone();
        let name = if O::COMBINED {
            "events:combined".into()
        } else {
            format!("events:{}", input.stream_id.0)
        };
        let key = ExecutionLocal::<Session>::new(&data.id, name);
        let mut session = match key.take(&scope)? {
            Some(s) => s,
            None => self.session(data, &ctx, true).await?,
        };
        let index = match session.port(&port) {
            Ok(index) => index,
            Err(error) => {
                key.insert(&scope, session)?;
                return Err(error);
            }
        };
        if session.streams[index].is_some_and(|id| id != input.stream_id) || session.ended[index] {
            key.insert(&scope, session)?;
            return Err(Error::ExecutionContract(
                "only one stream per input port and execution is allowed".into(),
            ));
        }
        session.streams[index] = Some(input.stream_id);
        session.ended[index] = matches!(input.notification, StreamNotification::End(_));
        let sender = session.sender.clone();
        let closed = session.closed.clone();
        key.insert(&scope, session)?;
        if closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let (reply, done) = oneshot::channel();
        let event = Event {
            reply,
            origin: InputOrigin::new(port, &ctx, Some(input.stream_id)),
            ctx,
            port: index,
            notification: input.notification,
        };
        if sender.send(event).await.is_err() && !closed.load(Ordering::Acquire) {
            return Err(Error::ExecutionClosed);
        }
        match done.await {
            Ok(result) => result,
            Err(_) if closed.load(Ordering::Acquire) => Ok(()),
            Err(_) => Err(Error::ExecutionClosed),
        }
    }
}

struct Worker<O> {
    operator: O,
    output: Option<StreamHandle>,
    ma: ModularAgent,
    module: String,
    ended: Vec<bool>,
}

impl<O: Operator> Worker<O> {
    async fn emit(&self, emission: Option<Emission>) -> Result<()> {
        let Some((ctx, value)) = emission else {
            return Ok(());
        };
        if ctx.is_cancelled() {
            return Ok(());
        }
        if let Some(output) = &self.output {
            output.send_context(ctx, value).await
        } else {
            self.ma
                .send_module_out(self.module.clone(), ctx, "value".into(), value)
                .await
        }
    }

    async fn run(mut self, mut receiver: mpsc::Receiver<Event>) -> Result<()> {
        loop {
            let deadline = self.operator.deadline();
            let event = tokio::select! {
                biased;
                _ = async { match deadline { Some(at) => tokio::time::sleep_until(at).await, None => pending::<()>().await } } => {
                    let emission = self.operator.tick();
                    self.emit(emission).await?;
                    self.operator.timer_completed();
                    continue;
                }
                event = receiver.recv() => event,
            };
            let Some(event) = event else {
                return if self.output.is_none() {
                    Ok(())
                } else {
                    Err(Error::ExecutionContract(
                        "event input closed without end".into(),
                    ))
                };
            };
            let result: Result<bool> = async {
                match event.notification {
                    StreamNotification::Item(value) => {
                        if !event.ctx.is_cancelled() {
                            let emission =
                                self.operator
                                    .item(event.ctx, event.port, event.origin, value)?;
                            self.emit(emission).await?;
                        }
                    }
                    StreamNotification::End(outcome) => {
                        self.ended[event.port] = true;
                        let succeeded = matches!(outcome, StreamOutcome::Succeeded);
                        if !succeeded || self.operator.completes(event.port, &self.ended) {
                            if succeeded {
                                let emission = self.operator.finish();
                                self.emit(emission).await?;
                            }
                            if let Some(output) = &self.output {
                                output.finish(outcome).await?;
                            }
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            }
            .await;
            let _ = event
                .reply
                .send(result.as_ref().map(|_| ()).map_err(Clone::clone));
            if result? {
                return Ok(());
            }
        }
    }
}
