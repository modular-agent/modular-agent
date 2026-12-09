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
fn no_flag_lets_the_type_into_a_frame() {
    let def = FollowsModule::module_definition();
    assert!(!def.shared);
    let json = serde_json::to_value(&def).unwrap();
    assert!(json.get("shared").is_none());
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
fn shared_flag_keeps_the_type_out_of_frames() {
    let def = SharedModule::module_definition();
    assert!(def.shared);
    assert_eq!(
        serde_json::to_value(&def).unwrap()["shared"],
        serde_json::json!(true)
    );
}
