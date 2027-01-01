extern crate modular_agent_core as ma;

use ma::test_utils::{self, probe_receiver, recv_probe};
use ma::{ConnectionSpec, ModularAgent, ModuleContext, Value, value_array};

const PROBE_DEF: &str = "modular_agent_core::test_utils::TestProbeModule";

/// Add a probe module wired to `source`'s `out_port` and return its receiver
/// factory id (call `probe_receiver` after the patch is started).
async fn add_probe(ma: &ModularAgent, patch_id: &str, source: &str, out_port: &str) -> String {
    let probe_def = ma.get_module_definition(PROBE_DEF).unwrap();
    let probe_id = ma
        .add_module(patch_id.to_string(), probe_def.to_spec())
        .await
        .unwrap();
    ma.add_connection(
        patch_id,
        ConnectionSpec {
            source: source.to_string(),
            source_handle: out_port.into(),
            target: probe_id.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    probe_id
}

#[tokio::test]
async fn array_length_counts_nested_values_once() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = ma.new_patch().unwrap();
    let length_id = ma
        .add_module(
            patch_id.clone(),
            ma.get_module_definition("modular_agent_std::array::ArrayLengthModule")
                .unwrap()
                .to_spec(),
        )
        .await
        .unwrap();
    let probe_id = add_probe(&ma, &patch_id, &length_id, "value").await;
    ma.start_patch(&patch_id).await.unwrap();
    let probe = probe_receiver(&ma, &probe_id).await.unwrap();

    let ctx = ModuleContext::new();
    let array = Value::array(value_array![Value::integer(1), Value::array_default()]);
    ma.get_module(&length_id)
        .unwrap()
        .lock()
        .await
        .process(ctx.clone(), "array".into(), array)
        .await
        .unwrap();

    let (received, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(received.id(), ctx.id());
    assert_eq!(value, Value::integer(2));
    ma.quit();
}
