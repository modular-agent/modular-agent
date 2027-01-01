//! Exercise the saved example files, including their desktop input buttons.
use std::collections::HashMap;
use std::time::Duration;

use modular_agent_core::{
    ChannelKey, ModularAgent, ModularAgentEvent, ModuleConfigs, ModuleContext, PatchSpec,
    SequenceWriter, Value,
};
use modular_agent_javascript::JavaScriptInterpreter;
use modular_agent_std as _;
use serde_json::{Value as Json, json};
use tokio::sync::mpsc::UnboundedReceiver;

struct Patch {
    ma: ModularAgent,
    nodes: HashMap<String, String>,
    events: UnboundedReceiver<(String, Json)>,
}

// Under Tokio's paused clock the timer advances only when runnable work drains.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

impl Patch {
    async fn open(name: &str) -> Self {
        let path = format!(
            "{}/../../examples/streams/.modular_agent/patches/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let ma = ModularAgent::init().unwrap();
        JavaScriptInterpreter::register(&ma);
        let id = ma.open_patch_from_file(&path, None).await.unwrap();
        let spec = ma.get_patch_spec(&id).await.unwrap();
        let mut nodes = HashMap::new();
        for node in spec.modules {
            assert!(
                ma.get_module(&node.id).is_some(),
                "missing {}",
                node.def_name
            );
            nodes.insert(node.node_id, node.id);
        }
        let events = ma.subscribe_to_event(|e| match e.event {
            ModularAgentEvent::ChannelUpdated { channel, value } => {
                Some((channel.name, value.to_json()))
            }
            ModularAgentEvent::ModuleError(_, message) => Some(("error".into(), json!(message))),
            ModularAgentEvent::ModuleLog { message, .. } => Some(("log".into(), json!(message))),
            _ => None,
        });
        ma.start_patch(&id).await.unwrap();
        settle().await;
        Self { ma, nodes, events }
    }

    async fn press(&self, button: &str) {
        let mut configs = ModuleConfigs::new();
        configs.set("unit".into(), Value::unit());
        self.ma
            .set_module_configs(self.nodes[button].clone(), configs)
            .await
            .unwrap();
        settle().await;
    }

    async fn stream(&self, name: &str, ctx: &ModuleContext) -> SequenceWriter {
        self.ma
            .open_channel_sequence(&ChannelKey::global(name), ctx.clone())
            .await
            .unwrap()
    }

    async fn send(&self, name: &str, value: Json) {
        self.ma
            .write_channel(
                &ChannelKey::global(name),
                ModuleContext::new(),
                Value::from_json(value).unwrap(),
            )
            .await;
        settle().await;
    }

    fn drain(&mut self) -> HashMap<String, Vec<Json>> {
        let mut result: HashMap<String, Vec<Json>> = HashMap::new();
        while let Ok((channel, value)) = self.events.try_recv() {
            println!("{channel} → {value}");
            result.entry(channel).or_default().push(value);
        }
        result
    }

    fn output(&mut self) -> Vec<Json> {
        let mut results = self.drain();
        assert!(!results.contains_key("error"), "{results:?}");
        results.remove("output").unwrap_or_default()
    }

    async fn stop(self) {
        self.ma.shutdown(Duration::from_secs(5)).await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn boundaries() {
    let mut p = Patch::open("standard/boundaries").await;
    p.press("run-sample").await;
    let results = p.drain();
    assert_eq!(results["wrapped"], [json!([[1, 2]])]);
    assert_eq!(results["output"], [json!([1, 2])]);
    p.send("input", json!([])).await;
    p.send("single", json!([])).await;
    let results = p.drain();
    assert_eq!(results["output"], [json!([])]);
    assert_eq!(results["wrapped"], [json!([[]])]);

    // Two writers share one channel, wire and flow, even while both are open.
    let ctx = ModuleContext::new();
    let mut a = p.stream("single", &ctx).await;
    a.write(Value::integer(1)).await.unwrap();
    let mut b = p.stream("single", &ctx).await;
    b.write(Value::integer(10)).await.unwrap();
    a.write(Value::integer(2)).await.unwrap();
    a.finish().await.unwrap();
    b.write(Value::integer(20)).await.unwrap();
    b.finish().await.unwrap();
    settle().await;
    assert_eq!(p.drain()["wrapped"], [json!([1, 2]), json!([10, 20])]);
    p.stop().await;
}

#[test]
fn saved_patch_preserves_configs_node_ids_and_connections() {
    for original in [
        include_str!("../../../examples/streams/.modular_agent/patches/standard/distribute.json"),
        include_str!("../../../examples/streams/.modular_agent/patches/standard/map-filter.json"),
        include_str!("../../../examples/streams/.modular_agent/patches/standard/script.json"),
    ] {
        let saved = PatchSpec::from_json(original).unwrap().to_json().unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&saved).unwrap(),
            serde_json::from_str::<Json>(original).unwrap()
        );
        let reloaded = PatchSpec::from_json(&saved).unwrap();
        assert_eq!(reloaded.to_json().unwrap(), saved);
    }
}

#[tokio::test(start_paused = true)]
async fn map_filter() {
    let mut p = Patch::open("standard/map-filter").await;
    p.press("run-sample").await;
    assert_eq!(p.output(), [json!([4, 6])]);
    p.send("input", json!([1, 0])).await;
    assert_eq!(p.output(), [json!([])]);
    p.stop().await;
}

#[tokio::test(start_paused = true)]
async fn distribute() {
    let mut p = Patch::open("standard/distribute").await;
    p.press("run-sample").await;
    let outputs = p.output();
    assert_eq!(outputs.len(), 2);
    assert!(outputs.contains(&json!({"port0": ["A", "C"]})));
    assert!(outputs.contains(&json!({"port1": ["B"]})));
    p.stop().await;
}

#[tokio::test(start_paused = true)]
async fn joins() {
    let mut p = Patch::open("standard/joins").await;
    p.press("run-sample").await;
    let outputs = p.output();
    assert_eq!(outputs.len(), 3);
    assert!(outputs.contains(&json!({"zip": [[1,10],[2,20]]})));

    let ctx = ModuleContext::new();
    let mut left = p.stream("left", &ctx).await;
    let mut right = p.stream("right", &ctx).await;
    left.write(Value::integer(1)).await.unwrap();
    settle().await;
    right.write(Value::integer(10)).await.unwrap();
    settle().await;
    left.write(Value::integer(2)).await.unwrap();
    settle().await;
    right.write(Value::integer(20)).await.unwrap();
    right.finish().await.unwrap();
    settle().await;
    assert_eq!(p.output(), [json!({"zip": [[1,10],[2,20]]})]);
    left.write(Value::integer(3)).await.unwrap();
    left.finish().await.unwrap();
    settle().await;
    let outputs = p.output();
    assert_eq!(outputs.len(), 2);
    assert!(outputs.contains(&json!({"merge": [1,10,2,20,3]})));
    assert!(outputs.contains(&json!({"combinelatest": [[1,10],[2,10],[2,20],[3,20]]})));
    p.stop().await;
}

#[cfg(feature = "stream-examples")]
mod extra {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn map_error() {
        let mut p = Patch::open("extra/map-error").await;
        p.press("run-invalid").await;
        let results = p.drain();
        assert_eq!(results["error"], [json!("Invalid integer value")]);
        assert_eq!(results["log"], results["error"]);
        assert!(!results.contains_key("output"));
        p.press("run-valid").await;
        assert_eq!(p.output(), [json!([2, 4, 6])]);
        p.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn branches() {
        let mut p = Patch::open("extra/branches").await;
        p.press("run-sample").await;
        let outputs = p.output();
        assert_eq!(outputs.len(), 2);
        assert!(outputs.contains(&json!([1, 2])));
        assert!(outputs.contains(&json!([2, 4])));
        p.send("input", json!([1, 3, 5])).await;
        let outputs = p.output();
        assert!(outputs.contains(&json!([])));
        assert!(outputs.contains(&json!([1, 3])));
        p.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn match_by_key() {
        let mut p = Patch::open("extra/match").await;
        let a = json!(["A(x)", "Kyoto"]);
        let b = json!(["B(x)", "Sapporo"]);
        p.press("run-left").await;
        assert!(p.output().is_empty());
        p.press("run-right").await;
        assert_eq!(p.output(), [b.clone(), a.clone()]);
        p.press("run-right").await;
        assert!(p.output().is_empty());
        p.press("run-left").await;
        assert_eq!(p.output(), [a, b]);
        p.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn feedback() {
        let mut p = Patch::open("extra/feedback").await;
        p.press("run-normal").await;
        assert_eq!(p.output(), [json!([1, 2])]);
        p.press("run-one").await;
        assert_eq!(p.output(), [json!([-1]), json!([1])]);
        p.press("run-empty").await;
        assert_eq!(p.output(), [json!([-2]), json!([])]);
        p.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn agent() {
        let mut p = Patch::open("extra/agent").await;
        for from_button in [true, false] {
            let input = if from_button {
                p.press("run-ask").await;
                None
            } else {
                let mut stream = p.stream("input", &ModuleContext::new()).await;
                for (to, city) in [("A", "Kyoto"), ("B", "Sapporo")] {
                    let question = json!({"to": to, "messages": [{"question": city}]});
                    stream
                        .write(Value::from_json(question).unwrap())
                        .await
                        .unwrap();
                }
                settle().await;
                Some(stream)
            };
            let first = p.drain();
            assert_eq!(first["requests"].len(), 2);
            assert!(first["requests"].iter().all(|r| r["call"]["id"] == "x"));
            assert!(!first.contains_key("output"));
            p.press("run-finish-1").await;
            let b = p.drain();
            assert_eq!(b["output"], [json!({"to":"B","text":"Snow in Sapporo"})]);
            assert_eq!(b["log"], [json!("B → Snow in Sapporo")]);
            assert!(!b.contains_key("requests"));
            p.press("run-finish-0").await;
            let follow_up = p.drain();
            assert_eq!(follow_up["requests"][0]["call"]["id"], "y");
            assert!(!follow_up.contains_key("output"));
            p.press("run-finish-0").await;
            let a = p.drain();
            assert_eq!(
                a["output"],
                [json!({"to":"A","text":"Sunny in Kyoto, 20% chance of rain"})]
            );
            assert_eq!(a["history"][0]["messages"].as_array().unwrap().len(), 5);
            assert_eq!(a["log"], [json!("A → Sunny in Kyoto, 20% chance of rain")]);
            assert!(!a.contains_key("requests"));
            if let Some(stream) = input {
                stream.finish().await.unwrap();
                settle().await;
                assert!(p.drain().is_empty());
            }
        }
        p.stop().await;
    }
}
