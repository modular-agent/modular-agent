extern crate modular_agent_core as ma;

use std::time::Duration;

use im::{hashmap, vector};
use ma::llm::Message;
use ma::test_utils::{ProbeReceiver, probe_receiver, recv_probe, recv_probe_with_timeout};
use ma::{ConnectionSpec, ModuleConfigs, ModuleContext, Value, test_utils};

const PATCH: &str = "tests/patches/Std_Data_test.json";

const ZIP_OBJ_DEF: &str = "modular_agent_std::data::ZipToObjectModule";
const SET_VALUE_DEF: &str = "modular_agent_std::data::SetValueModule";
const LOCAL_IN_DEF: &str = "modular_agent_core::channel_module::LocalChannelInModule";
const LOCAL_OUT_DEF: &str = "modular_agent_core::channel_module::LocalChannelOutModule";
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

/// Mattermost Listener shape: `{ message: Message, user, channel }`.
fn listener_value(text: &str) -> Value {
    Value::object(hashmap! {
        "message".to_string() => Value::message(Message::user(text.to_string())),
        "user".to_string() => Value::string("alice"),
        "channel".to_string() => Value::string("town-square"),
    })
}

#[tokio::test]
async fn test_get_value_message_content() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = test_utils::open_and_start_patch(&ma, PATCH).await.unwrap();

    // key `message.content` resolves through the Message value
    test_utils::write_and_expect_local_value(&ma, &patch_id, "get_in", listener_value("hello"))
        .await
        .unwrap();
    test_utils::expect_local_value(&patch_id, "get_out", &Value::string("hello"))
        .await
        .unwrap();

    // A bare Message input works too
    test_utils::write_and_expect_local_value(&ma, &patch_id, "get_key", Value::string("content"))
        .await
        .unwrap();
    test_utils::write_and_expect_local_value(
        &ma,
        &patch_id,
        "get_in",
        Value::message(Message::user("direct".to_string())),
    )
    .await
    .unwrap();
    test_utils::expect_local_value(&patch_id, "get_out", &Value::string("direct"))
        .await
        .unwrap();

    // An array applies the key to each element (e.g. an LLM history)
    test_utils::write_and_expect_local_value(
        &ma,
        &patch_id,
        "get_in",
        Value::array(vector![
            Value::message(Message::user("one".to_string())),
            Value::message(Message::assistant("two".to_string())),
        ]),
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

#[tokio::test]
async fn test_zip_to_object_fifo() {
    let ma = test_utils::setup_modular_agent().await;
    // Default keys are the port indices "0" / "1"
    let (zip_id, probe) = setup_module_with_probe(&ma, ZIP_OBJ_DEF, "object", |_| {}).await;

    let ctx = ModuleContext::new();
    let module = ma.get_module(&zip_id).unwrap();
    {
        let mut guard = module.lock().await;
        for (port, v) in [("0", 1), ("1", 2)] {
            guard
                .process(ctx.clone(), port.into(), Value::integer(v))
                .await
                .unwrap();
        }
    }

    let (_ctx, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(
        value,
        Value::object(hashmap! {
            "0".to_string() => Value::integer(1),
            "1".to_string() => Value::integer(2),
        })
    );

    ma.quit();
}

/// Longer than an LLM request that a branch of a flow can be waiting for.
const SLOW_BRANCH: Duration = Duration::from_secs(61);

/// Feeds the two inputs of one flow to a context-mode ZipToObject, the second one
/// `SLOW_BRANCH` after the first.
async fn zip_with_a_slow_branch(ma: &ma::ModularAgent, ttl_sec: Option<i64>) -> ProbeReceiver {
    let (zip_id, probe) = setup_module_with_probe(ma, ZIP_OBJ_DEF, "object", |cfg| {
        cfg.set("use_ctx".into(), Value::boolean(true));
        if let Some(ttl_sec) = ttl_sec {
            cfg.set("ttl_sec".into(), Value::integer(ttl_sec));
        }
    })
    .await;
    let ctx = ModuleContext::new();
    let module = ma.get_module(&zip_id).unwrap();
    let mut guard = module.lock().await;
    guard
        .process(ctx.clone(), "0".into(), Value::integer(1))
        .await
        .unwrap();
    crate::pass_time(SLOW_BRANCH).await;
    guard
        .process(ctx, "1".into(), Value::integer(2))
        .await
        .unwrap();
    probe
}

#[tokio::test]
async fn test_zip_to_object_context_mode_waits_for_a_slow_branch() {
    let ma = test_utils::setup_modular_agent().await;
    let probe = zip_with_a_slow_branch(&ma, None).await;

    let (_ctx, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(
        value,
        Value::object(hashmap! {
            "0".to_string() => Value::integer(1),
            "1".to_string() => Value::integer(2),
        })
    );

    ma.quit();
}

#[tokio::test]
async fn test_zip_to_object_context_mode_drops_inputs_after_ttl() {
    let ma = test_utils::setup_modular_agent().await;
    let probe = zip_with_a_slow_branch(&ma, Some(60)).await;

    assert!(
        recv_probe_with_timeout(&probe, Duration::from_millis(300))
            .await
            .is_err()
    );

    ma.quit();
}

#[tokio::test]
async fn test_zip_to_object_restores_parked_keys() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = ma.new_patch().unwrap();
    let def = ma.get_module_definition(ZIP_OBJ_DEF).unwrap();

    // reconcile_spec parks the undeclared k0/k1 configs under a "_" prefix when a
    // patch is loaded; new() must pick the values back up.
    let mut spec = def.to_spec();
    let mut configs = spec.configs.take().unwrap();
    configs.set("_k0".into(), Value::string("alpha"));
    configs.set("_k1".into(), Value::string("beta"));
    spec.configs = Some(configs);
    let module_id = ma.add_module(patch_id.clone(), spec).await.unwrap();

    let created = ma.get_module_spec(&module_id).await.unwrap();
    let configs = created.configs.expect("configs must be present");
    assert_eq!(configs.get_string("k0").unwrap(), "alpha");
    assert_eq!(configs.get_string("k1").unwrap(), "beta");
    assert!(!configs.contains_key("_k0"), "the parked key must be gone");

    ma.quit();
}

#[tokio::test]
async fn test_zip_to_object_save_reload_roundtrip() {
    let ma = test_utils::setup_modular_agent().await;

    // LocalIn "zip_in0"/"zip_in1" -> ZipToObject(k0=alpha, k1=beta) -> LocalOut "zip_out"
    let patch_id = ma.new_patch().unwrap();
    let zip_id = ma
        .add_module(
            patch_id.clone(),
            ma.get_module_definition(ZIP_OBJ_DEF).unwrap().to_spec(),
        )
        .await
        .unwrap();
    let mut key_configs = ModuleConfigs::new();
    key_configs.set("k0".into(), Value::string("alpha"));
    key_configs.set("k1".into(), Value::string("beta"));
    ma.set_module_configs(zip_id.clone(), key_configs)
        .await
        .unwrap();

    for (i, name) in ["zip_in0", "zip_in1"].iter().enumerate() {
        let mut spec = ma.get_module_definition(LOCAL_IN_DEF).unwrap().to_spec();
        if let Some(configs) = spec.configs.as_mut() {
            configs.set("name".into(), Value::string(*name));
        }
        let in_id = ma.add_module(patch_id.clone(), spec).await.unwrap();
        ma.add_connection(
            &patch_id,
            ConnectionSpec {
                source: in_id,
                source_handle: "value".into(),
                target: zip_id.clone(),
                target_handle: i.to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let mut out_spec = ma.get_module_definition(LOCAL_OUT_DEF).unwrap().to_spec();
    if let Some(configs) = out_spec.configs.as_mut() {
        configs.set("name".into(), Value::string("zip_out"));
    }
    let out_id = ma.add_module(patch_id.clone(), out_spec).await.unwrap();
    ma.add_connection(
        &patch_id,
        ConnectionSpec {
            source: zip_id.clone(),
            source_handle: "object".into(),
            target: out_id,
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let path = std::env::temp_dir().join(format!("ma_zip_roundtrip_{}.json", std::process::id()));
    let path_str = path.to_string_lossy().to_string();
    ma.save_patch(&patch_id, &path_str).await.unwrap();
    ma.quit();

    // Reload in a fresh instance: the saved key names must survive and drive the zip.
    // Module ids are reassigned on load, so look the module up by def_name.
    let ma = test_utils::setup_modular_agent().await;
    let patch_id = test_utils::open_and_start_patch(&ma, &path_str)
        .await
        .unwrap();

    let patch_spec = ma.get_patch_spec(&patch_id).await.unwrap();
    let zip_spec = patch_spec
        .modules
        .iter()
        .find(|a| a.def_name == ZIP_OBJ_DEF)
        .expect("zip module must be in the reloaded patch");
    let configs = zip_spec.configs.clone().expect("configs must be present");
    assert_eq!(configs.get_string("k0").unwrap(), "alpha");
    assert_eq!(configs.get_string("k1").unwrap(), "beta");

    test_utils::write_and_expect_local_value(&ma, &patch_id, "zip_in0", Value::integer(1))
        .await
        .unwrap();
    test_utils::write_and_expect_local_value(&ma, &patch_id, "zip_in1", Value::integer(2))
        .await
        .unwrap();
    test_utils::expect_local_value(
        &patch_id,
        "zip_out",
        &Value::object(hashmap! {
            "alpha".to_string() => Value::integer(1),
            "beta".to_string() => Value::integer(2),
        }),
    )
    .await
    .unwrap();

    ma.quit();
    let _ = std::fs::remove_file(&path);
}
