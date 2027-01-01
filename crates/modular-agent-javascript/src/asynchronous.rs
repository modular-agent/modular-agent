use std::cell::RefCell;
use std::collections::HashMap;
use std::future::pending;
use std::sync::Arc;

use futures_util::{StreamExt, stream::FuturesUnordered};
use modular_agent_core::{
    AsyncExecution, Error, ExecutionContext, Host, InterpreterPurpose, Result, ScriptCall, Value,
    async_trait,
};
use rquickjs::{
    CatchResultExt, Class, Context, Ctx, Exception, Function, JsLifetime, Promise,
    Value as JsValue, function::Func,
};

use crate::{
    Native, ValueAdapter, encode,
    program::{Bytecode, Instance, check, script_diagnostic},
};

// Nothing in a Request borrows the VM. Keep both ends of each JS promise
// inside the runtime and correlate out-of-order host responses by id.
struct Request {
    id: usize,
    operation: String,
    // None forwards the original input, including integral Number values.
    input: Option<Value>,
}

#[derive(JsLifetime)]
struct Reply<'js> {
    resolve: Function<'js>,
    reject: Function<'js>,
    // Capture the call site while the user's JS frame is still on the stack.
    error: Exception<'js>,
}

#[derive(Default, JsLifetime)]
struct Calls<'js> {
    next: usize,
    requests: Vec<Request>,
    replies: HashMap<usize, Reply<'js>>,
}

fn enqueue<'js>(
    ctx: Ctx<'js>,
    operation: String,
    input: Option<Class<'js, Native>>,
) -> rquickjs::Result<Promise<'js>> {
    let (promise, resolve, reject) = ctx.promise()?;
    let error = Exception::from_message(ctx.clone(), "")?;
    let calls = ctx
        .userdata::<RefCell<Calls>>()
        .ok_or(rquickjs::Error::Unknown)?;
    let mut calls = calls.borrow_mut();
    let id = calls.next;
    calls.next += 1;
    calls.replies.insert(
        id,
        Reply {
            resolve,
            reject,
            error,
        },
    );
    calls.requests.push(Request {
        id,
        operation,
        input: input.map(|raw| raw.borrow().value.clone()),
    });
    Ok(promise)
}

// FuturesUnordered can be dropped before polling all requests (for
// example, a synchronous reply wins Promise.race). Report the remaining
// requests without executing them. No host reference enters the VM.
struct Pending<'a> {
    host: &'a dyn Host,
    operation: String,
    input: Option<Value>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(input) = &self.input {
            self.host.skipped(&self.operation, input);
        }
    }
}

#[derive(Clone)]
enum Mode {
    ReturnValue,
    Control,
    Script {
        method: &'static str,
        port: Option<String>,
    },
}

impl Bytecode {
    fn step<'js>(
        &self,
        ctx: &Ctx<'js>,
        input: &Value,
        response: Option<(usize, Result<Value>)>,
        mode: &Mode,
    ) -> rquickjs::Result<Option<Value>> {
        if let Some((id, response)) = response {
            // Resolving can re-enter enqueue through a user-defined thenable.
            // Release the mutable borrow before calling any JS.
            let reply = ctx
                .userdata::<RefCell<Calls>>()
                .ok_or(rquickjs::Error::Unknown)?
                .borrow_mut()
                .replies
                .remove(&id)
                .ok_or(rquickjs::Error::Unknown)?;
            match response {
                Ok(value) => {
                    let f = self.functions(ctx)?;
                    let view: JsValue = f.adapter.view.call((encode(ctx, value)?,))?;
                    reply.resolve.call::<_, ()>((view,))?;
                }
                Err(error) => {
                    reply.error.as_object().set("message", error.to_string())?;
                    reply.reject.call::<_, ()>((reply.error,))?;
                }
            }
        } else {
            ctx.store_userdata(RefCell::new(Calls::default()))
                .map_err(|_| rquickjs::Error::Unknown)?;
            let promise: Promise = {
                let f = self.functions(ctx)?;
                let body = f.body.clone();
                let input = encode(ctx, input.clone())?;
                let request = Func::from(enqueue);
                match mode {
                    Mode::Script { method, port } => {
                        f.adapter
                            .start
                            .call((body, input, request, *method, port.as_deref()))?
                    }
                    _ => f.adapter.start.call((body, input, request))?,
                }
            };
            ctx.store_userdata(promise)
                .map_err(|_| rquickjs::Error::Unknown)?;
        }

        if let Err(error) = ctx.drain_jobs() {
            return Err(ctx.throw(error.into_value(ctx)?));
        }
        let result = ctx
            .userdata::<Promise>()
            .ok_or(rquickjs::Error::Unknown)?
            .result::<JsValue>();
        let Some(result) = result else {
            return Ok(None);
        };

        let output = self
            .functions(ctx)?
            .adapter
            .end
            .call((result?, matches!(mode, Mode::Script { .. })))?;
        ctx.remove_userdata::<Promise>()
            .map_err(|_| rquickjs::Error::Unknown)?;
        Ok(Some(ValueAdapter::output(output, input.clone())))
    }
}

async fn drive(
    code: &Bytecode,
    context: &Context,
    input: Value,
    host: &dyn Host,
    limits: &ExecutionContext,
    mode: Mode,
) -> Result<Value> {
    let mut calls = FuturesUnordered::new();
    // Signal external operations even if run is dropped while suspended.
    let _cancel = limits.cancel.clone().drop_guard();
    let deadline = async {
        match limits.deadline {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => pending().await,
        }
    };
    tokio::pin!(deadline);
    let mut response = None;
    loop {
        check(limits)?;
        let evaluate = move |context: &Context, code: &Bytecode, input: &Value, mode: &Mode| {
            context.with(|ctx| {
                let mut result = code
                    .step(&ctx, input, response, mode)
                    .catch(&ctx)
                    .map_err(|e| {
                        let diagnostic = match mode {
                            Mode::Script { .. } => script_diagnostic(e),
                            Mode::ReturnValue | Mode::Control => e.to_string(),
                        };
                        Error::Other(format!("JavaScript: {diagnostic}"))
                    });
                // Also drain unawaited requests on return or exception.
                let requests = ctx
                    .userdata::<RefCell<Calls>>()
                    .map(|calls| std::mem::take(&mut calls.borrow_mut().requests))
                    .unwrap_or_default();
                if matches!(result, Ok(Some(_))) && ctx.remove_userdata::<RefCell<Calls>>().is_err()
                {
                    result = Err(Error::Other("JavaScript: outstanding host borrow".into()));
                }
                (result, requests)
            })
        };
        // Leave the executor free to deliver outputs and process module
        // stops or MCP cancellations, even on a single-thread runtime.
        let (step, requests) = match &mode {
            Mode::Script { .. } | Mode::Control => {
                let mode = mode.clone();
                let (context, code, input) = (context.clone(), code.clone(), input.clone());
                tokio::task::spawn_blocking(move || evaluate(&context, &code, &input, &mode))
                    .await
                    .map_err(|e| Error::Other(e.to_string()))?
            }
            Mode::ReturnValue => evaluate(context, code, &input, &mode),
        };
        for request in requests {
            let mut pending = Pending {
                host,
                operation: request.operation,
                input: Some(request.input.unwrap_or_else(|| input.clone())),
            };
            calls.push(async move {
                check(limits)?;
                let argument = pending.input.take().expect("first poll");
                let result = host.call(&pending.operation, argument, limits).await;
                Ok::<_, Error>((request.id, result))
            });
        }
        // Report the interruption cause in preference to a JS exception.
        check(limits)?;
        if let Some(output) = step? {
            return Ok(output);
        }

        // No outstanding requests means an unresolved JS promise. Sleep until
        // stopped instead of polling the empty stream in a busy loop.
        response = tokio::select! {
            biased;
            _ = limits.cancel.cancelled() => return Err(Error::Cancelled),
            _ = &mut deadline => return Err(Error::Timeout("JavaScript".into())),
            Some(reply) = calls.next(), if !calls.is_empty() => Some(reply?),
        };
    }
}

impl Instance {
    async fn invoke(
        &mut self,
        input: Value,
        host: Arc<dyn Host>,
        limits: ExecutionContext,
        mode: Mode,
    ) -> Result<Value> {
        let invocation = ExecutionContext {
            cancel: limits.cancel.child_token(),
            deadline: limits.deadline,
        };
        let context = self.begin(&invocation)?;
        let output = drive(
            &self.code,
            &context,
            input,
            host.as_ref(),
            &invocation,
            mode,
        )
        .await?;
        self.commit(context, &limits)?;
        Ok(output)
    }
}

#[async_trait]
impl AsyncExecution for Instance {
    async fn run(
        &mut self,
        input: Value,
        host: Arc<dyn Host>,
        limits: ExecutionContext,
    ) -> Result<Value> {
        let mode = match self.code.purpose {
            InterpreterPurpose::Control => Mode::Control,
            _ => Mode::ReturnValue,
        };
        self.invoke(input, host, limits, mode).await
    }

    async fn run_script(
        &mut self,
        call: ScriptCall,
        host: Arc<dyn Host>,
        limits: ExecutionContext,
    ) -> Result<()> {
        let (method, port, input) = match call {
            ScriptCall::Start if !self.code.hooks.start => return Ok(()),
            ScriptCall::Stop if !self.code.hooks.stop => return Ok(()),
            ScriptCall::Start => ("start", None, Value::Unit),
            ScriptCall::Process { port, value } => ("process", Some(port), value),
            ScriptCall::Stop => ("stop", None, Value::Unit),
        };
        self.invoke(input, host, limits, Mode::Script { method, port })
            .await
            .map(drop)
    }
}
