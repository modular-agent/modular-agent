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
    let scope = ctx
        .execution()
        .ok_or_else(|| Error::ExecutionContract("missing execution".into()))?
        .clone();
    for (port, item) in outputs {
        let key = ExecutionLocal::<StreamHandle>::new(
            module,
            format!("stream:{}:{port}", input.stream_id.0),
        );
        let stream = match key.with(&scope, |s| s.cloned())? {
            Some(stream) => stream,
            None => {
                let stream = ma.open_output_stream(ctx.clone(), module, port).await?;
                key.insert(&scope, stream.clone())?;
                stream
            }
        };
        match &input.notification {
            StreamNotification::Item(_) => {
                if let Some(item) = item {
                    stream.send(item).await?;
                }
            }
            StreamNotification::End(end) => {
                stream.finish(end.clone()).await?;
                key.take(&scope)?;
            }
        }
    }
    Ok(())
}
