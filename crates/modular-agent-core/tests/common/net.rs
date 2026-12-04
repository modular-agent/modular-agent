//! Helpers for building small patches in delivery tests.

use modular_agent_core::test_utils::{ProbeReceiver, TestProbeModule, probe_receiver};
use modular_agent_core::{ConnectionSpec, EdgePolicy, ModularAgent, ModuleContext, Value};

use super::modules::{PORT_IN, PORT_OUT, SlowForwardModule};

#[derive(Clone)]
pub struct Net {
    pub ma: ModularAgent,
    pub patch_id: String,
}

impl Net {
    pub fn new(ma: &ModularAgent) -> Self {
        Self {
            ma: ma.clone(),
            patch_id: ma.new_patch().unwrap(),
        }
    }

    pub async fn module(&self, def_name: &str, configs: &[(&str, Value)]) -> String {
        self.module_with(def_name, configs, None).await
    }

    /// A module set to be shared by every instance of the patch.
    pub async fn shared(&self, def_name: &str, configs: &[(&str, Value)]) -> String {
        self.module_with(def_name, configs, Some(true)).await
    }

    async fn module_with(
        &self,
        def_name: &str,
        configs: &[(&str, Value)],
        shared: Option<bool>,
    ) -> String {
        let mut spec = self.ma.new_module_spec(def_name).unwrap();
        spec.shared = shared;
        let mut module_configs = spec.configs.take().unwrap_or_default();
        for (key, value) in configs {
            module_configs.set(key.to_string(), value.clone());
        }
        spec.configs = Some(module_configs);
        self.ma
            .add_module(self.patch_id.clone(), spec)
            .await
            .unwrap()
    }

    /// A module nothing feeds: tests emit from it with [`Net::emit`], the
    /// way a module's own task would.
    pub async fn source(&self) -> String {
        self.module(SlowForwardModule::DEF_NAME, &[]).await
    }

    pub async fn probe(&self) -> String {
        self.module(TestProbeModule::DEF_NAME, &[]).await
    }

    pub async fn probe_receiver(&self, probe_id: &str) -> ProbeReceiver {
        probe_receiver(&self.ma, probe_id).await.unwrap()
    }

    pub async fn connect(&self, source: (&str, &str), target: (&str, &str)) {
        self.connect_with(source, target, None, None).await;
    }

    pub async fn connect_with(
        &self,
        source: (&str, &str),
        target: (&str, &str),
        policy: Option<EdgePolicy>,
        capacity: Option<usize>,
    ) {
        self.ma
            .add_connection(
                &self.patch_id,
                ConnectionSpec {
                    source: source.0.to_string(),
                    source_handle: source.1.to_string(),
                    target: target.0.to_string(),
                    target_handle: target.1.to_string(),
                    policy,
                    capacity,
                },
            )
            .await
            .unwrap();
    }

    /// source -> module -> probe, on the conventional `out` / `in` ports.
    pub async fn chain(&self, source: &str, module: &str, probe: &str) {
        self.connect((source, PORT_OUT), (module, PORT_IN)).await;
        self.connect((module, PORT_OUT), (probe, "value")).await;
    }

    pub async fn start(&self) {
        self.ma.start_patch(&self.patch_id).await.unwrap();
    }

    pub async fn stop(&self) {
        self.ma.stop_patch(&self.patch_id).await.unwrap();
    }

    /// Emits `value` from `source`'s `out` port in a new flow.
    pub async fn emit(&self, source: &str, value: Value) {
        self.emit_in(source, ModuleContext::new(), value).await;
    }

    pub async fn emit_in(&self, source: &str, ctx: ModuleContext, value: Value) {
        self.ma
            .send_module_out(source.to_string(), ctx, PORT_OUT.to_string(), value)
            .await
            .unwrap();
    }
}
