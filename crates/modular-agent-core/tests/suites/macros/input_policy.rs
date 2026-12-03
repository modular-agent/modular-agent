use modular_agent_core::{
    AsModule, EdgePolicy, ModuleContext, ModuleData, ModuleSpec, PortPolicy, Result, Value,
    async_trait, modular_agent,
};

const PORT_LATEST: &str = "latest";

#[modular_agent(
    kind = "Test",
    title = "Input Policy Module",
    category = "Tests",
    inputs = [PORT_LATEST, "lossy", "plain"],
    input_policy(port = PORT_LATEST, policy = drop_old, capacity = 1),
    input_policy(port = "lossy", policy = drop_new)
)]
struct InputPolicyModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for InputPolicyModule {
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
fn input_policy_sets_the_port_default() {
    let def = InputPolicyModule::module_definition();
    assert_eq!(
        def.input_policies.get(PORT_LATEST),
        Some(&PortPolicy {
            policy: EdgePolicy::DropOld,
            capacity: Some(1),
        })
    );
    assert_eq!(
        def.input_policies.get("lossy"),
        Some(&PortPolicy {
            policy: EdgePolicy::DropNew,
            capacity: None,
        })
    );
    assert_eq!(def.input_policies.get("plain"), None);
    assert_eq!(
        serde_json::to_value(&def).unwrap()["input_policies"],
        serde_json::json!({
            "latest": { "policy": "drop_old", "capacity": 1 },
            "lossy": { "policy": "drop_new" },
        })
    );
}

#[modular_agent(kind = "Test", title = "No Input Policy Module", category = "Tests")]
struct NoInputPolicyModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for NoInputPolicyModule {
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
fn no_input_policy_is_left_out_of_the_definition() {
    let def = NoInputPolicyModule::module_definition();
    assert!(def.input_policies.is_empty());
    assert!(
        serde_json::to_value(&def)
            .unwrap()
            .get("input_policies")
            .is_none()
    );
}
