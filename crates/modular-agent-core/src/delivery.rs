//! Internal delivery envelope; stream state exists only with the feature enabled.
use crate::Value;
#[cfg(feature = "structured-execution")]
use crate::{StreamId, StreamInput, StreamNotification};
#[cfg(feature = "structured-execution")]
use crate::{execution::WorkGuard, managed_stream::ManagedStream};
#[cfg(feature = "structured-execution")]
use std::sync::Arc;

#[cfg(feature = "structured-execution")]
pub(crate) struct StreamDelivery {
    pub input: StreamInput,
    pub stream: Arc<ManagedStream>,
    pub _work: WorkGuard,
}
pub(crate) enum Delivery {
    Value(Value),
    #[cfg(feature = "structured-execution")]
    Stream(StreamDelivery),
}
impl Delivery {
    pub(crate) fn terminal(&self) -> bool {
        match self {
            Self::Value(_) => false,
            #[cfg(feature = "structured-execution")]
            Self::Stream(s) => matches!(s.input.notification, StreamNotification::End(_)),
        }
    }
    pub(crate) fn is_cancelled(&self, _ctx: &crate::ModuleContext) -> bool {
        match self {
            Self::Value(_) => false,
            #[cfg(feature = "structured-execution")]
            Self::Stream(_) => _ctx.is_cancelled(),
        }
    }
    pub(crate) fn into_value(self) -> Value {
        match self {
            Self::Value(value) => value,
            #[cfg(feature = "structured-execution")]
            Self::Stream(_) => unreachable!("expected value delivery"),
        }
    }
    #[cfg(feature = "structured-execution")]
    pub(crate) fn stream_id(&self) -> Option<StreamId> {
        match self {
            Self::Stream(s) => Some(s.input.stream_id),
            _ => None,
        }
    }
}
