//! The `llm.request` span: one request to a provider, from sending it to the
//! end of its response, under core's trace target.

use modular_agent_core::Message;
use modular_agent_core::trace::TARGET;
use tracing::field::Empty;

use crate::provider::ModelIdentifier;

pub(crate) fn request_span(model_id: &ModelIdentifier, stream: bool) -> tracing::Span {
    tracing::info_span!(
        target: TARGET,
        "llm.request",
        provider = model_id.config.id,
        model = model_id.model_name,
        stream,
        // Known only once the response has ended.
        stop_reason = Empty,
        input_tokens = Empty,
        output_tokens = Empty,
        cache_read_tokens = Empty,
        cache_write_tokens = Empty,
    )
}

/// Records how the response ended and what it used on the request's span.
pub(crate) fn record_response(message: &Message) {
    let span = tracing::Span::current();
    if let Some(stop_reason) = &message.stop_reason {
        span.record("stop_reason", stop_reason.as_str());
    }
    if let Some(usage) = &message.usage {
        span.record("input_tokens", usage.input_tokens);
        span.record("output_tokens", usage.output_tokens);
        span.record("cache_read_tokens", usage.cache_read_tokens);
        span.record("cache_write_tokens", usage.cache_write_tokens);
    }
}
