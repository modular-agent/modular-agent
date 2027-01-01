//! A program belongs to a configuration. Its state belongs to one running module.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use modular_agent_core::{
    AsModule, Error, Execution, ExecutionContext, FnvIndexSet, InterpreterConfig,
    InterpreterPurpose, ModularAgent, ModuleConfigs, ModuleContext, ModuleData, ModuleOutput,
    ModuleSpec, ProgramBinding, Result, ScriptExecution, ScriptHost, Value, async_trait,
    modular_agent, value_array,
};

const VALUE: &str = "value";
const INPUTS: &str = "inputs";
const OUTPUTS: &str = "outputs";
const LANGUAGE: &str = "language";
const SOURCE: &str = "source";

/// Define process(port, value) and optionally start() and stop(). Keep state
/// on this across inputs and use await this.output(port, value) to emit values.
#[modular_agent(
    title = "Script",
    category = "Std/Script",
    inputs = [VALUE],
    outputs = [VALUE],
    string_config(name = LANGUAGE, default = "javascript", detail),
    text_config(name = SOURCE, default = r#"async process(port, value) {
    await this.output("value", value);
}"#),
    array_config(name = INPUTS, default = Value::array(value_array![Value::string(VALUE)]), detail),
    array_config(name = OUTPUTS, default = Value::array(value_array![Value::string(VALUE)]), detail),
)]
struct ScriptModule {
    data: ModuleData,
    binding: ProgramBinding,
    inputs: FnvIndexSet<String>,
    outputs: Arc<FnvIndexSet<String>>,
    // A module is Sync but its execution need only be Send. We own it
    // exclusively during process() and never hold a lock across an await.
    execution: Option<Mutex<Box<dyn ScriptExecution>>>,
}

fn ports(configs: &ModuleConfigs, key: &str) -> Result<FnvIndexSet<String>> {
    let mut names = FnvIndexSet::default();
    for value in configs.get_array(key)? {
        let Some(name) = value.as_str().filter(|name| !name.trim().is_empty()) else {
            return Err(Error::InvalidConfig(format!(
                "{key} requires non-empty port names"
            )));
        };
        if (key == OUTPUTS && name == "err")
            || (key == INPUTS && name.starts_with("config:"))
            || !names.insert(name.to_owned())
        {
            return Err(Error::InvalidConfig(format!(
                "Reserved or duplicate port in {key}: {name}"
            )));
        }
    }
    Ok(names)
}

impl ScriptModule {
    fn prepare(&mut self) -> Result<InterpreterConfig> {
        let data = &mut self.data;
        let configs = data.spec.configs.as_ref().ok_or(Error::NoConfig)?;
        let inputs = ports(configs, INPUTS)?;
        let outputs = ports(configs, OUTPUTS)?;
        let config = InterpreterConfig {
            language: configs.get_string(LANGUAGE)?,
            source: configs.get_string(SOURCE)?,
        };
        // Restore the patch's ports even if the source needs editing.
        data.spec.inputs = Some(inputs.iter().cloned().collect());
        data.spec.outputs = Some(outputs.iter().cloned().collect());
        self.inputs = inputs;
        self.outputs = Arc::new(outputs);
        Ok(config)
    }

    fn configure(&mut self) -> Result<()> {
        self.execution = None;
        let config = self.prepare();
        self.binding
            .configure(&self.data.ma, config.as_ref().map_err(Clone::clone))
    }

    fn host(&self, ctx: ModuleContext) -> Arc<dyn ScriptHost> {
        let data = &self.data;
        Arc::new(ModuleHost {
            ma: data.ma.clone(),
            id: data.id.clone(),
            ctx,
            outputs: self.outputs.clone(),
        })
    }

    async fn start_execution(
        &self,
        limits: ExecutionContext,
    ) -> Result<Mutex<Box<dyn ScriptExecution>>> {
        let Execution::Script(mut execution) = self.binding.program()?.start()? else {
            return Err(Error::Other("Expected a script execution".into()));
        };
        execution
            .start(self.host(ModuleContext::new()), limits)
            .await?;
        Ok(Mutex::new(execution))
    }
}

#[async_trait]
impl AsModule for ScriptModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let mut module = Self {
            data: ModuleData::new(ma, id, spec),
            binding: ProgramBinding::new(InterpreterPurpose::Script),
            inputs: Default::default(),
            outputs: Default::default(),
            execution: None,
        };
        // Broken patches must still open for editing.
        let _ = module.configure();
        Ok(module)
    }

    fn config_error(&self) -> Option<&Error> {
        self.binding.error()
    }

    fn configs_changed(&mut self) -> Result<()> {
        let result = self.configure();
        self.emit_module_spec_updated();
        result
    }

    async fn start(&mut self) -> Result<()> {
        if self.binding.error().is_none() {
            self.execution = Some(self.start_execution(ExecutionContext::default()).await?);
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        if let Some(execution) = self.execution.take() {
            // The module loop has already stopped. Bound cleanup even if the
            // hook never resolves or a downstream queue no longer drains.
            let limits = ExecutionContext {
                deadline: Some(Instant::now() + Duration::from_secs(1)),
                ..Default::default()
            };
            execution
                .into_inner()
                .unwrap()
                .stop(self.host(ModuleContext::new()), limits)
                .await?;
        }
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        self.binding.program()?;
        if !self.inputs.contains(&port) {
            return Err(Error::InvalidPin(port));
        }
        let limits = ExecutionContext::for_flow(&ctx);
        let host = self.host(ctx);
        // Only a completed input can hand state to the next one. Dropping
        // the process future during a send also drops the execution.
        let mut execution = match self.execution.take() {
            Some(execution) => execution,
            None => self.start_execution(limits.clone()).await?,
        };
        match execution
            .get_mut()
            .unwrap()
            .process(port, value, host, limits)
            .await
        {
            Ok(()) => self.execution = Some(execution),
            Err(Error::Cancelled) => (),
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

struct ModuleHost {
    ma: ModularAgent,
    id: String,
    ctx: ModuleContext,
    outputs: Arc<FnvIndexSet<String>>,
}

#[async_trait]
impl ScriptHost for ModuleHost {
    async fn output(&self, port: &str, value: Value, limits: &ExecutionContext) -> Result<()> {
        if limits.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if !self.outputs.contains(port) {
            return Err(Error::InvalidPin(port.to_owned()));
        }
        self.ma
            .send_module_out(self.id.clone(), self.ctx.clone(), port.to_owned(), value)
            .await
    }
}
