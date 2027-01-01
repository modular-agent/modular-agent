use modular_agent_core::{ModularAgent, ModuleConfigs, ModuleEditError, ModuleSpec, Value};
use modular_agent_javascript::JavaScriptInterpreter;
use modular_agent_std as _;
use serde_json::json;

const MAP: &str = "modular_agent_std::stream::MapModule";

fn language(name: &str) -> ModuleConfigs {
    let mut configs = ModuleConfigs::new();
    configs.set("language".into(), Value::string(name));
    configs
}

fn setup() -> (ModularAgent, String) {
    let ma = ModularAgent::init().unwrap();
    JavaScriptInterpreter::register(&ma);
    let patch = ma.new_patch().unwrap();
    (ma, patch)
}

#[tokio::test]
async fn rollback_discards_diagnostics_with_the_batch() {
    let (ma, patch) = setup();
    let mut broken = ma.new_module_spec(MAP).unwrap();
    broken.configs = Some(language("missing"));
    let unknown = ModuleSpec {
        def_name: "unknown".into(),
        ..Default::default()
    };
    ma.add_modules_and_connections(&patch, &vec![broken, unknown], &vec![])
        .await
        .unwrap_err();
    assert!(ma.get_patch_spec(&patch).await.unwrap().modules.is_empty());
    assert!(ma.get_module_config_errors(None).is_empty());
    ma.quit();
}

#[tokio::test]
async fn direct_edits_are_visible_even_while_holding_the_module_lock() {
    let (ma, patch) = setup();
    let id = ma
        .add_module(patch.clone(), ma.new_module_spec(MAP).unwrap())
        .await
        .unwrap();
    let handle = ma.get_module(&id).unwrap();
    let mut module = handle.lock().await;
    module
        .set_config("language".into(), Value::string("missing"))
        .unwrap_err();
    assert_eq!(
        ma.get_module_config_errors(Some(&patch))[&id],
        module.config_error().unwrap().to_string()
    );
    module.set_configs(language("other")).unwrap_err();
    assert!(ma.get_module_config_errors(None)[&id].contains("other"));
    module
        .update_spec(&json!({"configs":{"language":"javascript"}}))
        .unwrap();
    assert!(ma.get_module_config_errors(None).is_empty());
    drop(module);
    ma.quit();
}

#[tokio::test]
async fn detached_loop_cannot_restore_a_removed_diagnostic() {
    let (ma, patch) = setup();
    ma.ready().await.unwrap();
    let id = ma
        .add_module(patch.clone(), ma.new_module_spec(MAP).unwrap())
        .await
        .unwrap();
    let handle = ma.get_module(&id).unwrap();
    ma.start_patch(&patch).await.unwrap();
    ma.set_module_configs(id.clone(), language("queued"))
        .await
        .unwrap();
    ma.remove_module(&patch, &id).await.unwrap();
    // Keep the old instance alive. Even a later edit to it must be invisible.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while handle.lock().await.config_error().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the old loop should drain pending edits before Stop");
    assert!(ma.get_module_config_errors(None).is_empty());
    handle
        .lock()
        .await
        .set_configs(language("detached"))
        .unwrap_err();
    assert!(ma.get_module_config_errors(None).is_empty());
    ma.quit();
}

#[tokio::test]
async fn repeated_edits_distinguish_acceptance_from_application() {
    let (ma, patch) = setup();
    ma.ready().await.unwrap();
    let id = ma
        .add_module(patch.clone(), ma.new_module_spec(MAP).unwrap())
        .await
        .unwrap();
    for running in [false, true] {
        if running {
            ma.start_patch(&patch).await.unwrap();
        }
        for _ in 0..2 {
            ma.set_module_configs(id.clone(), language("missing"))
                .await
                .unwrap();
            assert!(matches!(
                ma.apply_module_configs(id.clone(), language("missing"))
                    .await,
                Err(ModuleEditError::Changed(_))
            ));
            assert!(matches!(
                ma.edit_module_spec(&id, &json!({"configs":{"language":"missing"}}))
                    .await,
                Err(ModuleEditError::Changed(_))
            ));
        }
        ma.apply_module_configs(id.clone(), language("javascript"))
            .await
            .unwrap();
        assert!(ma.get_module_config_errors(None).is_empty());
    }
    ma.stop_patch(&patch).await.unwrap();
    ma.quit();
}
