//! A flow can have several overlapping streams, each with its own receiver.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use tokio_util::sync::CancellationToken;

use crate::edge::{Delivery, Inlet};
use crate::message::{self, Part, Route};
use crate::module::report_input_error;
use crate::{ChannelKey, Error, ModularAgent, Module, ModuleContext, Result, Value};

/// An open output port or channel stream. Writes on the same writer are
/// ordered. Dropping it without calling [`finish`](Self::finish) abandons
/// this stream and releases its receivers without a successful end.
#[must_use = "finish the stream explicitly, even if it is empty"]
pub struct SequenceWriter {
    ma: ModularAgent,
    ctx: ModuleContext,
    routes: Vec<Route>,
    channel: Option<ChannelKey>,
    owner: Option<CancellationToken>,
}

impl SequenceWriter {
    pub(crate) async fn open(
        ma: &ModularAgent,
        ctx: ModuleContext,
        mut routes: Vec<Route>,
        channel: Option<ChannelKey>,
        owner: Option<CancellationToken>,
    ) -> Result<Self> {
        routes.retain_mut(|route| route.open(owner.clone()));
        let writer = Self {
            ma: ma.base(),
            ctx: ctx.tracked(ma),
            routes,
            channel,
            owner,
        };
        writer.send(Part::Start).await?;
        Ok(writer)
    }

    /// Enqueue the next value, waiting for space according to each connection's policy.
    pub async fn write(&mut self, value: Value) -> Result<()> {
        self.send(Part::Value(&value)).await
    }

    /// Enqueue the end once, after all previously written values.
    pub async fn finish(self) -> Result<()> {
        self.send(Part::End).await
    }

    async fn send(&self, part: Part<'_>) -> Result<()> {
        tokio::select! {
            biased;
            _ = self.ctx.interrupted() => Err(Error::Cancelled),
            _ = stopped(&self.owner) => Err(Error::Cancelled),
            _ = async {
                if let (Some(channel), Part::Value(value)) = (&self.channel, part) {
                    self.ma.set_channel_value(channel, value.clone());
                }
                message::deliver(&self.ma, &self.routes, &self.ctx, part).await;
                if let (Some(channel), Part::Value(value)) = (&self.channel, part) {
                    self.ma.emit_channel_updated(channel.clone(), value.clone());
                }
            } => Ok(()),
        }
    }
}

/// The input passed to [`AsModule::open_stream`](crate::AsModule::open_stream).
pub struct StreamStart {
    /// Flow shared by all values in this stream.
    pub ctx: ModuleContext,
    /// The receiving port.
    pub port: String,
    /// True for a compact one-shot send. An explicitly opened stream may
    /// also contain just one value, but its length is unknown at the start.
    pub is_single: bool,
}

/// State dedicated to one opening of one input. The module loop calls
/// receivers serially, in delivery order, interleaving independent streams.
/// On interruption the receiver is dropped without calling `finish`.
/// Its methods can be dropped at any await point. An error is reported
/// through the module's error output and ends just this input receiver.
#[async_trait]
pub trait StreamReceiver: Send + 'static {
    /// Process the next value before the loop takes another delivery.
    async fn write(&mut self, value: Value) -> Result<()>;

    /// Handle a successful end, including the end of an empty stream.
    async fn finish(self: Box<Self>) -> Result<()>;
}

/// Forward a stream using the output writer itself as the receiver.
#[async_trait]
impl StreamReceiver for SequenceWriter {
    async fn write(&mut self, value: Value) -> Result<()> {
        SequenceWriter::write(self, value).await
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        SequenceWriter::finish(*self).await
    }
}

async fn stopped(owner: &Option<CancellationToken>) {
    match owner {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// One opening on one destination queue.
#[derive(Debug, Clone)]
pub(crate) struct StreamLink(Arc<LinkState>);

#[derive(Debug)]
struct LinkState {
    // Child of the destination queue's lifetime.
    cancel: CancellationToken,
    // Until End is queued, a module writer also belongs to its source loop.
    owner: Option<CancellationToken>,
    end_queued: AtomicBool,
}

impl StreamLink {
    pub(crate) fn new(cancel: CancellationToken, owner: Option<CancellationToken>) -> Self {
        Self(Arc::new(LinkState {
            cancel,
            owner,
            end_queued: AtomicBool::new(false),
        }))
    }

    // The cancellation future retains this Arc until the entry is removed.
    // Its identity is local to this loop and never enters the payload.
    fn key(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    // After the queue accepts End, the writer may disappear immediately
    // without interrupting the consumer still processing earlier values.
    pub(crate) fn end_queued(&self) {
        self.0.end_queued.store(true, Ordering::Release);
    }

    pub(crate) fn abandon(&self) {
        if !self.0.end_queued.load(Ordering::Acquire) {
            self.cancel();
        }
    }

    fn cancel(&self) {
        self.0.cancel.cancel();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.cancel.is_cancelled()
    }

    pub(crate) async fn cancelled(&self) {
        tokio::select! {
            _ = self.0.cancel.cancelled() => return,
            _ = stopped(&self.0.owner) => self.abandon(),
        }
        self.0.cancel.cancelled().await;
    }

    async fn interrupted(link: Option<&Self>, ctx: &ModuleContext) {
        if let Some(link) = link {
            tokio::select! {
                _ = link.cancelled() => {}
                _ = ctx.interrupted() => link.cancel(),
            }
        } else {
            ctx.interrupted().await;
        }
    }
}

/// Only the module loop owns the receivers. No module lock is held between
/// deliveries and no task or extra data queue is needed for an open stream.
#[derive(Default)]
pub(crate) struct InputStreams {
    active: HashMap<usize, Option<Box<dyn StreamReceiver>>>,
    interrupted: FuturesUnordered<BoxFuture<'static, StreamLink>>,
}

impl InputStreams {
    /// Reap abandoned inputs even if the module never receives another value.
    pub(crate) async fn recv(
        &mut self,
        inlet: &Inlet,
        owner: u64,
    ) -> (String, ModuleContext, Delivery) {
        loop {
            tokio::select! {
                biased;
                Some(link) = self.interrupted.next(), if !self.interrupted.is_empty() => {
                    self.active.remove(&link.key());
                }
                input = async {
                    loop {
                        if let Some(input) = inlet.pop(owner) {
                            return input;
                        }
                        inlet.ready().await;
                    }
                } => return input,
            }
        }
    }

    pub(crate) async fn dispatch(
        &mut self,
        module: &mut dyn Module,
        ctx: ModuleContext,
        port: String,
        delivery: Delivery,
    ) -> Result<()> {
        let link = delivery.link().cloned();
        let result = tokio::select! {
            biased;
            _ = StreamLink::interrupted(link.as_ref(), &ctx) => return Ok(()),
            result = self.process(module, &ctx, &port, delivery) => result,
        };
        match result {
            // process() reports its own errors and supports cooperative flow abort.
            Ok(Some(value)) => module.process(ctx, port, value).await,
            Ok(None) => Ok(()),
            Err(error) => {
                if let Some(link) = link {
                    link.cancel();
                }
                report_input_error(module, ctx, &error).await;
                Err(error)
            }
        }
    }

    // Return a value only for modules that chose ordinary per-value processing.
    async fn process(
        &mut self,
        module: &mut dyn Module,
        ctx: &ModuleContext,
        port: &str,
        delivery: Delivery,
    ) -> Result<Option<Value>> {
        if delivery.value().is_some() {
            module
                .ma()
                .emit_module_input(module.id().to_owned(), port.to_owned());
        }
        match delivery {
            Delivery::Once(value) => {
                let start = StreamStart {
                    ctx: ctx.clone(),
                    port: port.to_owned(),
                    is_single: true,
                };
                if let Some(mut receiver) = module.open_stream(start).await? {
                    receiver.write(value).await?;
                    if !ctx.is_cancelled() || ctx.is_wind_down() {
                        receiver.finish().await?;
                    }
                } else {
                    return Ok(Some(value));
                }
            }
            Delivery::Start(link) => {
                let start = StreamStart {
                    ctx: ctx.clone(),
                    port: port.to_owned(),
                    is_single: false,
                };
                let receiver = module.open_stream(start).await?;
                self.active.insert(link.key(), receiver);
                let ctx = ctx.clone();
                self.interrupted.push(Box::pin(async move {
                    StreamLink::interrupted(Some(&link), &ctx).await;
                    link
                }));
            }
            Delivery::Item(link, value) => match self.active.get_mut(&link.key()) {
                Some(Some(receiver)) => receiver.write(value).await?,
                Some(None) => return Ok(Some(value)),
                None => {}
            },
            Delivery::End(link) => {
                if let Some(Some(receiver)) = self.active.remove(&link.key()) {
                    receiver.finish().await?;
                }
                link.cancel(); // retire the cancellation future
            }
        }
        Ok(None)
    }
}
