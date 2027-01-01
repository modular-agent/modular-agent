extern crate modular_agent_core as ma;

use ma::test_utils::{self, probe_receiver, recv_probe};
use ma::{ChannelKey, ConnectionSpec, ModuleContext, Value};

const SOURCE_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
const COUNTER_DEF: &str = "modular_agent_std::utils::CounterModule";
const PROBE_DEF: &str = "modular_agent_core::test_utils::TestProbeModule";

#[tokio::test]
async fn test_counter_counts_and_resets() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = ma.new_patch().unwrap();
    let counter_id = ma
        .add_module(patch_id.clone(), ma.new_module_spec(COUNTER_DEF).unwrap())
        .await
        .unwrap();
    for port in ["value", "reset"] {
        let mut source = ma.new_module_spec(SOURCE_DEF).unwrap();
        source
            .configs
            .as_mut()
            .unwrap()
            .set("name".into(), Value::string(port));
        let source_id = ma.add_module(patch_id.clone(), source).await.unwrap();
        ma.add_connection(
            &patch_id,
            ConnectionSpec {
                source: source_id,
                source_handle: "value".into(),
                target: counter_id.clone(),
                target_handle: port.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let probe_id = ma
        .add_module(patch_id.clone(), ma.new_module_spec(PROBE_DEF).unwrap())
        .await
        .unwrap();
    ma.add_connection(
        &patch_id,
        ConnectionSpec {
            source: counter_id,
            source_handle: "count".into(),
            target: probe_id.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ma.start_patch(&patch_id).await.unwrap();
    let probe = probe_receiver(&ma, &probe_id).await.unwrap();

    // Independent flows share the running count until a reset reaches the other port.
    for (port, expected) in [
        ("value", 1),
        ("value", 2),
        ("value", 3),
        ("reset", 0),
        ("value", 1),
    ] {
        let ctx = ModuleContext::new();
        ma.write_channel(&ChannelKey::global(port), ctx.clone(), Value::unit())
            .await;
        let (received, value) = recv_probe(&probe).await.unwrap();
        assert_eq!(received.id(), ctx.id());
        assert_eq!(value, Value::integer(expected));
    }
    ma.quit();
}
