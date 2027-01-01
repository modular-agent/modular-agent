use std::sync::Arc;

use crate::CancellationToken;
use crate::channel::ChannelKey;
use crate::context::ModuleContext;
use crate::edge::{Delivery, EdgeQueue};
use crate::modular_agent::{ConnectionTarget, ModularAgent};
use crate::sequence::StreamLink;
use crate::value::Value;

/// A snapshot of one destination, shared by all deliveries of a sequence.
enum Target {
    Wire(String, ConnectionTarget),
    Subscription(ChannelKey, String, Arc<EdgeQueue>),
}

impl Target {
    fn edge(&self) -> Option<&EdgeQueue> {
        match self {
            Self::Wire(_, target) => target.edge.as_deref(),
            Self::Subscription(_, _, queue) => Some(queue),
        }
    }

    fn stalled(&self, ma: &ModularAgent) {
        match self {
            Self::Wire(source, target) => {
                log::warn!(
                    "Delivery stalled on {}:{} -> {}:{}",
                    source,
                    target.source_handle,
                    target.target,
                    target.target_handle
                );
                ma.emit_delivery_stalled(source, target);
            }
            Self::Subscription(channel, module, _) => {
                log::warn!("Delivery stalled on channel {channel} -> {module}");
            }
        }
    }
}

pub(crate) struct Route {
    target: Target,
    link: Option<StreamLink>,
}

impl Route {
    pub(crate) fn outputs(ma: &ModularAgent, source: &str, port: &str) -> Vec<Self> {
        ma.connection_targets(source, Some(port))
            .into_iter()
            .map(|target| Self {
                target: Target::Wire(source.to_owned(), target),
                link: None,
            })
            .collect()
    }

    pub(crate) fn subscription(channel: &ChannelKey, module: &str, queue: Arc<EdgeQueue>) -> Self {
        Self {
            target: Target::Subscription(channel.clone(), module.to_owned(), queue),
            link: None,
        }
    }

    /// Keep config destinations, but skip data queues with no current consumer.
    pub(crate) fn open(&mut self, owner: Option<CancellationToken>) -> bool {
        if let Some(edge) = self.target.edge() {
            self.link = edge.stream_link(owner);
            return self.link.is_some();
        }
        true
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        if let Some(link) = &self.link {
            link.abandon();
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Part<'a> {
    Start,
    Value(&'a Value),
    End,
}

/// Delivers a module's output to the connections leaving `port`.
///
/// Runs in the caller's task: there is no central router. Every queue with
/// room takes the value at once; the call then waits on each full `wait`
/// connection, so a slow consumer holds back the modules that feed it and
/// nothing else.
pub(crate) async fn module_out(
    ma: &ModularAgent,
    source: &str,
    ctx: ModuleContext,
    port: &str,
    value: Value,
) {
    let routes = Route::outputs(ma, source, port);
    deliver(ma, &routes, &ctx, Part::Value(&value)).await;
}

/// Delivers a module's output without waiting: a full `wait` connection
/// does not get the value.
pub(crate) fn try_module_out(
    ma: &ModularAgent,
    source: &str,
    ctx: ModuleContext,
    port: &str,
    value: Value,
) {
    for target in ma.connection_targets(source, Some(port)) {
        let Some(edge) = &target.edge else {
            ma.try_module_config_input(&target.target, &target.target_handle, value.clone())
                .unwrap_or_else(|e| {
                    log::error!("Failed to send config to {}: {}", target.target, e);
                });
            continue;
        };
        if edge
            .try_push(ctx.clone(), Delivery::Once(value.clone()))
            .is_err()
        {
            log::warn!(
                "Dropped a value on {}:{} -> {}:{}: the queue is full",
                source,
                target.source_handle,
                target.target,
                target.target_handle
            );
        }
    }
}

pub(crate) async fn deliver(
    ma: &ModularAgent,
    routes: &[Route],
    ctx: &ModuleContext,
    part: Part<'_>,
) {
    // First pass without waiting, so one full queue does not delay the
    // connections that have room.
    let mut full = Vec::new();
    for route in routes {
        let Some(edge) = route.target.edge() else {
            if let (Target::Wire(_, target), Part::Value(value)) = (&route.target, part)
                && let Err(e) = ma
                    .module_config_input(&target.target, &target.target_handle, value.clone())
                    .await
            {
                log::error!("Failed to send config to {}: {}", target.target, e);
            }
            continue;
        };
        let delivery = match (&route.link, part) {
            (None, Part::Value(value)) => Delivery::Once(value.clone()),
            (Some(link), Part::Start) => Delivery::Start(link.clone()),
            (Some(link), Part::Value(value)) => Delivery::Item(link.clone(), value.clone()),
            (Some(link), Part::End) => Delivery::End(link.clone()),
            (None, _) => unreachable!("explicit deliveries require an open route"),
        };
        if let Err((ctx, delivery)) = edge.try_push(ctx.clone(), delivery) {
            full.push((route, ctx, delivery));
        }
    }

    let stall_after = ma.stall_threshold();
    for (route, ctx, delivery) in full {
        let edge = route.target.edge().expect("only queues can be full");
        let push = edge.push(ctx, delivery, stall_after, || route.target.stalled(ma));
        if let Some(link) = &route.link {
            tokio::select! {
                _ = link.cancelled() => {}
                _ = push => {}
            }
        } else {
            push.await;
        }
    }
}
