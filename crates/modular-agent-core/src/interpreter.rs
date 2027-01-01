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
    /// Asynchronous execution scoped to one control session.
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
    /// Return [`Execution::Expression`] for expressions and [`Execution::Async`]
    /// for scripts and control sessions.
    fn start(&self) -> Result<Execution>;
}

/// Owned runtime state. Keep the execution local to its stream, module or
/// session and discard it on cancellation.
pub enum Execution {
    /// For [`InterpreterPurpose::Expression`] only.
    Expression(Box<dyn ExpressionExecution>),
    /// For [`InterpreterPurpose::Script`] and [`InterpreterPurpose::Control`].
    Async(Box<dyn AsyncExecution>),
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

/// The current configuration for a module. Streams own their execution
/// and never consult this binding after opening.
pub struct ExpressionBinding {
    program: Result<Arc<dyn Program>>,
}

impl Default for ExpressionBinding {
    fn default() -> Self {
        Self {
            program: Err(Error::NoConfig),
        }
    }
}

impl ExpressionBinding {
    /// Replace the snapshot for future streams, including on validation
    /// failure. Existing streams keep their code and state.
    pub fn configure(&mut self, agent: &ModularAgent, config: &InterpreterConfig) -> Result<()> {
        self.program = agent.compile_program(config, InterpreterPurpose::Expression);
        self.program.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    /// Start a fresh evaluator for each opening, including single sends.
    /// The flow supplies cancellation only, never shared VM state.
    pub fn start_stream(&self, flow: &ModuleContext) -> Result<StreamExpression> {
        let program = self.program.as_ref().map_err(Clone::clone)?;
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

/// One call into a running Script module. The port belongs to the current
/// input, while the execution and its state belong to the module.
pub enum ScriptCall {
    Start,
    Process { port: String, value: Value },
    Stop,
}

/// A script module or control session. The host grants only this call's
/// capabilities. Do not retain the host or context after the call ends.
#[async_trait]
pub trait AsyncExecution: Send + 'static {
    async fn run(
        &mut self,
        input: Value,
        host: Arc<dyn Host>,
        context: ExecutionContext,
    ) -> Result<Value>;

    /// Run a module method. Only explicit host calls produce outputs.
    /// Adapters should skip exporting the return value and leave the module
    /// loop free to interrupt CPU-bound work by dropping this future.
    async fn run_script(
        &mut self,
        call: ScriptCall,
        host: Arc<dyn Host>,
        context: ExecutionContext,
    ) -> Result<()> {
        match call {
            ScriptCall::Process { value, .. } => self.run(value, host, context).await.map(drop),
            ScriptCall::Start | ScriptCall::Stop => Ok(()),
        }
    }
}

/// The application authorizes each requested operation. Inputs and results
/// use Core values. Release VM borrows and module locks before awaiting a call.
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
