extern crate modular_agent_core as ma;

use ma::{Error, FrameSpec, ModularAgent, ModularAgentEvent, ModuleSpec, PatchSpec};
use serde_json::json;
use tokio::sync::broadcast;

use crate::common;

const COUNTER_DEF: &str = common::modules::CounterModule::DEF_NAME;
const EXTERNAL_IN_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";

fn counter(id: &str) -> ModuleSpec {
    ModuleSpec {
        id: id.into(),
        def_name: COUNTER_DEF.into(),
        ..Default::default()
    }
}

fn frame(id: &str) -> FrameSpec {
    FrameSpec {
        id: id.into(),
        ..Default::default()
    }
}

fn child(id: &str, parent: &str) -> FrameSpec {
    FrameSpec {
        parent: Some(parent.into()),
        ..frame(id)
    }
}

/// A patch with one counter and the frame "f", and the counter's id.
async fn patch_with_frame(ma: &ModularAgent) -> (String, String) {
    let patch_id = ma
        .add_patch(PatchSpec {
            modules: vec![counter("counter")],
            frames: vec![frame("f")],
            ..Default::default()
        })
        .unwrap();
    let module_id = ma.get_patch_spec(&patch_id).await.unwrap().modules[0]
        .id
        .clone();
    (patch_id, module_id)
}

async fn frames(ma: &ModularAgent, patch_id: &str) -> Vec<FrameSpec> {
    ma.get_patch_spec(patch_id).await.unwrap().frames
}

async fn frame_of(ma: &ModularAgent, module_id: &str) -> Option<String> {
    ma.get_module_spec(module_id).await.unwrap().frame
}

#[tokio::test]
async fn frames_survive_save_and_reload() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let dir = tempfile::tempdir().unwrap();

    let patch_id = ma
        .add_patch(PatchSpec {
            modules: vec![counter("inside"), counter("outside")],
            ..Default::default()
        })
        .unwrap();
    let inside = ma.get_patch_spec(&patch_id).await.unwrap().modules[0]
        .id
        .clone();
    let mut added = FrameSpec {
        key: "thread".into(),
        ..Default::default()
    };
    added
        .update(&json!({ "x": 240, "y": -480, "width": 720, "height": 480, "title": "Chat" }))
        .unwrap();
    let frame_id = ma.add_frame(&patch_id, added.clone()).await.unwrap();
    ma.set_module_frame(&patch_id, &inside, Some(frame_id.clone()))
        .await
        .unwrap();

    let path = dir.path().join("patch.json");
    ma.save_patch(&patch_id, path.to_str().unwrap())
        .await
        .unwrap();
    let json = std::fs::read_to_string(&path).unwrap();

    let reloaded_id = ma
        .open_patch_from_file(path.to_str().unwrap(), None)
        .await
        .unwrap();
    let reloaded = ma.get_patch_spec(&reloaded_id).await.unwrap();
    assert_eq!(reloaded.frames.len(), 1);
    assert_eq!(reloaded.frames[0].id, frame_id);
    assert_eq!(reloaded.frames[0].parent, None);
    assert_eq!(reloaded.frames[0].key, "thread");
    assert_eq!(reloaded.frames[0].extensions, added.extensions);
    assert_eq!(reloaded.modules[0].node_id, "inside");
    assert_eq!(reloaded.modules[0].frame, Some(frame_id));
    assert_eq!(reloaded.modules[1].frame, None);

    // Saved again: the file does not change.
    let again = dir.path().join("again.json");
    ma.save_patch(&reloaded_id, again.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&again).unwrap(), json);

    ma.quit();
}

#[tokio::test]
async fn patch_without_frames_is_written_without_them() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();

    let patch_id = ma
        .add_patch(PatchSpec {
            modules: vec![counter("counter")],
            ..Default::default()
        })
        .unwrap();
    let json = ma
        .get_patch_spec(&patch_id)
        .await
        .unwrap()
        .to_json()
        .unwrap();
    assert!(!json.contains("frame"), "{json}");

    ma.quit();
}

#[tokio::test]
async fn add_frame_assigns_an_id_and_checks_the_frame() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, _) = patch_with_frame(&ma).await;

    let id = ma.add_frame(&patch_id, frame("")).await.unwrap();
    assert_eq!(id.len(), 16);
    assert_eq!(frames(&ma, &patch_id).await.len(), 2);

    assert!(matches!(
        ma.add_frame(&patch_id, frame("f")).await,
        Err(Error::FrameAlreadyExists(id)) if id == "f"
    ));
    assert!(matches!(
        ma.add_frame(&patch_id, child("g", "missing")).await,
        Err(Error::FrameNotFound(id)) if id == "missing"
    ));
    assert!(matches!(
        ma.add_frame(&patch_id, child("g", "g")).await,
        Err(Error::FrameCycle(id)) if id == "g"
    ));
    assert!(matches!(
        ma.add_frame(&patch_id, child("g", "f")).await,
        Err(Error::NestedFrame(id)) if id == "g"
    ));
    assert!(matches!(
        ma.add_frame("missing", frame("g")).await,
        Err(Error::PatchNotFound(_))
    ));
    assert_eq!(frames(&ma, &patch_id).await.len(), 2);

    ma.quit();
}

#[tokio::test]
async fn update_frame_spec_changes_key_and_extensions() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, _) = patch_with_frame(&ma).await;

    ma.update_frame_spec(
        &patch_id,
        "f",
        &json!({ "id": "other", "key": "user.id", "x": 240, "title": "Users" }),
    )
    .await
    .unwrap();
    let updated = &frames(&ma, &patch_id).await[0];
    assert_eq!(updated.id, "f");
    assert_eq!(updated.key, "user.id");
    assert_eq!(updated.extensions.get("x"), Some(&json!(240)));
    assert_eq!(updated.extensions.get("title"), Some(&json!("Users")));
    assert!(!updated.extensions.contains_key("id"));

    ma.update_frame_spec(&patch_id, "f", &json!({ "title": null, "parent": null }))
        .await
        .unwrap();
    let updated = &frames(&ma, &patch_id).await[0];
    assert!(!updated.extensions.contains_key("title"));
    assert_eq!(updated.parent, None);

    ma.quit();
}

#[tokio::test]
async fn update_frame_spec_that_fails_changes_nothing() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, _) = patch_with_frame(&ma).await;
    ma.add_frame(&patch_id, frame("g")).await.unwrap();

    assert!(matches!(
        ma.update_frame_spec(&patch_id, "f", &json!({ "key": "k", "parent": "f" }))
            .await,
        Err(Error::FrameCycle(id)) if id == "f"
    ));
    assert!(matches!(
        ma.update_frame_spec(&patch_id, "f", &json!({ "key": "k", "parent": "g" }))
            .await,
        Err(Error::NestedFrame(id)) if id == "f"
    ));
    assert!(matches!(
        ma.update_frame_spec(&patch_id, "f", &json!({ "key": "k", "parent": "missing" }))
            .await,
        Err(Error::FrameNotFound(id)) if id == "missing"
    ));
    assert!(matches!(
        ma.update_frame_spec(&patch_id, "f", &json!({ "title": "t", "key": 1 }))
            .await,
        Err(Error::SerializationError(_))
    ));
    assert!(matches!(
        ma.update_frame_spec(&patch_id, "missing", &json!({ "key": "k" }))
            .await,
        Err(Error::FrameNotFound(id)) if id == "missing"
    ));

    let unchanged = &frames(&ma, &patch_id).await[0];
    assert_eq!(unchanged.key, "");
    assert_eq!(unchanged.parent, None);
    assert!(unchanged.extensions.is_empty());

    ma.quit();
}

#[tokio::test]
async fn set_module_frame_puts_a_module_in_and_out() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, module_id) = patch_with_frame(&ma).await;

    ma.set_module_frame(&patch_id, &module_id, Some("f".into()))
        .await
        .unwrap();
    assert_eq!(frame_of(&ma, &module_id).await.as_deref(), Some("f"));
    assert_eq!(
        ma.get_patch_spec(&patch_id).await.unwrap().modules[0]
            .frame
            .as_deref(),
        Some("f")
    );

    assert!(matches!(
        ma.set_module_frame(&patch_id, &module_id, Some("missing".into()))
            .await,
        Err(Error::FrameNotFound(id)) if id == "missing"
    ));
    assert!(matches!(
        ma.set_module_frame(&patch_id, "missing", Some("f".into()))
            .await,
        Err(Error::ModuleNotInPatch(id)) if id == "missing"
    ));
    assert_eq!(frame_of(&ma, &module_id).await.as_deref(), Some("f"));

    ma.set_module_frame(&patch_id, &module_id, None)
        .await
        .unwrap();
    assert_eq!(frame_of(&ma, &module_id).await, None);

    ma.quit();
}

#[tokio::test]
async fn shared_type_cannot_be_in_a_frame() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, _) = patch_with_frame(&ma).await;
    let is_shared_in_frame = |result: Result<String, Error>| matches!(result, Err(Error::SharedModuleInFrame(def)) if def == EXTERNAL_IN_DEF);

    let external = ma
        .add_module(
            patch_id.clone(),
            ma.new_module_spec(EXTERNAL_IN_DEF).unwrap(),
        )
        .await
        .unwrap();
    let moved = ma
        .set_module_frame(&patch_id, &external, Some("f".into()))
        .await;
    assert!(is_shared_in_frame(moved.map(|()| String::new())));
    assert_eq!(frame_of(&ma, &external).await, None);

    let mut framed = ma.new_module_spec(EXTERNAL_IN_DEF).unwrap();
    framed.frame = Some("f".into());
    assert!(is_shared_in_frame(
        ma.add_module(patch_id.clone(), framed.clone()).await
    ));
    let pasted = ma
        .add_modules_and_connections(&patch_id, &vec![counter("pasted"), framed], &vec![])
        .await;
    assert!(is_shared_in_frame(pasted.map(|_| String::new())));
    assert_eq!(ma.get_patch_spec(&patch_id).await.unwrap().modules.len(), 2);

    ma.quit();
}

#[tokio::test]
async fn added_module_is_in_the_frame_of_its_spec() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, _) = patch_with_frame(&ma).await;
    let framed = |id: &str, frame: &str| ModuleSpec {
        frame: Some(frame.into()),
        ..counter(id)
    };

    let added = ma
        .add_module(patch_id.clone(), framed("added", "f"))
        .await
        .unwrap();
    assert_eq!(frame_of(&ma, &added).await.as_deref(), Some("f"));

    let (pasted, _) = ma
        .add_modules_and_connections(&patch_id, &vec![framed("pasted", "f")], &vec![])
        .await
        .unwrap();
    assert_eq!(pasted[0].frame.as_deref(), Some("f"));
    assert_eq!(frame_of(&ma, &pasted[0].id).await.as_deref(), Some("f"));

    assert!(matches!(
        ma.add_module(patch_id.clone(), framed("lost", "missing")).await,
        Err(Error::FrameNotFound(id)) if id == "missing"
    ));
    assert!(matches!(
        ma.add_modules_and_connections(
            &patch_id,
            &vec![counter("first"), framed("lost", "missing")],
            &vec![],
        )
        .await,
        Err(Error::FrameNotFound(id)) if id == "missing"
    ));
    assert_eq!(ma.get_patch_spec(&patch_id).await.unwrap().modules.len(), 3);

    ma.quit();
}

#[tokio::test]
async fn removing_a_frame_keeps_its_modules() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, module_id) = patch_with_frame(&ma).await;
    ma.add_frame(&patch_id, frame("g")).await.unwrap();
    let other = ma
        .add_module(
            patch_id.clone(),
            ModuleSpec {
                frame: Some("g".into()),
                ..counter("other")
            },
        )
        .await
        .unwrap();
    ma.set_module_frame(&patch_id, &module_id, Some("f".into()))
        .await
        .unwrap();

    ma.remove_frame(&patch_id, "f").await.unwrap();
    let spec = ma.get_patch_spec(&patch_id).await.unwrap();
    assert_eq!(spec.frames.len(), 1);
    assert_eq!(spec.frames[0].id, "g");
    assert_eq!(spec.modules.len(), 2);
    assert_eq!(frame_of(&ma, &module_id).await, None);
    assert_eq!(frame_of(&ma, &other).await.as_deref(), Some("g"));

    assert!(matches!(
        ma.remove_frame(&patch_id, "f").await,
        Err(Error::FrameNotFound(id)) if id == "f"
    ));

    ma.quit();
}

#[tokio::test]
async fn patch_with_frames_that_cannot_be_kept_is_not_added() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let in_frame = |def_name: &str, frame: &str| ModuleSpec {
        id: "module".into(),
        def_name: def_name.into(),
        frame: Some(frame.into()),
        ..Default::default()
    };
    let add = |modules: Vec<ModuleSpec>, frames: Vec<FrameSpec>| {
        ma.add_patch(PatchSpec {
            modules,
            frames,
            ..Default::default()
        })
    };

    assert!(matches!(
        add(vec![in_frame(COUNTER_DEF, "missing")], vec![frame("f")]),
        Err(Error::FrameNotFound(id)) if id == "missing"
    ));
    assert!(matches!(
        add(vec![in_frame(EXTERNAL_IN_DEF, "f")], vec![frame("f")]),
        Err(Error::SharedModuleInFrame(def)) if def == EXTERNAL_IN_DEF
    ));
    assert!(matches!(
        add(vec![], vec![frame("f"), frame("f")]),
        Err(Error::FrameAlreadyExists(id)) if id == "f"
    ));
    assert!(matches!(
        add(vec![], vec![child("f", "missing")]),
        Err(Error::FrameNotFound(id)) if id == "missing"
    ));
    assert!(matches!(
        add(vec![], vec![child("f", "g"), child("g", "f")]),
        Err(Error::FrameCycle(id)) if id == "f"
    ));
    // "h" leads into the cycle without being part of it.
    assert!(matches!(
        add(vec![], vec![child("h", "f"), child("f", "g"), child("g", "f")]),
        Err(Error::FrameCycle(id)) if id == "f"
    ));
    assert!(matches!(
        add(vec![], vec![frame("f"), child("g", "f")]),
        Err(Error::NestedFrame(id)) if id == "g"
    ));
    assert!(ma.get_patch_infos().await.is_empty());

    // A type this build does not have cannot be told to be shared.
    add(vec![in_frame("unknown::Module", "f")], vec![frame("f")]).unwrap();

    ma.quit();
}

#[tokio::test]
async fn spec_updates_leave_frames_alone() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, module_id) = patch_with_frame(&ma).await;

    ma.update_module_spec(&module_id, &json!({ "frame": "f", "x": 240 }))
        .await
        .unwrap();
    let module = ma.get_module_spec(&module_id).await.unwrap();
    assert_eq!(module.frame, None);
    assert!(!module.extensions.contains_key("frame"));
    assert_eq!(module.extensions.get("x"), Some(&json!(240)));

    ma.update_patch_spec(
        &patch_id,
        &json!({ "frames": [], "viewport": { "zoom": 2 } }),
    )
    .await
    .unwrap();
    let spec = ma.get_patch_spec(&patch_id).await.unwrap();
    assert_eq!(spec.frames.len(), 1);
    assert!(!spec.extensions.contains_key("frames"));
    assert!(spec.extensions.contains_key("viewport"));

    ma.quit();
}

#[tokio::test]
async fn frame_edits_are_announced() {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    let (patch_id, module_id) = patch_with_frame(&ma).await;
    let mut rx = ma.subscribe();
    let mut events = |count: usize| -> Vec<ModularAgentEvent> {
        // Events are emitted before the call returns.
        let events = (0..count).map(|_| rx.try_recv().unwrap().event).collect();
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        events
    };
    let is_structure = |event: &ModularAgentEvent| matches!(event, ModularAgentEvent::PatchStructureChanged { patch_id: id } if *id == patch_id);
    let is_module = |event: &ModularAgentEvent| matches!(event, ModularAgentEvent::ModuleSpecUpdated(id) if *id == module_id);

    ma.add_frame(&patch_id, frame("g")).await.unwrap();
    assert!(is_structure(&events(1)[0]));

    ma.update_frame_spec(&patch_id, "g", &json!({ "key": "k" }))
        .await
        .unwrap();
    assert!(is_structure(&events(1)[0]));

    ma.set_module_frame(&patch_id, &module_id, Some("g".into()))
        .await
        .unwrap();
    let announced = events(2);
    assert!(is_module(&announced[0]) && is_structure(&announced[1]));

    ma.remove_frame(&patch_id, "g").await.unwrap();
    let announced = events(2);
    assert!(is_module(&announced[0]) && is_structure(&announced[1]));

    assert!(ma.add_frame(&patch_id, frame("f")).await.is_err());
    events(0);

    ma.quit();
}
