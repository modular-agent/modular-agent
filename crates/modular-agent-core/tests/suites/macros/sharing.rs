use modular_agent_core::{
    AsModule, ModuleContext, ModuleData, ModuleSpec, Result, Value, async_trait, modular_agent,
};

// --- Module without a sharing flag ---

#[modular_agent(kind = "Test", title = "Follows Module", category = "Tests")]
struct FollowsModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for FollowsModule {
    fn new(ma: modular_agent_core::ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, _ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        Ok(())
    }
}

#[test]
fn no_flag_leaves_the_side_to_the_connections() {
    let def = FollowsModule::module_definition();
    assert!(!def.shared);
    let json = serde_json::to_value(&def).unwrap();
    assert!(json.get("shared").is_none());
    assert!(json.get("instance_inputs").is_none());
    assert!(json.get("instance_outputs").is_none());
}

// --- Module with `shared` ---

#[modular_agent(kind = "Test", title = "Shared Module", category = "Tests", shared)]
struct SharedModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SharedModule {
    fn new(ma: modular_agent_core::ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, _ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        Ok(())
    }
}

#[test]
fn shared_flag_puts_the_type_on_the_shared_side() {
    let def = SharedModule::module_definition();
    assert!(def.shared);
    assert!(def.instance_inputs.is_empty());
    assert!(def.instance_outputs.is_empty());
    assert_eq!(
        serde_json::to_value(&def).unwrap()["shared"],
        serde_json::json!(true)
    );
}

// --- Shared module with ports on the instance side ---

const PORT_BACK: &str = "back";

#[modular_agent(
    kind = "Test",
    title = "Boundary Module",
    category = "Tests",
    shared,
    inputs = ["in"],
    outputs = ["out", "done"],
    instance_inputs = [PORT_BACK],
    instance_outputs = ["out"],
)]
struct BoundaryModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for BoundaryModule {
    fn new(ma: modular_agent_core::ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, _ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        Ok(())
    }
}

#[test]
fn instance_ports_are_listed_by_direction() {
    let def = BoundaryModule::module_definition();
    assert!(def.shared);
    assert_eq!(def.instance_inputs, ["back"]);
    assert_eq!(def.instance_outputs, ["out"]);
    // An instance-side port is a port without being named among the inputs
    // or outputs, after the ones named there. One named in both keeps its
    // place.
    assert_eq!(def.inputs.as_deref().unwrap(), ["in", "back"]);
    assert_eq!(def.outputs.as_deref().unwrap(), ["out", "done"]);
    let json = serde_json::to_value(&def).unwrap();
    assert_eq!(json["instance_inputs"], serde_json::json!(["back"]));
    assert_eq!(json["instance_outputs"], serde_json::json!(["out"]));
}
