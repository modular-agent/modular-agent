use crate::context::ModuleContext;
use crate::edge::Pushed;
use crate::instance::Route;
use crate::modular_agent::{ConnectionTarget, ModularAgent};
use crate::value::Value;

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
    let targets = ma.connection_targets(source, Some(port));
    let (ctx, targets) = match ma.route(source, &ctx, &targets, true) {
        Route::Create(key) => {
            ma.ensure_instance(&key).await;
            apply(ma.route(source, &ctx, &targets, false), ctx, targets)
        }
        route => apply(route, ctx, targets),
    };
    deliver(ma, source, targets, ctx, value).await;
}

fn apply(
    route: Route,
    ctx: ModuleContext,
    targets: Vec<ConnectionTarget>,
) -> (ModuleContext, Vec<ConnectionTarget>) {
    match route {
        Route::Direct | Route::Create(_) => (ctx, targets),
        Route::Stamp(key) => (ctx.with_key(key), targets),
        Route::Targets(targets) => (ctx, targets),
    }
}

/// Delivers a module's output without waiting: a full `wait` connection
/// does not get the value, and neither does an instance that would have to
/// be made first.
pub(crate) fn try_module_out(
    ma: &ModularAgent,
    source: &str,
    ctx: ModuleContext,
    port: &str,
    value: Value,
) {
    let targets = ma.connection_targets(source, Some(port));
    let (ctx, targets) = apply(ma.route(source, &ctx, &targets, false), ctx, targets);
    for target in targets {
        let Some(edge) = &target.edge else {
            ma.try_module_config_input(&target.target, &target.target_handle, value.clone())
                .unwrap_or_else(|e| {
                    log::error!("Failed to send config to {}: {}", target.target, e);
                });
            continue;
        };
        match edge.try_push(ctx.clone(), value.clone()) {
            Ok(Pushed::Closed) => ma.note_closed(source, &target),
            Ok(_) => {}
            Err(_) => log::warn!(
                "Dropped a value on {}:{} -> {}:{}: the queue is full",
                source,
                target.source_handle,
                target.target,
                target.target_handle
            ),
        }
    }
}

async fn deliver(
    ma: &ModularAgent,
    source: &str,
    targets: Vec<ConnectionTarget>,
    ctx: ModuleContext,
    value: Value,
) {
    // First pass without waiting, so one full queue does not delay the
    // connections that have room.
    let mut full = Vec::new();
    for target in targets {
        let Some(edge) = &target.edge else {
            ma.module_config_input(&target.target, &target.target_handle, value.clone())
                .await
                .unwrap_or_else(|e| {
                    log::error!("Failed to send config to {}: {}", target.target, e);
                });
            continue;
        };
        match edge.try_push(ctx.clone(), value.clone()) {
            Ok(Pushed::Closed) => ma.note_closed(source, &target),
            Ok(_) => {}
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
    }
}
