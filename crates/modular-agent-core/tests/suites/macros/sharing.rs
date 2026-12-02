use modular_agent_core::{
    AsModule, ModuleContext, ModuleData, ModuleSpec, Result, Sharing, Value, async_trait,
    modular_agent,
};

// --- Module without a sharing flag ---

#[modular_agent(kind = "Test", title = "Per Instance Module", category = "Tests")]
struct PerInstanceModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for PerInstanceModule {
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
fn no_flag_is_per_instance() {
    let def = PerInstanceModule::module_definition();
    assert_eq!(def.sharing, Sharing::PerInstance);
    assert!(serde_json::to_value(&def).unwrap().get("sharing").is_none());
}

// --- Module with `shared` ---

#[modular_agent(kind = "Test", title = "Shared Module", category = "Tests", shared)]
struct SharedByDefaultModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SharedByDefaultModule {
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
fn shared_flag_sets_the_default() {
    let def = SharedByDefaultModule::module_definition();
    assert_eq!(def.sharing, Sharing::Shared);
    assert_eq!(
        serde_json::to_value(&def).unwrap()["sharing"],
        serde_json::json!("shared")
    );
}

// --- Module with `always_shared` ---

#[modular_agent(
    kind = "Test",
    title = "Always Shared Module",
    category = "Tests",
    always_shared
)]
struct AlwaysSharedModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for AlwaysSharedModule {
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
fn always_shared_flag_pins_the_type() {
    let def = AlwaysSharedModule::module_definition();
    assert_eq!(def.sharing, Sharing::AlwaysShared);
    assert_eq!(
        serde_json::to_value(&def).unwrap()["sharing"],
        serde_json::json!("always_shared")
    );
}
