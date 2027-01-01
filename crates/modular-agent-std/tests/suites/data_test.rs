extern crate modular_agent_core as ma;

use im::{hashmap, vector};
use ma::test_utils::{probe_receiver, recv_probe};
use ma::{ConnectionSpec, ModuleConfigs, ModuleContext, Value, test_utils};

const PATCH: &str = "tests/patches/Std_Data_test.json";

const SET_VALUE_DEF: &str = "modular_agent_std::data::SetValueModule";
const PROBE_DEF: &str = "modular_agent_core::test_utils::TestProbeModule";

/// Add one module (configs adjusted by `configure`) wired to a probe, start the
/// patch, and return the module id with the probe receiver.
async fn setup_module_with_probe(
    ma: &ma::ModularAgent,
    def_name: &str,
    out_port: &str,
    configure: impl FnOnce(&mut ModuleConfigs),
) -> (String, ma::test_utils::ProbeReceiver) {
    let patch_id = ma.new_patch().unwrap();
    let mut spec = ma.get_module_definition(def_name).unwrap().to_spec();
    if let Some(configs) = spec.configs.as_mut() {
        configure(configs);
    }
    let module_id = ma.add_module(patch_id.clone(), spec).await.unwrap();
    let probe_id = ma
        .add_module(
            patch_id.clone(),
            ma.get_module_definition(PROBE_DEF).unwrap().to_spec(),
        )
        .await
        .unwrap();
    ma.add_connection(
        &patch_id,
        ConnectionSpec {
            source: module_id.clone(),
            source_handle: out_port.into(),
            target: probe_id.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ma.start_patch(&patch_id).await.unwrap();
    let probe = probe_receiver(ma, &probe_id).await.unwrap();
    (module_id, probe)
}

fn item(name: &str) -> Value {
    Value::object(hashmap! {
        "name".to_string() => Value::string(name),
    })
}

#[tokio::test]
async fn test_get_value_nested_object_and_array() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = test_utils::open_and_start_patch(&ma, PATCH).await.unwrap();

    test_utils::write_and_expect_local_value(
        &ma,
        &patch_id,
        "get_in",
        Value::object(hashmap! { "item".to_string() => item("hello") }),
    )
    .await
    .unwrap();
    test_utils::expect_local_value(&patch_id, "get_out", &Value::string("hello"))
        .await
        .unwrap();

    test_utils::write_and_expect_local_value(&ma, &patch_id, "get_key", Value::string("name"))
        .await
        .unwrap();
    test_utils::write_and_expect_local_value(&ma, &patch_id, "get_in", item("direct"))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "get_out", &Value::string("direct"))
        .await
        .unwrap();

    // An array applies the key to each element
    test_utils::write_and_expect_local_value(
        &ma,
        &patch_id,
        "get_in",
        Value::array(vector![item("one"), item("two"),]),
    )
    .await
    .unwrap();
    test_utils::expect_local_value(
        &patch_id,
        "get_out",
        &Value::array(vector![Value::string("one"), Value::string("two"),]),
    )
    .await
    .unwrap();

    ma.quit();
}

#[tokio::test]
async fn test_set_value_writes_dot_path() {
    let ma = test_utils::setup_modular_agent().await;
    let (set_id, probe) = setup_module_with_probe(&ma, SET_VALUE_DEF, "value", |cfg| {
        cfg.set("key".into(), Value::string("user.name"));
        cfg.set("value".into(), Value::string("Alice"));
    })
    .await;

    let module = ma.get_module(&set_id).unwrap();
    module
        .lock()
        .await
        .process(
            ModuleContext::new(),
            "value".into(),
            Value::object(hashmap! {
                "user".to_string() => Value::object(hashmap! {}),
            }),
        )
        .await
        .unwrap();

    let (_ctx, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(
        value,
        Value::object(hashmap! {
            "user".to_string() => Value::object(hashmap! {
                "name".to_string() => Value::string("Alice"),
            }),
        })
    );

    ma.quit();
}
