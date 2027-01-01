//! Applications register language factories on an agent. Modules validate source
//! when configured, then start independent executions from the shared program.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{CancellationToken, Error, FnvIndexMap, ModularAgent, ModuleContext, Result, Value};

pub(crate) type Interpreters = FnvIndexMap<String, Arc<dyn Interpreter>>;

/// The only interpreter data stored in a patch. The consuming module chooses
/// the purpose and supplies any host capabilities separately.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterpreterConfig {
    pub language: String,
    pub source: String,
}

/// Selects the validation rules, execution lifetime and available operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterpreterPurpose {
    /// Synchronous evaluation, sharing state only within a single stream.
    Expression,
    /// Stateful asynchronous execution for the lifetime of a module.
    Script,
    /// Asynchronous execution scoped to a single control call.
    Control,
}

/// A language factory supplied by the application. Never store per-call
/// inputs, host capabilities or runtime-specific handles in the registry.
pub trait Interpreter: Send + Sync + 'static {
    /// Whether this factory can compile and run programs for this purpose.
    fn supports(&self, purpose: InterpreterPurpose) -> bool;

    /// Validate the source for this purpose and return a shareable program
    /// or a diagnostic for the module configuration. Modules should use
    /// [`ModularAgent::compile_program`] to check support before compilation.
    fn compile(
        &self,
        purpose: InterpreterPurpose,
        source: &str,
    ) -> Result<Arc<dyn Program>, String>;
}

/// A snapshot of validated source and any shareable compilation artifacts.
/// Runtime-specific functions stay inside the execution.
pub trait Program: Send + Sync + 'static {
    /// Create fresh, independent state for one stream, module or session.
    /// Return the variant matching the purpose used at compilation.
    fn start(&self) -> Result<Execution>;
}

/// Owned runtime state. Keep the execution local to its stream, module or
/// session and discard it on cancellation.
pub enum Execution {
    /// For [`InterpreterPurpose::Expression`] only.
    Expression(Box<dyn ExpressionExecution>),
    /// For [`InterpreterPurpose::Script`] only.
    Script(Box<dyn ScriptExecution>),
    /// For [`InterpreterPurpose::Control`] only.
    Control(Box<dyn ControlExecution>),
}

/// Call-specific limits. Adapters must observe them during evaluation and
/// propagate them to host operations, including while suspended.
#[derive(Clone, Debug, Default)]
pub struct ExecutionContext {
    /// Cancellation of this invocation, including pending host operations.
    pub cancel: CancellationToken,
    /// Absolute deadline, if imposed by the caller.
    pub deadline: Option<Instant>,
}

impl ExecutionContext {
    /// Inherit flow cancellation while the caller holds the module context.
    /// Module stop independently drops the in-flight process future.
    pub fn for_flow(flow: &ModuleContext) -> Self {
        Self {
            cancel: flow.execution_cancel().as_ref().clone(),
            deadline: None,
        }
    }
}

/// One stream's evaluator. User state can persist across calls. No host
/// operations are available. Discard the execution after an error.
pub trait ExpressionExecution: Send + 'static {
    fn evaluate(&mut self, input: Value, context: &ExecutionContext) -> Result<Value>;
}

/// Compilation snapshot shared by expression and script modules. Even a
/// failed edit replaces the previous program. Executions already started
/// own their state independently.
pub struct ProgramBinding {
    purpose: InterpreterPurpose,
    program: Result<Arc<dyn Program>>,
}

impl ProgramBinding {
    pub fn new(purpose: InterpreterPurpose) -> Self {
        Self {
            purpose,
            program: Err(Error::NoConfig),
        }
    }

    /// Retain preparation errors (e.g. invalid ports) just like compiler errors.
    pub fn configure(
        &mut self,
        agent: &ModularAgent,
        config: Result<&InterpreterConfig>,
    ) -> Result<()> {
        self.program = config.and_then(|config| agent.compile_program(config, self.purpose));
        self.program().map(|_| ())
    }

    pub fn error(&self) -> Option<&Error> {
        self.program.as_ref().err()
    }

    pub fn program(&self) -> Result<&dyn Program> {
        self.program.as_deref().map_err(Clone::clone)
    }
}

/// The current configuration for future expression streams.
pub struct ExpressionBinding(ProgramBinding);

impl Default for ExpressionBinding {
    fn default() -> Self {
        Self(ProgramBinding::new(InterpreterPurpose::Expression))
    }
}

impl ExpressionBinding {
    pub fn configure(&mut self, agent: &ModularAgent, config: &InterpreterConfig) -> Result<()> {
        self.0.configure(agent, Ok(config))
    }

    pub fn error(&self) -> Option<&Error> {
        self.0.error()
    }

    /// Start a fresh evaluator for each opening, including single sends.
    /// The flow supplies cancellation only, never shared VM state.
    pub fn start_stream(&self, flow: &ModuleContext) -> Result<StreamExpression> {
        let program = self.0.program()?;
        let Execution::Expression(evaluator) = program.start()? else {
            return Err(Error::Other("Expected an expression execution".into()));
        };
        Ok(StreamExpression {
            evaluator,
            cancel: flow.execution_cancel(),
        })
    }
}

/// Owned by one stream receiver. Dropping it releases the stream's VM.
pub struct StreamExpression {
    evaluator: Box<dyn ExpressionExecution>,
    cancel: Arc<CancellationToken>,
}

impl StreamExpression {
    /// Evaluate synchronously before awaiting delivery of the result.
    pub fn evaluate(&mut self, input: Value, deadline: Option<Instant>) -> Result<Value> {
        let context = ExecutionContext {
            cancel: self.cancel.as_ref().clone(),
            deadline,
        };
        self.evaluator.evaluate(input, &context)
    }
}

/// State for one running module. Call start once, process inputs in order,
/// then stop. Discard the execution on failure or cancellation. Each call
/// receives its own host and limits, which must not be retained.
#[async_trait]
pub trait ScriptExecution: Send + 'static {
    /// Initialize the module before its first input, even if no inputs arrive.
    async fn start(&mut self, host: Arc<dyn ScriptHost>, context: ExecutionContext) -> Result<()>;

    /// Handle one named input. Only [`ScriptHost::output`] produces output.
    async fn process(
        &mut self,
        port: String,
        value: Value,
        host: Arc<dyn ScriptHost>,
        context: ExecutionContext,
    ) -> Result<()>;

    /// Finish the module and release its state. A cancelled execution may
    /// be dropped without this call.
    async fn stop(
        self: Box<Self>,
        host: Arc<dyn ScriptHost>,
        context: ExecutionContext,
    ) -> Result<()>;
}

/// The only way a script can emit a value. The module validates the output
/// port and delivers the value in the current flow.
#[async_trait]
pub trait ScriptHost: Send + Sync + 'static {
    async fn output(&self, port: &str, value: Value, context: &ExecutionContext) -> Result<()>;
}

/// A single control invocation. The host grants operations only for this
/// call. Release VM borrows and module locks before awaiting an operation.
#[async_trait]
pub trait ControlExecution: Send + 'static {
    async fn run(
        self: Box<Self>,
        input: Value,
        host: Arc<dyn Host>,
        context: ExecutionContext,
    ) -> Result<Value>;
}

/// The application authorizes each requested control operation. Inputs and
/// results use Core values.
#[async_trait]
pub trait Host: Send + Sync + 'static {
    /// A submitted request was discarded before its call future was polled.
    /// For reporting only. Never perform the operation here.
    fn skipped(&self, _operation: &str, _input: &Value) {}

    async fn call(
        &self,
        operation: &str,
        input: Value,
        context: &ExecutionContext,
    ) -> Result<Value>;
}

impl ModularAgent {
    /// Register or replace a language for this agent and its clones. Existing
    /// programs and executions keep their original implementation.
    pub fn register_interpreter(
        &self,
        language: impl Into<String>,
        interpreter: Arc<dyn Interpreter>,
    ) {
        let language = language.into();
        // Drop the previous factory outside the lock, just like other adapter code.
        let previous = self.interpreters.lock().insert(language, interpreter);
        drop(previous);
    }

    /// Resolve an exact language name for the requested purpose. Agents start
    /// with an empty registry and never fall back to another language.
    pub fn get_interpreter(
        &self,
        language: &str,
        purpose: InterpreterPurpose,
    ) -> Result<Arc<dyn Interpreter>> {
        let interpreter = self.interpreters.lock().get(language).cloned();
        let interpreter = interpreter
            .ok_or_else(|| Error::InvalidConfig(format!("Unregistered interpreter: {language}")))?;
        if !interpreter.supports(purpose) {
            return Err(Error::InvalidConfig(format!(
                "Interpreter {language} does not support {purpose:?}"
            )));
        }
        Ok(interpreter)
    }

    /// Resolve and validate a module's interpreter configuration. A successful
    /// result can be shared by all streams opened with this configuration.
    pub fn compile_program(
        &self,
        config: &InterpreterConfig,
        purpose: InterpreterPurpose,
    ) -> Result<Arc<dyn Program>> {
        let language = &config.language;
        self.get_interpreter(language, purpose)?
            .compile(purpose, &config.source)
            .map_err(|message| Error::InvalidConfig(format!("{language} {purpose:?}: {message}")))
    }
}
