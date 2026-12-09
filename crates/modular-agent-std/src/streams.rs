use modular_agent_core::*;

/// Stream-aware stateless forwarding. Open every declared output, including
/// empty filter branches, and retain handles in execution-owned state.
pub(crate) async fn forward(
    ma: &ModularAgent,
    module: &str,
    ctx: ModuleContext,
    input: StreamInput,
    outputs: Vec<(&str, Option<Value>)>,
) -> Result<()> {
    ma.forward_stream(module, "value", ctx, input, outputs)
        .await
}
