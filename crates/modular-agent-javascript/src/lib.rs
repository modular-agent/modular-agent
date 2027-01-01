//! JavaScript expressions, asynchronous programs and lazy, read-only views of Core values.
//!
//! Register [`JavaScriptInterpreter`] as `javascript`. Keep one
//! [`ExpressionBinding`](modular_agent_core::ExpressionBinding) per module
//! instance. Each stream has independent state, even within one flow.
//! [`ValueAdapter`] is also usable with caller-owned contexts and functions.
//!
//! ```
//! use std::sync::Arc;
//! use modular_agent_core::{ExpressionBinding, InterpreterConfig, ModularAgent, ModuleContext, Value};
//! use modular_agent_javascript::JavaScriptInterpreter;
//!
//! let agent = ModularAgent::new();
//! agent.register_interpreter("javascript", Arc::new(JavaScriptInterpreter));
//! let mut binding = ExpressionBinding::default();
//! let mut config = InterpreterConfig {
//!     language: "javascript".into(),
//!     source: "globalThis.sum = (globalThis.sum ?? 0) + x".into(),
//! };
//! binding.configure(&agent, &config)?;
//! let flow = ModuleContext::new();
//! let mut first = binding.start_stream(&flow)?;
//! assert_eq!(first.evaluate(Value::integer(3), None)?, Value::integer(3));
//! config.source = "globalThis.sum = (globalThis.sum ?? 1) * x".into();
//! binding.configure(&agent, &config)?;
//! let mut next = binding.start_stream(&flow)?;
//! assert_eq!(next.evaluate(Value::integer(2), None)?, Value::integer(2));
//! assert_eq!(first.evaluate(Value::integer(1), None)?, Value::integer(4));
//! # Ok::<(), modular_agent_core::Error>(())
//! ```

mod asynchronous;
mod output;
mod program;

pub use program::JavaScriptInterpreter;

use modular_agent_core::Value;
use rquickjs::{
    Class, Ctx, Function, IntoJs, JsLifetime, Object, Result, Value as JsValue, class::Trace,
    function::Func,
};

const MAX_SAFE: i64 = (1 << 53) - 1;

/// A context-local bridge. No callbacks or reference tables are installed on
/// the global object. Saved input views remain usable within this adapter.
#[derive(JsLifetime)]
pub struct ValueAdapter<'js> {
    run: Function<'js>,
    start: Function<'js>,
    view: Function<'js>,
    end: Function<'js>,
}

impl<'js> ValueAdapter<'js> {
    pub fn new(ctx: &Ctx<'js>) -> Result<Self> {
        let factory: Function = ctx.eval(include_str!("view.js"))?;
        Self::from_factory(factory)
    }

    fn from_factory(factory: Function<'js>) -> Result<Self> {
        let bridge: Object = factory.call((
            Func::from(describe),
            Func::from(read),
            Func::from(has),
            Func::from(keys),
            Func::from(output::finish),
            Func::from(output::update),
        ))?;
        Ok(Self {
            run: bridge.get("run")?,
            start: bridge.get("start")?,
            view: bridge.get("view")?,
            end: bridge.get("end")?,
        })
    }

    /// Run a synchronous function in this adapter's context. Use
    /// `rquickjs::CatchResultExt` to retrieve JS exceptions, including
    /// conversion and path errors.
    pub fn call(&self, function: &Function<'js>, input: Value) -> Result<Value> {
        let raw = encode(self.run.ctx(), input.clone())?;
        let output: Option<Class<Native>> = self.run.call((function.clone(), raw))?;
        // The bridge signals direct identity separately so that even a
        // Number(1.0) or a shared root string keeps its original representation.
        Ok(Self::output(output, input))
    }

    fn output(output: Option<Class<Native>>, input: Value) -> Value {
        match output {
            None => input,
            Some(native) => native.borrow().value.clone(),
        }
    }
}

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct Native {
    #[qjs(skip_trace)]
    value: Value,
}

fn encode<'js>(ctx: &Ctx<'js>, value: Value) -> Result<JsValue<'js>> {
    #[cfg(test)]
    ENCODED.with(|count| count.set(count.get() + 1));
    Ok(match value {
        Value::Unit => JsValue::new_null(ctx.clone()),
        Value::Boolean(b) => JsValue::new_bool(ctx.clone(), b),
        Value::Integer(n) if !(-MAX_SAFE..=MAX_SAFE).contains(&n) => {
            JsValue::new_big_int(ctx.clone(), n)?
        }
        Value::Integer(n) => JsValue::new_number(ctx.clone(), n as f64),
        Value::Number(n) => JsValue::new_number(ctx.clone(), n),
        _ => Class::instance(ctx.clone(), Native { value })?.into_value(),
    })
}

#[cfg(test)]
thread_local! {
    static ENCODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;

// Only called for native handles. A string gets its primitive JS value,
// an array gets its length, and other views need no additional metadata.
fn describe<'js>(ctx: Ctx<'js>, raw: Class<'js, Native>) -> Result<JsValue<'js>> {
    match &raw.borrow().value {
        Value::String(s) => s.as_str().into_js(&ctx),
        Value::Array(a) => a.len().into_js(&ctx),
        _ => Ok(JsValue::new_null(ctx)),
    }
}

fn read<'js>(ctx: Ctx<'js>, raw: Class<'js, Native>, key: String) -> Result<JsValue<'js>> {
    match raw.borrow().value.get_prop(&key) {
        Some(value) => encode(&ctx, value),
        None => Ok(JsValue::new_undefined(ctx)),
    }
}

fn has(raw: Class<Native>, key: String) -> bool {
    raw.borrow().value.get_prop(&key).is_some()
}

fn keys(raw: Class<Native>) -> Vec<String> {
    match &raw.borrow().value {
        Value::Object(o) => o.keys().cloned().collect(),
        Value::Array(a) => (0..a.len())
            .map(|i| i.to_string())
            .chain(["length".into()])
            .collect(),
        Value::Image(_) => vec!["width".into(), "height".into()],
        _ => vec![],
    }
}
