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
