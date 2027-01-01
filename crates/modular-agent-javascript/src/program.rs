use std::sync::Arc;
use std::time::{Duration, Instant};

use modular_agent_core::{
    Error, Execution, ExecutionContext, ExpressionExecution, Interpreter, InterpreterPurpose,
    ModularAgent, Program, Result, Value,
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{ClassElement, ExportDefaultDeclarationKind, Expression, Statement};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType};
use rquickjs::runtime::UserDataGuard;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, JsLifetime, Module, Runtime};

use crate::ValueAdapter;

/// Expression and Control take arrow function bodies. Script takes instance
/// methods, including `process(port, value)`, with a shared receiver.
pub struct JavaScriptInterpreter;

impl JavaScriptInterpreter {
    /// Install the built-in language under the name used in saved patches.
    pub fn register(agent: &ModularAgent) {
        agent.register_interpreter("javascript", Arc::new(Self));
    }
}

// A caller can supply its own absolute deadline. Unbounded synchronous code
// would otherwise prevent the module from processing any further inputs.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1);

// Parse the entire module that QuickJS will compile. Parsing just the first
// expression would miss trailing statements outside the generated function.
fn validate_wrapper(module: &str, name: &str, source: &str, start: usize) -> Result<Hooks, String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, module, SourceType::mjs())
        .with_options(ParseOptions {
            preserve_parens: false,
            ..Default::default()
        })
        .parse();
    // Report the editor's coordinates even when a parser error points at
    // the generated closing brace after an incomplete body.
    let location = |offset: usize| {
        let prefix = &source[..source.floor_char_boundary(offset.saturating_sub(start))];
        let line = prefix.matches('\n').count() + 1;
        let column = prefix
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count()
            + 1;
        format!("{name}:{line}:{column}")
    };
    if let Some(error) = parsed.errors.first() {
        let offset = error
            .labels
            .as_ref()
            .and_then(|labels| labels.first())
            .map_or(0, |label| label.offset());
        return Err(format!("{}: {error}", location(offset)));
    }
    if let [Statement::ExportDefaultDeclaration(export)] = parsed.program.body.as_slice()
        && let ExportDefaultDeclarationKind::ArrowFunctionExpression(arrow) = &export.declaration
    {
        if name != "script.js" {
            return Ok(Hooks::default());
        }
        if let Some(Expression::ClassExpression(class)) = arrow.get_expression() {
            return validate_methods(&class.body.body, location);
        }
    }
    Err(format!(
        "{name}:1:1: Expected one expression or a single function body in braces"
    ))
}

// Skip absent hooks without loading a VM or suspending the module loop.
#[derive(Clone, Copy, Default)]
pub(crate) struct Hooks {
    pub start: bool,
    pub stop: bool,
}

fn validate_methods(
    elements: &[ClassElement<'_>],
    location: impl Fn(usize) -> String,
) -> Result<Hooks, String> {
    let mut names = std::collections::HashSet::new();
    for element in elements {
        let at = || location(element.span().start as usize);
        let ClassElement::MethodDefinition(method) = element else {
            return Err(format!(
                "{}: Expected an instance method such as async process(port, value) {{ ... }}",
                at()
            ));
        };
        let name = method.key.static_name().unwrap_or_default();
        if !method.kind.is_method()
            || method.r#static
            || method.computed
            || method.value.generator
            || name.is_empty()
        {
            return Err(format!("{}: Expected an instance method", at()));
        }
        if name == "output" {
            return Err(format!("{}: this.output is provided by Script", at()));
        }
        if !names.insert(name.clone()) {
            return Err(format!("{}: Duplicate method {name}", at()));
        }
    }
    if !names.contains("process") {
        return Err("script.js:1:1: Expected a process(port, value) method".into());
    }
    Ok(Hooks {
        start: names.contains("start"),
        stop: names.contains("stop"),
    })
}

// Report the first user frame, excluding the adapter and the two lines
// generated before the user's source. Never rewrite the message.
pub(crate) fn script_diagnostic(error: CaughtError<'_>) -> String {
    if let CaughtError::Exception(exception) = &error
        && let Some(stack) = exception.stack()
        && let Some((line, column)) = stack.lines().find_map(|frame| {
            let (_, location) = frame.split_once("script.js:")?;
            let (line, rest) = location.split_once(':')?;
            let column = rest.split(|c: char| !c.is_ascii_digit()).next()?;
            Some((line.parse::<usize>().ok()?.checked_sub(2)?, column))
        })
    {
        let cause = exception.message().unwrap_or_else(|| error.to_string());
        return format!("script.js:{line}:{column}: {cause}");
    }
    // JavaScript also allows throwing a primitive, which has no stack.
    format!("script.js (entry at 1:1, no script frame): {error}")
}

impl Interpreter for JavaScriptInterpreter {
    fn supports(&self, purpose: InterpreterPurpose) -> bool {
        matches!(
            purpose,
            InterpreterPurpose::Expression
                | InterpreterPurpose::Script
                | InterpreterPurpose::Control
        )
    }

    fn compile(
        &self,
        purpose: InterpreterPurpose,
        source: &str,
    ) -> Result<Arc<dyn Program>, String> {
        Ok(Arc::new(Bytecode::compile(purpose, source)?))
    }
}

#[derive(Clone)]
pub(crate) struct Bytecode {
    pub(crate) purpose: InterpreterPurpose,
    pub(crate) hooks: Hooks,
    body: Arc<[u8]>,
    adapter: Arc<[u8]>,
    api: Option<Arc<[u8]>>,
}

impl Bytecode {
    pub(crate) fn compile(purpose: InterpreterPurpose, source: &str) -> Result<Self, String> {
        let (name, header, footer, api) = match purpose {
            InterpreterPurpose::Expression => (
                "expression.js",
                "export default (\n(x, update) =>\n",
                "\n);",
                None,
            ),
            InterpreterPurpose::Script => (
                "script.js",
                "export default update => (\nclass {\n",
                "\n});",
                Some(include_str!("script.js")),
            ),
            InterpreterPurpose::Control => (
                "control.js",
                "export default (\nasync (x, update, ma) =>\n",
                "\n);",
                Some(include_str!("ma-control.js")),
            ),
        };
        let module = format!("{header}{source}{footer}");
        let hooks = validate_wrapper(&module, name, source, header.len())?;
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        context.with(|ctx| {
            let compile = |name: &str, source: &str| {
                Module::declare(ctx.clone(), name, source)
                    .and_then(|module| module.write(Default::default()))
                    .catch(&ctx)
                    .map(Arc::<[u8]>::from)
                    .map_err(|e| {
                        if name == "script.js" {
                            script_diagnostic(e)
                        } else {
                            e.to_string()
                        }
                    })
            };
            // Only declare modules here. Neither the input nor any user code
            // is evaluated at configuration time.
            let body = compile(name, &module)?;
            let adapter = compile(
                "adapter.js",
                concat!("export default (\n", include_str!("view.js"), "\n);"),
            )?;
            let api = api.map(|source| compile("api.js", source)).transpose()?;
            Ok(Bytecode {
                purpose,
                hooks,
                body,
                adapter,
                api,
            })
        })
    }
}

impl Program for Bytecode {
    fn start(&self) -> Result<Execution> {
        let instance = Box::new(Instance {
            context: None,
            code: self.clone(),
        });
        Ok(match self.purpose {
            InterpreterPurpose::Expression => Execution::Expression(instance),
            InterpreterPurpose::Script => Execution::Script(instance),
            InterpreterPurpose::Control => Execution::Control(instance),
        })
    }
}

// The runtime owns these references and clears them before freeing the JS
// heap. No JS handles cross threads outside the context's lock.
#[derive(JsLifetime)]
pub(crate) struct Functions<'js> {
    pub adapter: ValueAdapter<'js>,
    pub body: Function<'js>,
}

fn load<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> rquickjs::Result<Function<'js>> {
    // SAFETY: both modules are private, immutable output of Module::write
    // in this binary. Each execution keeps the buffers alive past Context.
    let module = unsafe { Module::load(ctx.clone(), bytes) }?;
    let (module, ready) = module.eval()?;
    ready.result::<()>().ok_or(rquickjs::Error::WouldBlock)??;
    module.get("default")
}

impl Bytecode {
    // Load once per execution, under the invocation's interrupt handler.
    pub(crate) fn functions<'a, 'js>(
        &self,
        ctx: &'a Ctx<'js>,
    ) -> rquickjs::Result<UserDataGuard<'a, Functions<'js>>> {
        if let Some(functions) = ctx.userdata::<Functions>() {
            return Ok(functions);
        }
        let adapter = ValueAdapter::from_factory(load(ctx, &self.adapter)?)?;
        let body = load(ctx, &self.body)?;
        let body = match &self.api {
            Some(wrapper) => load(ctx, wrapper)?.call((body,))?,
            None => body,
        };
        ctx.store_userdata(Functions { adapter, body })
            .map_err(|_| rquickjs::Error::Unknown)?;
        ctx.userdata().ok_or(rquickjs::Error::Unknown)
    }
}

pub(crate) struct Instance {
    // Drop the context and its runtime before the bytecode they use.
    // Empty streams never allocate a VM.
    pub context: Option<Context>,
    pub code: Bytecode,
}

pub(crate) fn check(limits: &ExecutionContext) -> Result<()> {
    if limits.cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else if limits.deadline.is_some_and(|d| Instant::now() >= d) {
        Err(Error::Timeout("JavaScript".into()))
    } else {
        Ok(())
    }
}

impl Instance {
    // Take ownership before checking limits. Errors and dropped futures
    // destroy the entire VM, including any globals retaining native inputs.
    pub(crate) fn begin(&mut self, limits: &ExecutionContext) -> Result<Context> {
        let previous = self.context.take();
        check(limits)?;
        let context = match previous {
            Some(context) => context,
            None => Runtime::new()
                .and_then(|runtime| Context::full(&runtime))
                .map_err(|e| Error::Other(e.to_string()))?,
        };
        let interrupt = limits.clone();
        context
            .runtime()
            .set_interrupt_handler(Some(Box::new(move || {
                interrupt.cancel.is_cancelled()
                    || interrupt.deadline.is_some_and(|d| Instant::now() >= d)
            })));
        Ok(context)
    }

    pub(crate) fn commit(&mut self, context: Context, limits: &ExecutionContext) -> Result<()> {
        context.runtime().set_interrupt_handler(None);
        check(limits)?;
        if context.runtime().is_job_pending() {
            return Err(Error::Other(
                "JavaScript queued unexpected asynchronous work".into(),
            ));
        }
        self.context = Some(context);
        Ok(())
    }
}

impl ExpressionExecution for Instance {
    fn evaluate(&mut self, input: Value, limits: &ExecutionContext) -> Result<Value> {
        let mut limits = limits.clone();
        limits
            .deadline
            .get_or_insert_with(|| Instant::now() + DEFAULT_TIMEOUT);
        let context = self.begin(&limits)?;
        let result = context.with(|ctx| {
            self.code
                .functions(&ctx)
                .and_then(|f| f.adapter.call(&f.body, input))
                .catch(&ctx)
                .map_err(|e| Error::Other(format!("JavaScript: {e}")))
        });
        // Prefer the cause of the interruption to QuickJS's generic exception.
        check(&limits)?;
        let output = result?;
        self.commit(context, &limits)?;
        Ok(output)
    }
}
