use modular_agent_core::{ModularAgentEvent, ModuleConfigs, PatchSpec, Value};
use modular_agent_desktop_lib::setup_agent;
use std::time::Duration;
use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri_plugin_modular_agent::ModularAgentExt;

#[tokio::test]
async fn reload_map_filter_and_press_sample_button() {
    reload_sample("map-filter", &[("run-sample", serde_json::json!([4, 6]))]).await;
}

#[tokio::test]
async fn reload_script_and_use_both_inputs() {
    reload_sample(
        "script",
        &[
            ("run-sample", 1.into()),
            ("run-sample", 2.into()),
            ("reset", 0.into()),
        ],
    )
    .await;
}

#[tokio::test]
async fn broken_programs_survive_save_and_reopen_for_repair() {
    let app = mock_builder()
        .plugin(tauri_plugin_modular_agent::init())
        .build(mock_context(noop_assets()))
        .unwrap();
    setup_agent(&app);
    let ma = app.ma();
    ma.ready().await.unwrap();
    let broken = r#"{
        "modules":[
            {"id":"map","def_name":"modular_agent_std::stream::MapModule","configs":{"language":"missing"}},
            {"id":"script","def_name":"modular_agent_std::script::ScriptModule","configs":{"source":"process("}}
        ],"connections":[]
    }"#;
    let id = ma.add_patch(PatchSpec::from_json(broken).unwrap()).unwrap();
    let saved = ma.get_patch_spec(&id).await.unwrap().to_json().unwrap();
    ma.remove_patch(&id).await.unwrap();
    assert!(ma.get_module_config_errors(None).is_empty());
    let id = ma.add_patch(PatchSpec::from_json(&saved).unwrap()).unwrap();
    let errors = ma.get_module_config_errors(Some(&id));
    assert_eq!(errors.len(), 2);
    assert!(ma.get_module_config_errors(Some("other")).is_empty());
    let mut events = ma.subscribe();
    for module in ma.get_patch_spec(&id).await.unwrap().modules {
        let (key, value, cause) = match module.node_id.as_str() {
            "map" => ("language", "javascript", "missing"),
            "script" => ("source", "process() {}", "script.js"),
            _ => unreachable!(),
        };
        assert!(errors[&module.id].contains(cause));
        let mut configs = ModuleConfigs::new();
        configs.set(key.into(), Value::string(value));
        ma.set_module_configs(module.id.clone(), configs.clone())
            .await
            .unwrap();
        // Undo restores an editable but invalid state; redo repairs it.
        ma.set_module_configs(module.id.clone(), module.configs.unwrap())
            .await
            .unwrap();
        assert_eq!(
            ma.get_module_config_errors(Some(&id))[&module.id],
            errors[&module.id]
        );
        ma.set_module_configs(module.id, configs).await.unwrap();
    }
    assert!(ma.get_module_config_errors(Some(&id)).is_empty());
    let mut refreshed = 0;
    while let Ok(event) = events.try_recv() {
        if let ModularAgentEvent::ModuleConfigErrorsChanged { patch_id } = event.event {
            assert_eq!(patch_id, id);
            refreshed += 1;
        }
    }
    assert_eq!(refreshed, 6);
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}

async fn reload_sample(name: &str, steps: &[(&str, serde_json::Value)]) {
    let app = mock_builder()
        .plugin(tauri_plugin_modular_agent::init())
        .build(mock_context(noop_assets()))
        .unwrap();
    setup_agent(&app);
    let ma = app.ma();
    ma.ready().await.unwrap();
    let path = format!(
        "{}/../../../examples/streams/.modular_agent/patches/standard/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let id = ma.open_patch_from_file(&path, None).await.unwrap();
    let saved = ma.get_patch_spec(&id).await.unwrap().to_json().unwrap();
    ma.remove_patch(&id).await.unwrap();
    let id = ma.add_patch(PatchSpec::from_json(&saved).unwrap()).unwrap();
    let patch = ma.get_patch_spec(&id).await.unwrap();
    let mut outputs = ma.subscribe_to_event(|event| match event.event {
        ModularAgentEvent::ChannelUpdated { channel, value } if channel.name == "output" => {
            Some(value.to_json())
        }
        _ => None,
    });
    ma.start_patch(&id).await.unwrap();
    for (node, expected) in steps {
        let button = patch.modules.iter().find(|m| m.node_id == *node).unwrap();
        let mut configs = ModuleConfigs::new();
        configs.set("unit".into(), Value::unit());
        ma.set_module_configs(button.id.clone(), configs)
            .await
            .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(5), outputs.recv())
            .await
            .unwrap();
        assert_eq!(output.as_ref(), Some(expected));
    }
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}
