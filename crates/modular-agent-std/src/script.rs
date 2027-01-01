//! A program belongs to a configuration. Its state belongs to one running module.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use modular_agent_core::{
    AsModule, AsyncExecution, Error, Execution, ExecutionContext, FnvIndexSet, Host,
    InterpreterConfig, InterpreterPurpose, ModularAgent, ModuleConfigs, ModuleContext, ModuleData,
    ModuleOutput, ModuleSpec, Program, Result, ScriptCall, Value, async_trait, modular_agent,
    value_array,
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
    script: Result<Script>,
    // A module is Sync but its execution need only be Send. We own it
    // exclusively during process() and never hold a lock across an await.
    execution: Option<Mutex<Box<dyn AsyncExecution>>>,
}

struct Script {
    program: Arc<dyn Program>,
    inputs: FnvIndexSet<String>,
    outputs: Arc<FnvIndexSet<String>>,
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

impl Script {
    fn configure(data: &mut ModuleData) -> Result<Self> {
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
        Ok(Self {
            program: data
                .ma
                .compile_program(&config, InterpreterPurpose::Script)?,
            inputs,
            outputs: Arc::new(outputs),
        })
    }

    fn host(&self, data: &ModuleData, ctx: ModuleContext) -> Arc<dyn Host> {
        Arc::new(ScriptHost {
            ma: data.ma.clone(),
            id: data.id.clone(),
            ctx,
            outputs: self.outputs.clone(),
        })
    }

    async fn start(
        &self,
        data: &ModuleData,
        limits: ExecutionContext,
    ) -> Result<Mutex<Box<dyn AsyncExecution>>> {
        let Execution::Async(mut execution) = self.program.start()? else {
            return Err(Error::Other("Expected an async script execution".into()));
        };
        execution
            .run_script(
                ScriptCall::Start,
                self.host(data, ModuleContext::new()),
                limits,
            )
            .await?;
        Ok(Mutex::new(execution))
    }
}

#[async_trait]
impl AsModule for ScriptModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let mut data = ModuleData::new(ma, id, spec);
        Ok(Self {
            script: Script::configure(&mut data),
            data,
            execution: None,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        self.execution = None;
        self.script = Script::configure(&mut self.data);
        self.emit_module_spec_updated();
        self.script.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    async fn start(&mut self) -> Result<()> {
        if let Ok(script) = &self.script {
            self.execution = Some(
                script
                    .start(&self.data, ExecutionContext::default())
                    .await?,
            );
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        if let (Ok(script), Some(mut execution)) = (&self.script, self.execution.take()) {
            // The module loop has already stopped. Bound cleanup even if the
            // hook never resolves or a downstream queue no longer drains.
            let limits = ExecutionContext {
                deadline: Some(Instant::now() + Duration::from_secs(1)),
                ..Default::default()
            };
            execution
                .get_mut()
                .unwrap()
                .run_script(
                    ScriptCall::Stop,
                    script.host(&self.data, ModuleContext::new()),
                    limits,
                )
                .await?;
        }
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        let script = self.script.as_ref().map_err(Clone::clone)?;
        if !script.inputs.contains(&port) {
            return Err(Error::InvalidPin(port));
        }
        let limits = ExecutionContext::for_flow(&ctx);
        let host = script.host(&self.data, ctx);
        // Only a completed input can hand state to the next one. Dropping
        // the process future during a send also drops the execution.
        let mut execution = match self.execution.take() {
            Some(execution) => execution,
            None => script.start(&self.data, limits.clone()).await?,
        };
        match execution
            .get_mut()
            .unwrap()
            .run_script(ScriptCall::Process { port, value }, host, limits)
            .await
        {
            Ok(()) => self.execution = Some(execution),
            Err(Error::Cancelled) => (),
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

struct ScriptHost {
    ma: ModularAgent,
    id: String,
    ctx: ModuleContext,
    outputs: Arc<FnvIndexSet<String>>,
}

#[async_trait]
impl Host for ScriptHost {
    async fn call(
        &self,
        operation: &str,
        input: Value,
        limits: &ExecutionContext,
    ) -> Result<Value> {
        if limits.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        match operation {
            "output" => {
                let port = input
                    .get_str("port")
                    .ok_or_else(|| Error::InvalidValue("output port".into()))?;
                if !self.outputs.contains(port) {
                    return Err(Error::InvalidPin(port.to_owned()));
                }
                let value = input
                    .get("value")
                    .cloned()
                    .ok_or_else(|| Error::InvalidValue("output value".into()))?;
                self.ma
                    .send_module_out(self.id.clone(), self.ctx.clone(), port.to_owned(), value)
                    .await?;
                Ok(Value::Unit)
            }
            _ => Err(Error::Other(format!(
                "Unknown Script operation: {operation}"
            ))),
        }
    }
}
