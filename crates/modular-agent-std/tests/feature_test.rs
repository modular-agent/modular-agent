extern crate modular_agent_std;

use modular_agent_core::ModularAgent;
#[cfg(not(feature = "structured-execution"))]
use modular_agent_core::PatchSpec;

#[test]
fn registration_matches_the_standard_library_feature() {
    let ma = ModularAgent::init().unwrap();
    for name in [
        "execution::RunModule",
        "execution::ForEachModule",
        "execution::SubflowReturnModule",
        "execution::CollectModule",
        "events::DebounceModule",
        "events::ThrottleModule",
        "events::SampleModule",
        "events::DistinctUntilChangedModule",
        "events::CombineLatestModule",
        "events::WithLatestModule",
        "events::AccumulateModule",
        "events::BufferModule",
    ] {
        assert_eq!(
            ma.get_module_definition(&format!("modular_agent_std::{name}"))
                .is_some(),
            cfg!(feature = "structured-execution"),
            "{name}",
        );
    }
    for name in [
        "array::MapModule",
        "array::CollectModule",
        "array::CollectOkModule",
        "array::ZipToArrayModule",
        "data::ZipToObjectModule",
        "sequence::SyncModule",
        "time::DelayModule",
        "time::ThrottleTimeModule",
    ] {
        assert!(
            ma.get_module_definition(&format!("modular_agent_std::{name}"))
                .is_some()
        );
    }
    assert_eq!(
        ma.get_module_definition("modular_agent_std::array::CollectModule")
            .unwrap()
            .title
            .as_deref(),
        Some(if cfg!(feature = "structured-execution") {
            "Legacy Collect"
        } else {
            "Collect"
        })
    );
}

#[tokio::test]
#[cfg(not(feature = "structured-execution"))]
async fn new_patch_is_not_silently_converted_when_disabled() {
    let ma = modular_agent_core::test_utils::setup_modular_agent().await;
    let spec = PatchSpec::from_json(include_str!(
        "../../../examples/execution/.modular_agent/patches/for-each.json"
    ))
    .unwrap();
    let patch = ma.add_patch(spec).unwrap();
    let saved = ma.get_patch_spec(&patch).await.unwrap();
    let unavailable = saved
        .modules
        .iter()
        .filter(|module| {
            module
                .def_name
                .starts_with("modular_agent_std::execution::")
        })
        .collect::<Vec<_>>();
    assert!(!unavailable.is_empty());
    for module in unavailable {
        assert!(ma.get_module(&module.id).is_none());
        assert!(matches!(
            ma.start_module(&module.id).await,
            Err(modular_agent_core::Error::ModuleNotFound(_))
        ));
    }
    ma.shutdown(std::time::Duration::from_secs(5))
        .await
        .unwrap();
}
