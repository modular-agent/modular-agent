use crate::context::ModuleContext;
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
    deliver(ma, source, targets, ctx, value).await;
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
        if edge.try_push(ctx.clone(), value.clone()).is_err() {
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
        if let Err((ctx, value)) = edge.try_push(ctx.clone(), value.clone()) {
            full.push((target, ctx, value));
        }
    }

    let stall_after = ma.stall_threshold();
    for (target, ctx, value) in full {
        let Some(edge) = &target.edge else {
            continue;
        };
        edge.push(ctx, value, stall_after, || {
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
    }
}
