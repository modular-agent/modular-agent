//! Typed streams on the engine's queues, separate from the legacy Value encoding.
use crate::delivery::{Delivery, StreamDelivery};
use crate::edge::{EdgeQueue, Inlet, Pushed};
use crate::execution::WorkGuard;
use crate::instance::Route;
use crate::{
    EdgePolicy, Error, ExecutionId, ExecutionOutcome, ExecutionScope, ModularAgent, ModuleContext,
    Result, Value,
};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::{Mutex as AsyncMutex, watch};

static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamId(pub u64);

#[derive(Clone, Debug)]
pub enum StreamOutcome {
    Succeeded,
    Failed(Error),
    Cancelled,
}

#[derive(Clone, Debug)]
pub enum StreamNotification {
    Item(Value),
    End(StreamOutcome),
}

/// Identifies the originating stream even when several connections share a port.
#[derive(Clone, Debug)]
pub struct StreamInput {
    pub stream_id: StreamId,
    pub notification: StreamNotification,
}

type OutputKey = (ExecutionId, String, String);
#[derive(Default)]
pub(crate) struct StreamOutputs(pub Mutex<HashMap<OutputKey, Vec<Weak<EdgeQueue>>>>);

pub(crate) struct ManagedStream {
    pub(crate) body_owned: bool,
    pub scope: ExecutionScope,
    pub id: StreamId,
    pub context: ModuleContext,
    ended: AtomicBool,
    outcome: watch::Sender<Option<StreamOutcome>>,
    serial: AsyncMutex<()>,
    edges: Vec<Arc<EdgeQueue>>,
    // Direct input connections belong to the handle, not to the patch definition.
    attachment: Option<(Weak<Inlet>, Arc<EdgeQueue>)>,
}

/// Cloneable producer. Concurrent sends and close are serialized. A dropped,
/// unfinished producer fails its execution instead of leaving a silent wait.
#[derive(Clone)]
pub struct StreamHandle(pub(crate) Arc<ManagedStream>);

/// Output capability for one default stream callback. It is never serialized or
/// carried across a delivery boundary. Streams are retained by execution locals.
pub(crate) struct StreamAdapter {
    pub module: String,
    pub execution: ExecutionId,
    pub outputs: Vec<(String, StreamHandle)>,
}

#[derive(Debug)]
pub(crate) struct StreamCallback {
    pub adapter: Arc<StreamAdapter>,
    pub active: AtomicBool,
}

pub(crate) struct StreamCallbackGuard(pub Arc<StreamCallback>);
impl StreamCallbackGuard {
    pub fn new(adapter: Arc<StreamAdapter>) -> Self {
        Self(Arc::new(StreamCallback {
            adapter,
            active: AtomicBool::new(true),
        }))
    }
}
impl Drop for StreamCallbackGuard {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::Release);
    }
}

impl std::fmt::Debug for StreamAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamAdapter")
            .field("module", &self.module)
            .field("execution", &self.execution)
            .finish_non_exhaustive()
    }
}

pub(crate) fn adapter_key(
    module: &str,
    port: &str,
    stream: StreamId,
) -> crate::ExecutionLocal<Arc<StreamAdapter>> {
    crate::ExecutionLocal::new(module, format!("core:forward:{}:{port}", stream.0))
}

impl ModularAgent {
    pub(crate) async fn stream_adapter(
        &self,
        ctx: &ModuleContext,
        module: &str,
        port: &str,
        stream: StreamId,
        outputs: &[String],
    ) -> Result<Arc<StreamAdapter>> {
        let scope = ctx
            .execution()
            .ok_or_else(|| Error::ExecutionContract("missing execution".into()))?;
        if !Arc::ptr_eq(&self.executions, &scope.ma.executions) {
            return Err(Error::ExecutionContract("foreign execution".into()));
        }
        let key = adapter_key(module, port, stream);
        if let Some(adapter) = key.with(scope, |slot| slot.cloned())? {
            return Ok(adapter);
        }
        let mut handles = Vec::new();
        for output in outputs {
            handles.push((
                output.clone(),
                self.open_output_stream(ctx.clone(), module, output).await?,
            ));
        }
        let adapter = Arc::new(StreamAdapter {
            module: module.into(),
            execution: scope.id(),
            outputs: handles,
        });
        key.insert(scope, adapter.clone())?;
        Ok(adapter)
    }

    /// Forwards transformed items and endings, including empty branches. The
    /// output set is fixed on the first notification of each input stream.
    pub async fn forward_stream(
        &self,
        module: &str,
        input_port: &str,
        ctx: ModuleContext,
        input: StreamInput,
        outputs: Vec<(&str, Option<Value>)>,
    ) -> Result<()> {
        let ports = outputs
            .iter()
            .map(|(port, _)| (*port).to_owned())
            .collect::<Vec<_>>();
        let adapter = self
            .stream_adapter(&ctx, module, input_port, input.stream_id, &ports)
            .await?;
        match input.notification {
            StreamNotification::Item(_) => {
                for (port, value) in outputs {
                    let stream = adapter
                        .outputs
                        .iter()
                        .find(|(name, _)| name == port)
                        .ok_or_else(|| Error::InvalidPin(port.into()))?;
                    if let Some(value) = value {
                        stream.1.send_context(ctx.clone(), value).await?;
                    }
                }
            }
            StreamNotification::End(end) => {
                for (_, stream) in &adapter.outputs {
                    stream.finish(end.clone()).await?;
                }
                // stream_adapter above fails for a context without an execution.
                adapter_key(module, input_port, input.stream_id).take(ctx.execution().unwrap())?;
            }
        }
        Ok(())
    }
}

// Dropping an in-progress send must not leave a partially delivered fan-out
// looking successful. The owner, rather than a detached retry task, resolves it.
struct Sending {
    scope: ExecutionScope,
    _work: WorkGuard,
    armed: bool,
}
impl Sending {
    fn new(scope: &ExecutionScope) -> Result<Self> {
        Ok(Self {
            scope: scope.clone(),
            _work: scope.inner.work()?,
            armed: true,
        })
    }
}
impl Drop for Sending {
    fn drop(&mut self) {
        if self.armed {
            self.scope.fail(Error::ExecutionContract(
                "stream delivery future was abandoned".into(),
            ));
        }
    }
}

impl StreamHandle {
    pub fn id(&self) -> StreamId {
        self.0.id
    }
    pub async fn send(&self, value: Value) -> Result<()> {
        self.send_context(self.0.context.clone(), value).await
    }
    /// Send an item with its own variables and provenance. The context must
    /// belong to this stream's execution; instance routing remains frozen.
    pub async fn send_context(&self, mut ctx: ModuleContext, value: Value) -> Result<()> {
        if ctx.execution().map(|s| s.id()) != Some(self.0.scope.id()) {
            return Err(Error::ExecutionContract(
                "stream item belongs to another execution".into(),
            ));
        }
        ctx.stream_output = None;
        let _serial = tokio::select! {
            biased;
            _ = self.0.scope.cancel_token().cancelled() => return Err(Error::ExecutionClosed),
            lock = self.0.serial.lock() => lock,
        };
        self.0.scope.check()?;
        if !self.0.is_open() {
            return Err(Error::StreamClosed);
        }
        let mut sending = Sending::new(&self.0.scope)?;
        // Routing is frozen at stream creation. Preserve the instance stamp
        // applied there while retaining each item's variables and map frames.
        if let Some(key) = self.0.context.key() {
            ctx = ctx.with_key(key.clone());
        }
        let result = self
            .0
            .deliver_context(ctx, StreamNotification::Item(value))
            .await;
        sending.armed = false;
        result
    }
    pub async fn finish(&self, outcome: StreamOutcome) -> Result<()> {
        let _serial = tokio::select! {
            biased;
            _ = self.0.scope.cancel_token().cancelled() => return Err(Error::ExecutionClosed),
            lock = self.0.serial.lock() => lock,
        };
        self.0.scope.check()?;
        if !self.0.is_open() {
            return Err(Error::StreamClosed);
        }
        let mut sending = Sending::new(&self.0.scope)?;
        self.0.ended.store(true, Ordering::Release);
        if !self.0.outcome.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(outcome.clone());
            true
        }) {
            return Err(Error::ExecutionClosed);
        }
        self.0
            .deliver(StreamNotification::End(outcome.clone()))
            .await?;
        sending.armed = false;
        tracing::debug!(target: crate::trace::TARGET, execution = self.0.scope.id().0,
            stream = self.id().0, "stream ended");
        Ok(())
    }
    /// Observes the producer's terminal state even if the owning execution was
    /// cancelled and its module callbacks can no longer run.
    pub async fn wait(&self) -> StreamOutcome {
        let mut rx = self.0.outcome.subscribe();
        loop {
            if let Some(outcome) = rx.borrow_and_update().clone() {
                return outcome;
            }
            if rx.changed().await.is_err() {
                return StreamOutcome::Cancelled;
            }
        }
    }
}

impl ManagedStream {
    pub(crate) fn is_open(&self) -> bool {
        !self.ended.load(Ordering::Acquire)
    }

    async fn deliver(self: &Arc<Self>, notification: StreamNotification) -> Result<()> {
        self.deliver_context(self.context.clone(), notification)
            .await
    }

    async fn deliver_context(
        self: &Arc<Self>,
        mut ctx: ModuleContext,
        notification: StreamNotification,
    ) -> Result<()> {
        ctx.stream_output = None;
        let mut waiting = Vec::new();
        for edge in &self.edges {
            let delivery = Delivery::Stream(StreamDelivery {
                input: StreamInput {
                    stream_id: self.id,
                    notification: notification.clone(),
                },
                stream: self.clone(),
                _work: self.scope.inner.work()?,
            });
            match edge.try_push_delivery(ctx.clone(), delivery) {
                Ok(Pushed::Closed) => return self.disconnected(),
                Ok(pushed) => {
                    if matches!(pushed, Pushed::DroppedNew | Pushed::DroppedOld) {
                        tracing::debug!(target: crate::trace::TARGET, execution = self.scope.id().0,
                            stream = self.id.0, dropped = ?pushed, "stream value dropped");
                    }
                }
                Err(item) => waiting.push((edge, item)),
            }
        }
        for (edge, (ctx, delivery)) in waiting {
            let result = tokio::select! {
                biased;
                _ = self.scope.cancel_token().cancelled() => return Err(Error::ExecutionClosed),
                result = edge.push_delivery(ctx, delivery, self.scope.ma.stall_threshold(), || {}) => result,
            };
            if result == Pushed::Closed {
                return self.disconnected();
            }
        }
        Ok(())
    }

    fn disconnected<T>(&self) -> Result<T> {
        let error = Error::StreamDelivery("stream destination stopped or disconnected".into());
        self.scope.fail(error.clone());
        Err(error)
    }

    pub(crate) fn destination_closed(&self) {
        let _: Result<()> = self.disconnected();
    }

    pub(crate) fn abort(&self, outcome: &ExecutionOutcome) {
        self.ended.store(true, Ordering::Release);
        self.outcome.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(match outcome {
                ExecutionOutcome::Failed(e) => StreamOutcome::Failed(e.clone()),
                _ => StreamOutcome::Cancelled,
            });
            true
        });
        // Purging drops delivery guards and wakes full-queue producers. The
        // shared outcome is the out-of-band cancellation notification.
        for edge in &self.edges {
            edge.discard_stream(self.id);
            edge.unwatch_stream(self.id);
        }
        self.release();
    }

    pub(crate) fn release(&self) {
        for edge in &self.edges {
            edge.unwatch_stream(self.id);
        }
        if let Some((inlet, edge)) = &self.attachment
            && let Some(inlet) = inlet.upgrade()
        {
            inlet.detach(edge);
        }
    }
}

impl Drop for ManagedStream {
    fn drop(&mut self) {
        if self.is_open() {
            self.scope.fail(Error::ExecutionContract(
                "stream producer dropped without an end".into(),
            ));
        }
        self.release();
    }
}

fn make(
    scope: &ExecutionScope,
    ctx: ModuleContext,
    edges: Vec<Arc<EdgeQueue>>,
    attachment: Option<(Weak<Inlet>, Arc<EdgeQueue>)>,
) -> Result<StreamHandle> {
    let _registration = scope.inner.work()?;
    let stream = Arc::new(ManagedStream {
        body_owned: !scope.in_delivery,
        scope: scope.clone(),
        id: StreamId(NEXT_STREAM.fetch_add(1, Ordering::Relaxed)),
        context: ctx.with_execution(scope.clone()),
        ended: AtomicBool::new(false),
        outcome: watch::channel(None).0,
        serial: AsyncMutex::new(()),
        edges,
        attachment,
    });
    {
        let mut state = scope.inner.state.lock();
        state.streams.retain(|s| s.strong_count() > 0);
        state.streams.push(Arc::downgrade(&stream));
    }
    for edge in &stream.edges {
        if !edge.watch_stream(&stream) {
            stream.destination_closed();
            return Err(Error::StreamDelivery("destination closed".into()));
        }
    }
    if scope.check().is_err() {
        stream.abort(&ExecutionOutcome::Cancelled);
        return Err(Error::ExecutionClosed);
    }
    Ok(StreamHandle(stream))
}

/// A Rust output boundary. Subscribe before opening the output stream.
/// `recv` returns an error on owner cancellation, independently of queue capacity.
/// Receiving acknowledges delivery; the execution body owns further processing.
pub struct StreamReceiver {
    scope: ExecutionScope,
    inlet: Arc<Inlet>,
    key: OutputKey,
    edge: Arc<EdgeQueue>,
}
impl StreamReceiver {
    pub async fn recv(&mut self) -> Result<StreamInput> {
        loop {
            self.scope.check()?;
            if let Some((_, _, Delivery::Stream(delivery))) = self.inlet.pop_delivery(1) {
                return Ok(delivery.input.clone());
            }
            let execution = self.scope.handle();
            tokio::select! {
                biased;
                _ = self.scope.cancel_token().cancelled() => return Err(Error::ExecutionClosed),
                _ = execution.wait() => return Err(Error::ExecutionClosed),
                _ = self.inlet.ready() => {}
            }
        }
    }
}
impl Drop for StreamReceiver {
    fn drop(&mut self) {
        let mut outputs = self.scope.ma.stream_outputs.0.lock();
        if let Some(edges) = outputs.get_mut(&self.key) {
            edges.retain(|e| e.upgrade().is_some_and(|e| !Arc::ptr_eq(&e, &self.edge)));
            if edges.is_empty() {
                outputs.remove(&self.key);
            }
        }
        drop(outputs);
        self.inlet.close();
    }
}

impl ExecutionScope {
    /// Connects a producer to an exact runtime module/input, without changing
    /// the patch file. For an instance, pass the instance's copied runtime id.
    pub fn input_stream(
        &self,
        module: &str,
        port: &str,
        policy: EdgePolicy,
        capacity: usize,
    ) -> Result<StreamHandle> {
        self.check()?;
        self.ma.validate_execution_port(self, module, port, false)?;
        let inlet = self
            .ma
            .inlets
            .lock()
            .get(module)
            .cloned()
            .ok_or_else(|| Error::ModuleNotFound(module.into()))?;
        let edge = inlet.attach(port.into(), policy, capacity);
        let result = make(
            self,
            self.context(),
            vec![edge.clone()],
            Some((Arc::downgrade(&inlet), edge.clone())),
        );
        if result.is_err() {
            inlet.detach(&edge);
        }
        result
    }

    pub fn subscribe_output(
        &self,
        module: &str,
        port: &str,
        policy: EdgePolicy,
        capacity: usize,
    ) -> Result<StreamReceiver> {
        let _registration = self.inner.work()?;
        self.ma.validate_execution_port(self, module, port, true)?;
        let inlet = Arc::new(Inlet::new());
        inlet.open(1);
        let edge = inlet.attach(port.into(), policy, capacity);
        let key = (self.id(), module.to_owned(), port.to_owned());
        self.ma
            .stream_outputs
            .0
            .lock()
            .entry(key.clone())
            .or_default()
            .push(Arc::downgrade(&edge));
        Ok(StreamReceiver {
            scope: self.clone(),
            inlet,
            key,
            edge,
        })
    }
}

impl ModularAgent {
    /// Opens one stream on an output port. Targets are frozen at open time;
    /// disconnecting one fails the execution. Config ports are unsupported.
    pub async fn open_output_stream(
        &self,
        ctx: ModuleContext,
        module: &str,
        port: &str,
    ) -> Result<StreamHandle> {
        let scope = ctx
            .execution()
            .cloned()
            .ok_or_else(|| Error::ExecutionContract("context has no execution".into()))?;
        if !Arc::ptr_eq(&self.executions, &scope.ma.executions) {
            return Err(Error::ExecutionContract("foreign execution".into()));
        }
        scope.check()?;
        self.validate_execution_port(&scope, module, port, true)?;
        let targets = self.connection_targets(module, Some(port));
        let expected_targets = targets.len();
        // A stream freezes its targets before its first item. Route by the
        // execution's existing instance, never by an individual item's value.
        let route = self.route(module, &ctx, &Value::unit(), &targets, false);
        let targets = match route {
            Route::Direct => targets,
            Route::Targets(targets, error) => {
                if let Some(error) = error {
                    return Err(error);
                }
                targets
                    .into_iter()
                    .map(|(target, routed)| {
                        if routed.key() != ctx.key() {
                            return Err(Error::ExecutionContract(
                                "stream routing cannot change its execution instance".into(),
                            ));
                        }
                        Ok(target)
                    })
                    .collect::<Result<Vec<_>>>()?
            }
            Route::Create(_) => {
                return Err(Error::ExecutionContract(
                    "create the instance before starting an execution".into(),
                ));
            }
        };
        if targets.len() != expected_targets {
            return Err(Error::StreamDelivery(
                "a stream connection cannot be routed to its instance".into(),
            ));
        }
        let mut edges = targets
            .into_iter()
            .map(|target| {
                self.validate_execution_port(&scope, &target.target, &target.target_handle, false)?;
                target.edge.ok_or_else(|| {
                    Error::ExecutionContract("streams cannot target config ports".into())
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(subscribers) =
            self.stream_outputs
                .0
                .lock()
                .get(&(scope.id(), module.into(), port.into()))
        {
            edges.extend(subscribers.iter().filter_map(Weak::upgrade));
        }
        make(&scope, ctx, edges, None)
    }
}
