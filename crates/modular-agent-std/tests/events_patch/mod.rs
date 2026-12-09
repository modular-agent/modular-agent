use modular_agent_core::{test_utils::*, *};
use std::{collections::BTreeMap, time::Duration};

// Exercise the actual Desktop patch, including Input, Map, connections, Display
// and channel sinks. No calls to an event operator's process method.
#[tokio::test]
async fn events_values_patch_file() {
    let ma = setup_modular_agent().await;
    let patch = ma
        .add_patch(
            PatchSpec::from_json(include_str!(
                "../../../../examples/execution/.modular_agent/patches/events-values.json"
            ))
            .unwrap(),
        )
        .unwrap();
    let spec = ma.get_patch_spec(&patch).await.unwrap();
    for node in &spec.modules {
        assert!(ma.get_module(&node.id).is_some(), "{}", node.def_name);
    }
    let input = |node_id: &str| {
        spec.modules
            .iter()
            .find(|node| node.node_id == node_id)
            .unwrap()
            .id
            .clone()
    };
    let aux = input("aux");
    let burst = input("burst");
    let flush = input("flush");
    let names = [
        "debounce",
        "throttle",
        "sample",
        "distinct",
        "combine",
        "latest",
        "accumulate",
        "buffer",
    ];
    let channels: Vec<_> = names
        .iter()
        .map(|name| (ChannelKey::patch(&patch, *name), name.to_string()))
        .collect();
    let mut output = ma.subscribe_to_event(move |envelope| match envelope.event {
        ModularAgentEvent::ChannelUpdated { channel, value } => channels
            .iter()
            .find(|(key, _)| *key == channel)
            .map(|(_, name)| (name.clone(), serde_json::to_value(value).unwrap())),
        _ => None,
    });

    // Restart the same patch to check that timers and instance state reset.
    for round in 1..=2 {
        ma.start_patch(&patch).await.unwrap();
        ma.get_module(&aux)
            .unwrap()
            .lock()
            .await
            .set_config("object".into(), Value::integer(10))
            .unwrap();
        // The auxiliary input travels through independent asynchronous edges.
        tokio::time::sleep(Duration::from_millis(100)).await;
        ma.get_module(&burst)
            .unwrap()
            .lock()
            .await
            .set_config(
                "object".into(),
                Value::from_json(serde_json::json!([1, 1, 2])).unwrap(),
            )
            .unwrap();
        let mut actual: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..15 {
                let (name, value) = output.recv().await.unwrap();
                actual.entry(name).or_default().push(value);
            }
        })
        .await
        .expect("all eight operators should produce output");
        ma.get_module(&flush)
            .unwrap()
            .lock()
            .await
            .set_config("unit".into(), Value::unit())
            .unwrap();
        let (name, value) = tokio::time::timeout(Duration::from_secs(2), output.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(name, "buffer");
        actual.entry(name).or_default().push(value);
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::json!({
                "debounce": [2], "throttle": [1], "sample": [2],
                "distinct": [1, 2], "combine": [[1,10], [1,10], [2,10]],
                "latest": [[1,10], [1,10], [2,10]],
                "accumulate": [1,2,3], "buffer": [[1,1], [2]]
            }),
            "round {round}"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), output.recv())
                .await
                .is_err()
        );
        println!(
            "events-values round {round}: {}",
            serde_json::to_string(&actual).unwrap()
        );
        ma.stop_patch(&patch).await.unwrap();
    }
    ma.quit();
}
