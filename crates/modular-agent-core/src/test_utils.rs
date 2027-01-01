#![cfg(feature = "test-utils")]

use crate::error::Result;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc},
    time::timeout,
};

use crate::{
    AsModule, ChannelKey, Error, ModularAgent, ModularAgentEvent, ModuleContext, ModuleData,
    ModuleSpec, Value, modular_agent,
};

static PORT_VALUE: &str = "value";

/// Setting up ModularAgent
pub async fn setup_modular_agent() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();

    // set an observer to receive channel updates
    subscribe_channel_update_observer(&ma).unwrap();

    ma
}

/// Load and start an patch from a file.
#[cfg(feature = "file")]
pub async fn open_and_start_patch(ma: &ModularAgent, path: &str) -> Result<String> {
    let id = ma.open_patch_from_file(path, None).await?;
    ma.start_patch(&id).await?;
    Ok(id)
}

// Channel update subscription

type ChannelUpdateReceiver = Arc<AsyncMutex<mpsc::UnboundedReceiver<(ChannelKey, Value)>>>;

thread_local! {
    static CHANNEL_UPDATE_RX: RefCell<Option<ChannelUpdateReceiver>> = const { RefCell::new(None) };
}

pub fn subscribe_channel_update_observer(ma: &ModularAgent) -> Result<()> {
    let update_rx = ma.subscribe_to_event(|envelope| {
        if let ModularAgentEvent::ChannelUpdated { channel, value } = envelope.event {
            Some((channel, value))
        } else {
            None
        }
    });

    CHANNEL_UPDATE_RX.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(AsyncMutex::new(update_rx)));
    });
    Ok(())
}

pub const DEFAULT_OUTPUT_TIMEOUT: Duration = Duration::from_secs(1);

fn channel_update_rx() -> Result<ChannelUpdateReceiver> {
    CHANNEL_UPDATE_RX
        .with(|slot| slot.borrow().clone())
        .ok_or_else(|| Error::SendMessageFailed("channel update receiver not initialized".into()))
}

pub async fn recv_channel_update_with_timeout(duration: Duration) -> Result<(ChannelKey, Value)> {
    let rx = channel_update_rx()?;
    let mut rx = rx.lock().await;
    timeout(duration, rx.recv())
        .await
        .map_err(|_| Error::SendMessageFailed("channel update receive timed out".into()))?
        .ok_or_else(|| Error::SendMessageFailed("channel update receiver closed".into()))
}

/// Expects the next channel update to be `expected_value` on `expected`.
pub async fn expect_channel_update(expected: &ChannelKey, expected_value: &Value) -> Result<()> {
    let (channel, value) = recv_channel_update_with_timeout(DEFAULT_OUTPUT_TIMEOUT).await?;
    if &channel == expected && &value == expected_value {
        Ok(())
    } else {
        Err(Error::SendMessageFailed(format!(
            "expected channel '{}' with value {:?}, got '{}' with value {:?}",
            expected, expected_value, channel, value
        )))
    }
}

pub async fn expect_local_value(
    patch_id: &str,
    var_name: &str,
    expected_value: &Value,
) -> Result<()> {
    expect_channel_update(&ChannelKey::patch(patch_id, var_name), expected_value).await
}

/// Writes a value to a channel of a patch and expects the update of that
/// channel to come next.
pub async fn write_and_expect_local_value(
    ma: &ModularAgent,
    patch_id: &str,
    var_name: &str,
    value: Value,
) -> Result<()> {
    ma.write_channel(
        &ChannelKey::patch(patch_id, var_name),
        ModuleContext::new(),
        value.clone(),
    )
    .await;
    expect_local_value(patch_id, var_name, &value).await
}

// TestProbeModule

pub type ProbeEvent = (ModuleContext, Value);

pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct ProbeReceiver(Arc<AsyncMutex<mpsc::UnboundedReceiver<ProbeEvent>>>);

impl ProbeReceiver {
    pub async fn recv_with_timeout(&self, duration: Duration) -> Result<ProbeEvent> {
        let mut rx = self.0.lock().await;
        timeout(duration, rx.recv())
            .await
            .map_err(|_| Error::SendMessageFailed("probe receive timed out".into()))?
            .ok_or_else(|| Error::SendMessageFailed("probe channel closed".into()))
    }

    pub async fn recv(&self) -> Result<ProbeEvent> {
        self.recv_with_timeout(DEFAULT_PROBE_TIMEOUT).await
    }
}

#[modular_agent(
    title = "TestProbeModule",
    category = "Test",
    inputs = [PORT_VALUE],
    outputs = []
)]
pub struct TestProbeModule {
    data: ModuleData,
    tx: mpsc::UnboundedSender<ProbeEvent>,
    rx: ProbeReceiver,
}

impl TestProbeModule {
    /// Receive next probe event using the instance's own receiver.
    pub async fn recv_with_timeout(&self, duration: Duration) -> Result<ProbeEvent> {
        self.rx.recv_with_timeout(duration).await
    }

    /// Clone the internal receiver so callers can drop module locks before awaiting.
    pub fn probe_receiver(&self) -> ProbeReceiver {
        self.rx.clone()
    }
}

/// Helper to fetch the probe receiver for a TestProbeModule by id.
pub async fn probe_receiver(ma: &ModularAgent, module_id: &str) -> Result<ProbeReceiver> {
    let probe = ma
        .get_module(module_id)
        .ok_or_else(|| Error::ModuleNotFound(module_id.to_string()))?;
    let probe_guard = probe.lock().await;
    let probe_module = probe_guard
        .as_module::<TestProbeModule>()
        .ok_or_else(|| Error::ModuleNotFound(module_id.to_string()))?;
    Ok(probe_module.probe_receiver())
}

/// Await one probe event with timeout on the given receiver.
pub async fn recv_probe_with_timeout(
    probe_rec: &ProbeReceiver,
    duration: Duration,
) -> Result<ProbeEvent> {
    probe_rec.recv_with_timeout(duration).await
}

/// Receive one probe event with the default timeout.
pub async fn recv_probe(probe_rec: &ProbeReceiver) -> Result<ProbeEvent> {
    probe_rec.recv().await
}

#[async_trait]
impl AsModule for TestProbeModule {
    fn new(ma: crate::ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let rx = ProbeReceiver(Arc::new(AsyncMutex::new(rx)));

        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            tx,
            rx,
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        // Ignore send failures in tests; probe won't fail the pipeline
        let _ = self.tx.send((ctx, value));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use modular_agent_core::test_utils::TestProbeModule;
    use modular_agent_core::{Error, ModularAgent, ModuleContext, Value};
    use tokio::time::Duration;

    #[tokio::test]
    async fn probe_receives_in_order() {
        let ma = ModularAgent::new();
        let def = TestProbeModule::module_definition();
        let spec = def.to_spec();
        let mut probe = TestProbeModule::new(ma, "p1".into(), spec).unwrap();

        probe
            .process(ModuleContext::new(), "in".into(), Value::integer(1))
            .await
            .unwrap();
        let (_ctx, v1) = probe.probe_receiver().recv().await.unwrap();
        assert_eq!(v1, Value::integer(1));

        probe
            .process(ModuleContext::new(), "in".into(), Value::integer(2))
            .await
            .unwrap();
        let (_ctx, v2) = probe.probe_receiver().recv().await.unwrap();
        assert_eq!(v2, Value::integer(2));
    }

    #[tokio::test]
    async fn probe_times_out() {
        let ma = ModularAgent::new();
        let def = TestProbeModule::module_definition();
        let spec = def.to_spec();
        let probe = TestProbeModule::new(ma, "p1".into(), spec).unwrap();
        let err = probe
            .recv_with_timeout(Duration::from_millis(10))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::SendMessageFailed(_)));
    }

    #[tokio::test]
    async fn probe_receiver_clone_works() {
        let ma = ModularAgent::new();
        let def = TestProbeModule::module_definition();
        let spec = def.to_spec();
        let mut probe = TestProbeModule::new(ma, "p1".into(), spec).unwrap();
        let rx1 = probe.probe_receiver();
        let rx2 = probe.probe_receiver();

        probe
            .process(ModuleContext::new(), "in".into(), Value::integer(42))
            .await
            .unwrap();

        // Either receiver can consume the message (both clone the same inner receiver)
        let (_ctx, v) = rx1.recv().await.unwrap();
        assert_eq!(v, Value::integer(42));

        // Ensure timeout when no further messages exist
        let err = rx2
            .recv_with_timeout(Duration::from_millis(10))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::SendMessageFailed(_)));
    }
}
