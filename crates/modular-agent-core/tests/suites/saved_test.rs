extern crate modular_agent_core as ma;

use std::path::Path;
use std::sync::Arc;

use ma::test_utils::ProbeReceiver;
use ma::{
    DirSavedStore, ModularAgent, ModularAgentEvent, ModuleContext, ModuleStatus, PatchSpec,
    SavedInstance, Value,
};

use crate::common::modules::{
    PORT_COUNT, PORT_IN, PORT_OUT, SavedCounterModule, SavedThenStuckModule,
};
use crate::common::net::Net;

const ENTER_DEF: &str = "modular_agent_core::instance_module::EnterInstanceModule";
const EXIT_DEF: &str = "modular_agent_core::instance_module::ExitInstanceModule";
const SAVED_INSTANCES_DEF: &str = "modular_agent_core::instance_module::SavedInstancesModule";

const PATCH: &str = "Folder/Counters";

async fn setup() -> ModularAgent {
    let ma = ModularAgent::init().unwrap();
    ma.ready().await.unwrap();
    ma
}

async fn setup_with_dir(dir: &Path) -> ModularAgent {
    let ma = setup().await;
    ma.set_saved_store(Arc::new(DirSavedStore::new(dir)));
    ma
}

/// A patch as its file has it, so that every load gives the nodes the same
/// node ids:
///
/// ```text
/// source -> Enter Instance (key) -> counter -> Exit Instance -> probe
/// plain_source -> plain_counter -> plain_probe
/// ```
///
/// `counter` is copied for each instance; `plain_counter` is not.
struct Fixture {
    json: String,
    source: String,
    probe: String,
    counter: String,
    plain_source: String,
    plain_probe: String,
    plain_counter: String,
}

async fn fixture() -> Fixture {
    let ma = setup().await;
    let net = Net::new(&ma);

    let source = net.source().await;
    let enter = net
        .module(ENTER_DEF, &[("key", Value::string("key"))])
        .await;
    let counter = net.module(SavedCounterModule::DEF_NAME, &[]).await;
    let exit = net.module(EXIT_DEF, &[]).await;
    let probe = net.probe().await;
    net.connect((&source, PORT_OUT), (&enter, "value")).await;
    net.connect((&enter, "value"), (&counter, PORT_IN)).await;
    net.connect((&counter, PORT_COUNT), (&exit, "value")).await;
    net.connect((&exit, "value"), (&probe, "value")).await;

    let plain_source = net.source().await;
    let plain_counter = net.module(SavedCounterModule::DEF_NAME, &[]).await;
    let plain_probe = net.probe().await;
    net.connect((&plain_source, PORT_OUT), (&plain_counter, PORT_IN))
        .await;
    net.connect((&plain_counter, PORT_COUNT), (&plain_probe, "value"))
        .await;

    let spec = ma.get_patch_spec(&net.patch_id).await.unwrap();
    let node_id = |module_id: &str| {
        let module = spec.modules.iter().find(|m| m.id == module_id).unwrap();
        module.node_id.clone()
    };
    let fixture = Fixture {
        json: spec.to_json().unwrap(),
        source: node_id(&source),
        probe: node_id(&probe),
        counter: node_id(&counter),
        plain_source: node_id(&plain_source),
        plain_probe: node_id(&plain_probe),
        plain_counter: node_id(&plain_counter),
    };
    ma.quit();
    fixture
}

/// The fixture's patch, loaded and running.
struct Counters {
    net: Net,
    source: String,
    probe: ProbeReceiver,
    plain_source: String,
    plain_probe: ProbeReceiver,
    plain_counter: String,
}

impl Fixture {
    /// Loads the patch under `name` (without one for `None`) and starts it.
    async fn run(&self, ma: &ModularAgent, name: Option<&str>) -> Counters {
        let spec = PatchSpec::from_json(&self.json).unwrap();
        let patch_id = match name {
            Some(name) => ma.add_patch_with_name(spec, name.to_string()),
            None => ma.add_patch(spec),
        }
        .unwrap();
        let net = Net {
            ma: ma.clone(),
            patch_id,
        };
        let spec = ma.get_patch_spec(&net.patch_id).await.unwrap();
        let module_id = |node_id: &str| {
            let module = spec.modules.iter().find(|m| m.node_id == node_id).unwrap();
            module.id.clone()
        };
        net.start().await;
        Counters {
            source: module_id(&self.source),
            probe: net.probe_receiver(&module_id(&self.probe)).await,
            plain_source: module_id(&self.plain_source),
            plain_probe: net.probe_receiver(&module_id(&self.plain_probe)).await,
            plain_counter: module_id(&self.plain_counter),
            net,
        }
    }
}

impl Counters {
    /// Sends one value to the instance `key` names and returns what its
    /// counter says.
    async fn count(&self, key: &str) -> i64 {
        let value = Value::from_json(serde_json::json!({ "key": key })).unwrap();
        self.net.emit(&self.source, value).await;
        let (_, count) = self.probe.recv().await.unwrap();
        count.as_i64().unwrap()
    }

    /// Sends one value in `ctx`, which stays in the instance it is in.
    async fn count_in(&self, ctx: ModuleContext) -> i64 {
        self.net.emit_in(&self.source, ctx, Value::integer(0)).await;
        let (_, count) = self.probe.recv().await.unwrap();
        count.as_i64().unwrap()
    }

    /// Sends one value to the counter of the primary instance.
    async fn plain_count(&self) -> i64 {
        self.net.emit(&self.plain_source, Value::integer(0)).await;
        let (_, count) = self.plain_probe.recv().await.unwrap();
        count.as_i64().unwrap()
    }
}

#[tokio::test]
async fn an_instance_takes_up_its_values_after_the_patch_restarts() {
    let fixture = fixture().await;
    let ma = setup().await;
    let counters = fixture.run(&ma, Some(PATCH)).await;

    assert_eq!(counters.count("a").await, 1);
    assert_eq!(counters.count("a").await, 2);
    assert_eq!(counters.count("b").await, 1);
    assert_eq!(counters.plain_count().await, 1);

    // Stopping releases the instances, and their copies with them.
    counters.net.stop().await;
    assert!(
        ma.get_patch_instances(&counters.net.patch_id)
            .unwrap()
            .is_empty()
    );
    counters.net.start().await;

    assert_eq!(counters.count("a").await, 3);
    assert_eq!(counters.count("b").await, 2);
    assert_eq!(counters.count("c").await, 1);
    assert_eq!(counters.plain_count().await, 2);
    ma.quit();
}

#[tokio::test]
async fn values_in_a_directory_outlast_the_process() {
    let fixture = fixture().await;
    let dir = tempfile::tempdir().unwrap();

    let ma = setup_with_dir(dir.path()).await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.count("a").await, 1);
    assert_eq!(counters.count("a").await, 2);
    assert_eq!(counters.plain_count().await, 1);
    ma.quit();

    let ma = setup_with_dir(dir.path()).await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.count("a").await, 3);
    assert_eq!(counters.count("b").await, 1);
    assert_eq!(counters.plain_count().await, 2);
    ma.quit();
}

#[tokio::test]
async fn a_scoped_instance_and_an_unnamed_patch_save_nothing() {
    let fixture = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join("saved");
    let ma = setup_with_dir(&saved).await;

    let counters = fixture.run(&ma, Some(PATCH)).await;
    for _ in 0..2 {
        let scoped = ma
            .create_scoped_instance(&counters.net.patch_id)
            .await
            .unwrap();
        let ctx = scoped.enter(&ModuleContext::new());
        assert_eq!(counters.count_in(ctx.clone()).await, 1);
        assert_eq!(counters.count_in(ctx).await, 2);
    }
    counters.net.stop().await;

    let unnamed = fixture.run(&ma, None).await;
    assert_eq!(unnamed.count("a").await, 1);
    assert_eq!(unnamed.plain_count().await, 1);
    // Like any field, the value lasts as long as the module does.
    unnamed.net.stop().await;
    unnamed.net.start().await;
    assert_eq!(unnamed.count("a").await, 1);
    assert_eq!(unnamed.plain_count().await, 2);
    unnamed.net.stop().await;

    assert!(!saved.exists(), "nothing was to be written");
    ma.quit();
}

/// What Saved Instances emits for the fixture's patch as values come in.
async fn saved_instances_lists_keys(ma: ModularAgent) {
    let fixture = fixture().await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    let net = &counters.net;

    net.stop().await;
    let source = net.source().await;
    let lister = net.module(SAVED_INSTANCES_DEF, &[]).await;
    let probe = net.probe().await;
    net.connect((&source, PORT_OUT), (&lister, "unit")).await;
    net.connect((&lister, "keys"), (&probe, "value")).await;
    let probe = net.probe_receiver(&probe).await;
    net.start().await;

    let keys = async || {
        net.emit(&source, Value::unit()).await;
        let (_, keys) = probe.recv().await.unwrap();
        keys.to_json()
    };

    assert_eq!(keys().await, serde_json::json!([]));

    assert_eq!(counters.count("b").await, 1);
    assert_eq!(counters.count("a").await, 1);
    // The primary instance has a value and no key.
    assert_eq!(counters.plain_count().await, 1);
    assert_eq!(keys().await, serde_json::json!(["a", "b"]));

    // Saved, not running: the list is the same once the instances are gone.
    net.stop().await;
    net.start().await;
    assert_eq!(keys().await, serde_json::json!(["a", "b"]));

    // What a removed node left behind is not the patch's any more.
    let spec = ma.get_patch_spec(&net.patch_id).await.unwrap();
    let counter = spec
        .modules
        .iter()
        .find(|m| m.node_id == fixture.counter)
        .unwrap();
    ma.remove_module(&net.patch_id, &counter.id).await.unwrap();
    assert_eq!(keys().await, serde_json::json!([]));

    ma.quit();
}

#[tokio::test]
async fn saved_instances_lists_the_keys_with_saved_values() {
    saved_instances_lists_keys(setup().await).await;

    let dir = tempfile::tempdir().unwrap();
    saved_instances_lists_keys(setup_with_dir(dir.path()).await).await;
}

/// Two `ModularAgent`s on one directory stand in for two processes running
/// the same patch of one workspace.
#[tokio::test]
async fn processes_running_different_instances_each_keep_their_values() {
    let fixture = fixture().await;
    let dir = tempfile::tempdir().unwrap();

    let first = setup_with_dir(dir.path()).await;
    let second = setup_with_dir(dir.path()).await;
    let in_first = fixture.run(&first, Some(PATCH)).await;
    let in_second = fixture.run(&second, Some(PATCH)).await;
    assert_eq!(in_first.count("a").await, 1);
    assert_eq!(in_second.count("b").await, 1);
    assert_eq!(in_first.count("a").await, 2);
    assert_eq!(in_second.count("b").await, 2);
    assert_eq!(in_second.count("b").await, 3);
    first.quit();
    second.quit();

    let ma = setup_with_dir(dir.path()).await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.count("a").await, 3);
    assert_eq!(counters.count("b").await, 4);
    ma.quit();
}

#[tokio::test]
async fn an_unreadable_value_fails_the_start_until_it_is_cleared() {
    let fixture = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ma = setup_with_dir(dir.path()).await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.plain_count().await, 1);
    assert_eq!(counters.count("a").await, 1);
    counters.net.stop().await;

    // What a newer version of the module with another type for the field
    // would find.
    let file = dir
        .path()
        .join("Folder%2FCounters")
        .join(&fixture.plain_counter)
        .join("primary/count.json");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1");
    std::fs::write(&file, "\"one\"").unwrap();

    let mut events = ma.subscribe();
    counters.net.start().await;
    let module = ma.get_module(&counters.plain_counter).unwrap();
    assert_eq!(*module.lock().await.status(), ModuleStatus::Init);
    let address = format!(
        "patch \"{PATCH}\", node {}, primary instance, field \"count\"",
        fixture.plain_counter
    );
    let mut reported = false;
    while let Ok(envelope) = events.try_recv() {
        if let ModularAgentEvent::ModuleError(module_id, message) = envelope.event {
            assert_eq!(module_id, counters.plain_counter);
            assert!(message.contains(&address), "{message}");
            reported = true;
        }
    }
    assert!(reported, "the failed start must be reported");
    // The value was not replaced by the initial one.
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "\"one\"");
    // The rest of the patch runs.
    assert_eq!(counters.count("a").await, 2);

    counters.net.stop().await;
    ma.clear_saved(
        PATCH,
        Some(&fixture.plain_counter),
        Some(&SavedInstance::Primary),
    )
    .unwrap();
    counters.net.start().await;
    assert_eq!(counters.plain_count().await, 1);
    assert_eq!(counters.count("a").await, 3);
    ma.quit();
}

#[tokio::test]
async fn clearing_takes_effect_when_the_patch_starts_again() {
    let fixture = fixture().await;
    let ma = setup().await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.count("a").await, 1);
    assert_eq!(counters.count("b").await, 1);
    assert_eq!(counters.plain_count().await, 1);

    counters.net.stop().await;
    ma.clear_saved(
        PATCH,
        Some(&fixture.counter),
        Some(&SavedInstance::Key("a".into())),
    )
    .unwrap();
    counters.net.start().await;
    assert_eq!(counters.count("a").await, 1);
    assert_eq!(counters.count("b").await, 2);
    assert_eq!(counters.plain_count().await, 2);

    counters.net.stop().await;
    ma.clear_saved(PATCH, None, None).unwrap();
    counters.net.start().await;
    assert_eq!(counters.count("a").await, 1);
    assert_eq!(counters.count("b").await, 1);
    assert_eq!(counters.plain_count().await, 1);
    ma.quit();
}

#[tokio::test]
async fn values_follow_a_renamed_patch() {
    let fixture = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ma = setup_with_dir(dir.path()).await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.count("a").await, 1);
    assert_eq!(counters.plain_count().await, 1);

    // While it runs: the next value is written under the new name.
    ma.rename_patch(&counters.net.patch_id, "Renamed".to_string())
        .await
        .unwrap();
    assert_eq!(counters.count("a").await, 2);
    assert_eq!(counters.plain_count().await, 2);
    assert!(!dir.path().join("Folder%2FCounters").exists());
    ma.quit();

    let ma = setup_with_dir(dir.path()).await;
    let counters = fixture.run(&ma, Some("Renamed")).await;
    assert_eq!(counters.count("a").await, 3);
    assert_eq!(counters.plain_count().await, 3);
    ma.quit();
}

#[tokio::test]
async fn a_value_set_before_the_patch_had_a_name_is_saved_once_it_has_one() {
    let fixture = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let ma = setup_with_dir(dir.path()).await;
    let counters = fixture.run(&ma, None).await;
    assert_eq!(counters.plain_count().await, 1);
    assert_eq!(counters.plain_count().await, 2);

    ma.rename_patch(&counters.net.patch_id, PATCH.to_string())
        .await
        .unwrap();
    counters.net.stop().await;
    ma.quit();

    let ma = setup_with_dir(dir.path()).await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.plain_count().await, 3);
    ma.quit();
}

#[tokio::test]
async fn the_memory_store_forgets_a_removed_patch() {
    let fixture = fixture().await;
    let ma = setup().await;
    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.count("a").await, 1);
    assert_eq!(counters.plain_count().await, 1);
    ma.remove_patch(&counters.net.patch_id).await.unwrap();

    let counters = fixture.run(&ma, Some(PATCH)).await;
    assert_eq!(counters.count("a").await, 1);
    assert_eq!(counters.plain_count().await, 1);
    ma.quit();
}

/// A `process()` dropped by a stop is not followed by a write of its own,
/// but the stop is.
#[tokio::test]
async fn a_value_set_in_a_dropped_process_is_written_by_the_stop() {
    let dir = tempfile::tempdir().unwrap();
    let ma = setup_with_dir(dir.path()).await;
    let net = Net {
        ma: ma.clone(),
        patch_id: ma.new_patch_with_name("Stuck".to_string()).unwrap(),
    };
    let source = net.source().await;
    let stuck = net.module(SavedThenStuckModule::DEF_NAME, &[]).await;
    let probe = net.probe().await;
    net.chain(&source, &stuck, &probe).await;
    let node_id = ma.get_module_spec(&stuck).await.unwrap().node_id;
    let file = dir
        .path()
        .join("Stuck")
        .join(node_id)
        .join("primary/seen.json");
    net.start().await;
    let probe = net.probe_receiver(&probe).await;

    net.emit(&source, Value::integer(0)).await;
    let (_, value) = probe.recv().await.unwrap();
    assert_eq!(value, Value::string("set"));
    assert!(!file.exists());

    net.stop().await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "[\"value\"]");
    ma.quit();
}
