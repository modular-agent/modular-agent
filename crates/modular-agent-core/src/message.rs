use crate::context::ModuleContext;
use crate::edge::Pushed;
use crate::error::Result;
use crate::instance::Route;
use crate::modular_agent::{ConnectionTarget, ModularAgent};
use crate::trace::{TARGET, ValuePreview};
use crate::value::Value;

/// Delivers a module's output to the connections leaving `port`.
///
/// Runs in the caller's task: there is no central router. Every queue with
/// room takes the value at once; the call then waits on each full `wait`
/// connection, so a slow consumer holds back the modules that feed it and
/// nothing else.
///
/// Fails when the value names no instance of a frame one of the connections
/// leads into ([`ModularAgent::route`]). The other connections have
/// delivered it by then.
pub(crate) async fn module_out(
    ma: &ModularAgent,
    source: &str,
    ctx: ModuleContext,
    port: &str,
    value: Value,
) -> Result<()> {
    trace_out(ma, source, &ctx, port, &value);
    ma.emit_module_output(source.to_string(), port.to_string());
    let targets = ma.connection_targets(source, Some(port));
    let route = match ma.route(source, &ctx, &value, &targets, true) {
        Route::Create(keys) => {
            for key in &keys {
                ma.ensure_instance(key).await;
            }
            ma.route(source, &ctx, &value, &targets, false)
        }
        route => route,
    };
    let (targets, failed) = apply(route, ctx, targets);
    deliver(ma, source, targets, value).await;
    failed
}

/// The targets a route leaves to deliver to, each with its context, and
/// what the route failed with.
fn apply(
    route: Route,
    ctx: ModuleContext,
    targets: Vec<ConnectionTarget>,
) -> (Vec<(ConnectionTarget, ModuleContext)>, Result<()>) {
    match route {
        Route::Direct | Route::Create(_) => (
            targets
                .into_iter()
                .map(|target| (target, ctx.clone()))
                .collect(),
            Ok(()),
        ),
        Route::Targets(targets, failed) => (targets, failed.map_or(Ok(()), Err)),
    }
}

/// Delivers a module's output without waiting: a full `wait` connection
/// does not get the value, and neither does an instance that would have to
/// be made first.
///
/// Fails as [`module_out`] does.
pub(crate) fn try_module_out(
    ma: &ModularAgent,
    source: &str,
    ctx: ModuleContext,
    port: &str,
    value: Value,
) -> Result<()> {
    trace_out(ma, source, &ctx, port, &value);
    ma.emit_module_output(source.to_string(), port.to_string());
    let targets = ma.connection_targets(source, Some(port));
    let route = ma.route(source, &ctx, &value, &targets, false);
    let (targets, failed) = apply(route, ctx, targets);
    for (target, ctx) in targets {
        let Some(edge) = &target.edge else {
            ma.try_module_config_input(&target.target, &target.target_handle, value.clone())
                .unwrap_or_else(|e| {
                    log::error!("Failed to send config to {}: {}", target.target, e);
                });
            continue;
        };
        match edge.try_push(ctx, value.clone()) {
            Ok(Pushed::Closed) => ma.note_closed(source, &target),
            Ok(pushed) => trace_dropped(source, &target, pushed),
            Err(_) => {
                log::warn!(
                    "Dropped a value on {}:{} -> {}:{}: the queue is full",
                    source,
                    target.source_handle,
                    target.target,
                    target.target_handle
                );
                trace_dropped(source, &target, Pushed::DroppedNew);
            }
        }
    }
    failed
}

async fn deliver(
    ma: &ModularAgent,
    source: &str,
    targets: Vec<(ConnectionTarget, ModuleContext)>,
    value: Value,
) {
    // First pass without waiting, so one full queue does not delay the
    // connections that have room.
    let mut full = Vec::new();
    for (target, ctx) in targets {
        let Some(edge) = &target.edge else {
            ma.module_config_input(&target.target, &target.target_handle, value.clone())
                .await
                .unwrap_or_else(|e| {
                    log::error!("Failed to send config to {}: {}", target.target, e);
                });
            continue;
        };
        match edge.try_push(ctx, value.clone()) {
            Ok(Pushed::Closed) => ma.note_closed(source, &target),
            Ok(pushed) => trace_dropped(source, &target, pushed),
            Err((ctx, value)) => full.push((target, ctx, value)),
        }
    }

    let stall_after = ma.stall_threshold();
    for (target, ctx, value) in full {
        let Some(edge) = &target.edge else {
            continue;
        };
        let pushed = edge
            .push(ctx, value, stall_after, || {
                log::warn!(
                    "Delivery stalled on {}:{} -> {}:{}",
                    source,
                    target.source_handle,
                    target.target,
                    target.target_handle
                );
                ma.emit_delivery_stalled(source, &target);
            })
            .await;
        if pushed == Pushed::Closed {
            ma.note_closed(source, &target);
        }
        trace_dropped(source, &target, pushed);
    }
}

/// Records a value leaving a port. The module's place is written on the
/// event itself: a value sent from outside `process()` (a timer, a tool call)
/// has no span to take it from.
fn trace_out(ma: &ModularAgent, source: &str, ctx: &ModuleContext, port: &str, value: &Value) {
    // Checked first so that the lookup is only made for a record somebody
    // takes.
    if !tracing::enabled!(target: TARGET, tracing::Level::DEBUG) {
        return;
    }
    let at = ma.trace_node(source);
    tracing::debug!(
        target: TARGET,
        patch = at.patch,
        patch_name = at.patch_name,
        node = at.node,
        instance = at.instance,
        module = source,
        flow = ctx.id(),
        port,
        value = %ValuePreview(value),
        "out"
    );
}

/// Records a value a connection's policy discarded.
fn trace_dropped(source: &str, target: &ConnectionTarget, pushed: Pushed) {
    let dropped = match pushed {
        Pushed::DroppedNew => "new",
        Pushed::DroppedOld => "old",
        Pushed::Queued | Pushed::Closed => return,
    };
    tracing::debug!(
        target: TARGET,
        module = source,
        port = target.source_handle,
        to_module = target.target,
        to_port = target.target_handle,
        dropped,
        "dropped"
    );
}
