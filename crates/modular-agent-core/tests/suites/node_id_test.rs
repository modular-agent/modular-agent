extern crate modular_agent_core as ma;

use ma::{ConnectionSpec, ModularAgent, ModuleSpec, PatchSpec, Sharing};

use crate::common;

const COUNTER_DEF: &str = common::modules::CounterModule::DEF_NAME;
const EXTERNAL_IN_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
const EXTERNAL_OUT_DEF: &str = "modular_agent_core::channel_module::ExternalChannelOutModule";
const LOCAL_IN_DEF: &str = "modular_agent_core::channel_module::LocalChannelInModule";
const LOCAL_OUT_DEF: &str = "modular_agent_core::channel_module::LocalChannelOutModule";

fn counter(id: &str) -> ModuleSpec {
    ModuleSpec {
        id: id.into(),
        def_name: COUNTER_DEF.into(),
        ..Default::default()
    }
}

fn connection(source: &str, target: &str) -> ConnectionSpec {
    ConnectionSpec {
        source: source.into(),
        source_handle: "count".into(),
        target: target.into(),
        target_handle: "in".into(),
        ..Default::default()
    }
}

fn is_generated(node_id: &str) -> bool {
    node_id.len() == 16 && node_id.chars().all(|c| c.is_ascii_hexdigit())
}

/// Saves the patch and returns the file's text.
async fn save(ma: &ModularAgent, patch_id: &str, path: &std::path::Path) -> String {
    ma.save_patch(patch_id, path.to_str().unwrap())
        .await
        .unwrap();
    std::fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn node_ids_survive_save_and_reload() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let dir = tempfile::tempdir().unwrap();

    let spec = PatchSpec {
        modules: vec![counter("first"), counter("second")],
        connections: vec![connection("first", "second")],
        ..Default::default()
    };
    let patch_id = ma.add_patch(spec).unwrap();

    // Loaded: the file's ids became node ids, and the runtime ids are new.
    let loaded = ma.get_patch_spec(&patch_id).await.unwrap();
    assert_eq!(loaded.modules[0].node_id, "first");
    assert_eq!(loaded.modules[1].node_id, "second");
    assert_ne!(loaded.modules[0].id, "first");
    assert_eq!(loaded.connections[0].source, loaded.modules[0].id);
    assert_eq!(loaded.connections[0].target, loaded.modules[1].id);

    // Saved: modules and connections are back on the node ids.
    let path = dir.path().join("patch.json");
    let json = save(&ma, &patch_id, &path).await;
    assert!(!json.contains("node_id"));
    let saved = PatchSpec::from_json(&json).unwrap();
    assert_eq!(saved.modules[0].id, "first");
    assert_eq!(saved.modules[1].id, "second");
    assert_eq!(saved.connections, vec![connection("first", "second")]);

    // Reloaded and saved again: the file does not change.
    let reloaded_id = ma
        .open_patch_from_file(path.to_str().unwrap(), None)
        .await
        .unwrap();
    assert_ne!(
        ma.get_patch_spec(&reloaded_id).await.unwrap().modules[0].id,
        loaded.modules[0].id
    );
    let json_again = save(&ma, &reloaded_id, &dir.path().join("again.json")).await;
    assert_eq!(json_again, json);

    ma.quit();
}

#[tokio::test]
async fn missing_and_duplicate_ids_get_node_ids() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let dir = tempfile::tempdir().unwrap();

    let spec = PatchSpec {
        modules: vec![counter(""), counter("dup"), counter("dup")],
        ..Default::default()
    };
    let patch_id = ma.add_patch(spec).unwrap();

    let loaded = ma.get_patch_spec(&patch_id).await.unwrap();
    let node_ids: Vec<&str> = loaded.modules.iter().map(|m| m.node_id.as_str()).collect();
    assert!(is_generated(node_ids[0]), "{}", node_ids[0]);
    assert_eq!(node_ids[1], "dup");
    assert!(is_generated(node_ids[2]), "{}", node_ids[2]);
    assert_ne!(node_ids[0], node_ids[2]);

    // The assigned ids are written, and stay the same from then on.
    let path = dir.path().join("patch.json");
    let json = save(&ma, &patch_id, &path).await;
    let saved = PatchSpec::from_json(&json).unwrap();
    let saved_ids: Vec<&str> = saved.modules.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(saved_ids, node_ids);

    let reloaded_id = ma
        .open_patch_from_file(path.to_str().unwrap(), None)
        .await
        .unwrap();
    let json_again = save(&ma, &reloaded_id, &dir.path().join("again.json")).await;
    assert_eq!(json_again, json);

    ma.quit();
}

#[tokio::test]
async fn spec_from_a_loaded_patch_keeps_its_node_ids() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();

    let spec = PatchSpec {
        modules: vec![counter("first"), counter("second")],
        connections: vec![connection("first", "second")],
        ..Default::default()
    };
    let patch_id = ma.add_patch(spec).unwrap();

    // What a host does for "save as": load the running spec as a new patch.
    let running = ma.get_patch_spec(&patch_id).await.unwrap();
    let copy_id = ma.add_patch(running.clone()).unwrap();
    let copy = ma.get_patch_spec(&copy_id).await.unwrap();
    assert_eq!(copy.modules[0].node_id, "first");
    assert_eq!(copy.modules[1].node_id, "second");
    assert_ne!(copy.modules[0].id, running.modules[0].id);

    // The running spec itself serializes to the file form.
    let saved = PatchSpec::from_json(&running.to_json().unwrap()).unwrap();
    assert_eq!(saved.modules[0].id, "first");
    assert_eq!(saved.connections, vec![connection("first", "second")]);

    ma.quit();
}

#[tokio::test]
async fn added_modules_get_node_ids() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();

    let patch_id = ma.new_patch().unwrap();
    let def = ma.get_module_definition(COUNTER_DEF).unwrap();

    let module_id = ma
        .add_module(patch_id.clone(), def.to_spec())
        .await
        .unwrap();
    let added = ma.get_module_spec(&module_id).await.unwrap();
    assert!(is_generated(&added.node_id), "{}", added.node_id);

    // Pasting a copy: the node id is taken, so the copy gets its own.
    let (pasted, _) = ma
        .add_modules_and_connections(&patch_id, &vec![added.clone()], &vec![])
        .await
        .unwrap();
    assert!(is_generated(&pasted[0].node_id));
    assert_ne!(pasted[0].node_id, added.node_id);

    // Re-adding a removed module: the node id is free again, so it is kept.
    ma.remove_module(&patch_id, &module_id).await.unwrap();
    let (restored, _) = ma
        .add_modules_and_connections(&patch_id, &vec![added.clone()], &vec![])
        .await
        .unwrap();
    assert_eq!(restored[0].node_id, added.node_id);
    assert_ne!(restored[0].id, added.id);

    // An update cannot change it.
    ma.update_module_spec(&restored[0].id, &serde_json::json!({ "node_id": "other" }))
        .await
        .unwrap();
    let spec = ma.get_module_spec(&restored[0].id).await.unwrap();
    assert_eq!(spec.node_id, added.node_id);
    assert!(!spec.extensions.contains_key("node_id"));

    // Nor the runtime id; the rest of the update still applies.
    ma.update_module_spec(
        &restored[0].id,
        &serde_json::json!({ "id": "other", "x": 1 }),
    )
    .await
    .unwrap();
    let spec = ma.get_module_spec(&restored[0].id).await.unwrap();
    assert_eq!(spec.id, restored[0].id);
    assert_eq!(spec.extensions.get("x"), Some(&serde_json::json!(1)));
    assert!(!spec.extensions.contains_key("id"));
    assert!(ma.get_module_spec("other").await.is_none());

    // Nor the definition name: the instance stays the type it was built as.
    ma.update_module_spec(
        &restored[0].id,
        &serde_json::json!({ "def_name": "other::Def", "y": 2 }),
    )
    .await
    .unwrap();
    let spec = ma.get_module_spec(&restored[0].id).await.unwrap();
    assert_eq!(spec.def_name, COUNTER_DEF);
    assert_eq!(spec.extensions.get("y"), Some(&serde_json::json!(2)));
    assert!(!spec.extensions.contains_key("def_name"));

    ma.quit();
}

#[tokio::test]
async fn shared_is_saved_and_restored() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let dir = tempfile::tempdir().unwrap();

    let with_shared = |id: &str, shared| ModuleSpec {
        shared,
        ..counter(id)
    };
    let spec = PatchSpec {
        modules: vec![
            with_shared("on", Some(true)),
            with_shared("off", Some(false)),
            with_shared("unset", None),
        ],
        ..Default::default()
    };
    let patch_id = ma.add_patch(spec).unwrap();

    let path = dir.path().join("patch.json");
    let json = save(&ma, &patch_id, &path).await;
    let file: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(file["modules"][0]["shared"], serde_json::json!(true));
    assert_eq!(file["modules"][1]["shared"], serde_json::json!(false));
    assert!(file["modules"][2].get("shared").is_none());

    let reloaded_id = ma
        .open_patch_from_file(path.to_str().unwrap(), None)
        .await
        .unwrap();
    let reloaded = ma.get_patch_spec(&reloaded_id).await.unwrap();
    let shared: Vec<Option<bool>> = reloaded.modules.iter().map(|m| m.shared).collect();
    assert_eq!(shared, vec![Some(true), Some(false), None]);

    // Settable through an update; null goes back to the type's default.
    let module_id = reloaded.modules[2].id.clone();
    ma.update_module_spec(&module_id, &serde_json::json!({ "shared": true }))
        .await
        .unwrap();
    let spec = ma.get_module_spec(&module_id).await.unwrap();
    assert_eq!(spec.shared, Some(true));
    assert!(!spec.extensions.contains_key("shared"));
    ma.update_module_spec(&module_id, &serde_json::json!({ "shared": null }))
        .await
        .unwrap();
    assert_eq!(ma.get_module_spec(&module_id).await.unwrap().shared, None);

    ma.quit();
}

#[tokio::test]
async fn types_that_cannot_be_copied_are_always_shared() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();

    let sharing = |def_name: &str| ma.get_module_definition(def_name).unwrap().sharing;
    assert_eq!(sharing(EXTERNAL_IN_DEF), Sharing::AlwaysShared);
    assert_eq!(sharing(EXTERNAL_OUT_DEF), Sharing::AlwaysShared);
    assert_eq!(
        sharing(ma::tool::CustomToolModule::DEF_NAME),
        Sharing::AlwaysShared
    );
    assert_eq!(sharing(LOCAL_IN_DEF), Sharing::PerInstance);
    assert_eq!(sharing(LOCAL_OUT_DEF), Sharing::PerInstance);
    assert_eq!(sharing(COUNTER_DEF), Sharing::PerInstance);

    // A node cannot opt out: the setting is dropped on load.
    let spec = PatchSpec {
        modules: vec![ModuleSpec {
            id: "in".into(),
            def_name: EXTERNAL_IN_DEF.into(),
            shared: Some(false),
            ..Default::default()
        }],
        ..Default::default()
    };
    let patch_id = ma.add_patch(spec).unwrap();
    let loaded = ma.get_patch_spec(&patch_id).await.unwrap();
    assert_eq!(loaded.modules[0].shared, None);

    ma.quit();
}
