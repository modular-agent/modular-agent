#![recursion_limit = "256"]
extern crate modular_agent_std;

use modular_agent_core::{test_utils::setup_modular_agent, *};
use std::time::Duration;

#[tokio::test]
async fn stateful_legacy_nodes_reject_streams_even_when_only_core_is_enabled() {
    let mut names = vec![
        "array::MapModule",
        "array::CollectModule",
        "array::CollectOkModule",
        "array::ZipToArrayModule",
        "data::ZipToObjectModule",
        "sequence::SyncModule",
        "time::IntervalTimerModule",
        "time::ScheduleTimerModule",
        "time::ThrottleTimeModule",
    ];
    if !cfg!(feature = "structured-execution") {
        names.push("time::DelayModule");
    }
    let ma = setup_modular_agent().await;
    let patch = ma.new_patch().unwrap();
    for name in names {
        let definition = ma
            .get_module_definition(&format!("modular_agent_std::{name}"))
            .unwrap();
        ma.add_module(patch.clone(), definition.to_spec())
            .await
            .unwrap();
    }
    ma.start_patch(&patch).await.unwrap();
    let spec = ma.get_patch_spec(&patch).await.unwrap();
    for module in spec.modules {
        let target = ma.get_module(&module.id).unwrap();
        let handle = ma
            .start_execution(&patch, ModuleContext::new(), move |scope| async move {
                target
                    .lock()
                    .await
                    .process_stream(
                        scope.context(),
                        "value".into(),
                        StreamInput {
                            stream_id: StreamId(1),
                            notification: StreamNotification::Item(Value::integer(1)),
                        },
                    )
                    .await
            })
            .await
            .unwrap();
        assert!(
            matches!(
                tokio::time::timeout(Duration::from_secs(5), handle.wait())
                    .await
                    .unwrap(),
                ExecutionOutcome::Failed(Error::ExecutionContract(_))
            ),
            "{}",
            module.def_name
        );
    }
    ma.shutdown(Duration::from_secs(5)).await.unwrap();
}
