use std::cell::RefCell;
use std::collections::HashMap;
use std::future::pending;
use std::sync::Arc;

use futures_util::{StreamExt, stream::FuturesUnordered};
use modular_agent_core::{
    ControlExecution, Error, ExecutionContext, Host, Result, ScriptExecution, ScriptHost, Value,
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

// Only the promise transport is shared. The invocation determines whether
// the name denotes an output port or a control operation. No VM borrows escape.
struct Request {
    id: usize,
    name: String,
    // None forwards the original input, including integral Number values.
    value: Option<Value>,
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
    name: String,
    value: Option<Class<'js, Native>>,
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
        name,
        value: value.map(|raw| raw.borrow().value.clone()),
    });
    Ok(promise)
}

#[derive(Clone)]
enum ScriptMethod {
    Start,
    Process(String),
    Stop,
}

enum Invocation<'a> {
    Script(&'a dyn ScriptHost, ScriptMethod),
    Control(&'a dyn Host),
}

enum Pending<'a> {
    Output {
        host: &'a dyn ScriptHost,
        port: String,
        value: Value,
    },
    Control(PendingControl<'a>),
}

impl<'a> Invocation<'a> {
    fn pending(&self, request: Request, input: &Value) -> Pending<'a> {
        let value = request.value.unwrap_or_else(|| input.clone());
        match self {
            Self::Script(host, _) => Pending::Output {
                host: *host,
                port: request.name,
                value,
            },
            Self::Control(host) => Pending::Control(PendingControl {
                host: *host,
                operation: request.name,
                input: Some(value),
            }),
        }
    }
}

impl Pending<'_> {
    async fn run(self, limits: &ExecutionContext) -> Result<Value> {
        match self {
            Self::Output { host, port, value } => {
                host.output(&port, value, limits).await?;
                Ok(Value::Unit)
            }
            Self::Control(mut call) => {
                let input = call.input.take().expect("first poll");
                call.host.call(&call.operation, input, limits).await
            }
        }
    }
}

// FuturesUnordered can be dropped before polling all requests (for
// example, a synchronous reply wins Promise.race). Only Control reports
// unpolled operations. No host reference enters the VM.
struct PendingControl<'a> {
    host: &'a dyn Host,
    operation: String,
    input: Option<Value>,
}

impl Drop for PendingControl<'_> {
    fn drop(&mut self) {
        if let Some(input) = &self.input {
            self.host.skipped(&self.operation, input);
        }
    }
}

impl Bytecode {
    fn step<'js>(
        &self,
        ctx: &Ctx<'js>,
        input: &Value,
        response: Option<(usize, Result<Value>)>,
        method: Option<&ScriptMethod>,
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
                let start = &f.adapter.start;
                match method {
                    None => start.call((body, input, request))?,
                    Some(ScriptMethod::Start) => start.call((body, input, request, "start"))?,
                    Some(ScriptMethod::Process(port)) => {
                        start.call((body, input, request, "process", port.as_str()))?
                    }
                    Some(ScriptMethod::Stop) => start.call((body, input, request, "stop"))?,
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

        let discard = method.is_some();
        let output = self.functions(ctx)?.adapter.end.call((result?, discard))?;
        ctx.remove_userdata::<Promise>()
            .map_err(|_| rquickjs::Error::Unknown)?;
        Ok(Some(if discard {
            Value::Unit
        } else {
            ValueAdapter::output(output, input.clone())
        }))
    }

    fn step_with_requests(
        &self,
        context: &Context,
        input: &Value,
        response: Option<(usize, Result<Value>)>,
        method: Option<&ScriptMethod>,
    ) -> (Result<Option<Value>>, Vec<Request>) {
        context.with(|ctx| {
            let mut result = self
                .step(&ctx, input, response, method)
                .catch(&ctx)
                .map_err(|e| {
                    let diagnostic = match method {
                        None => e.to_string(),
                        Some(_) => script_diagnostic(e),
                    };
                    Error::Other(format!("JavaScript: {diagnostic}"))
                });
            // Also drain unawaited requests on return or exception.
            let requests = ctx
                .userdata::<RefCell<Calls>>()
                .map(|calls| std::mem::take(&mut calls.borrow_mut().requests))
                .unwrap_or_default();
            if matches!(result, Ok(Some(_))) && ctx.remove_userdata::<RefCell<Calls>>().is_err() {
                result = Err(Error::Other("JavaScript: outstanding host borrow".into()));
            }
            (result, requests)
        })
    }
}

async fn drive(
    code: &Bytecode,
    context: &Context,
    input: Value,
    invocation: Invocation<'_>,
    limits: &ExecutionContext,
) -> Result<Value> {
    let method = match &invocation {
        Invocation::Script(_, method) => Some(method),
        Invocation::Control(_) => None,
    };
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
        // Keep the executor free to deliver outputs and handle cancellation
        // even when JavaScript is CPU-bound on a single-thread runtime.
        let (step, requests) = {
            let (context, code, input, method) = (
                context.clone(),
                code.clone(),
                input.clone(),
                method.cloned(),
            );
            tokio::task::spawn_blocking(move || {
                code.step_with_requests(&context, &input, response, method.as_ref())
            })
            .await
            .map_err(|e| Error::Other(e.to_string()))?
        };
        for request in requests {
            let id = request.id;
            let pending = invocation.pending(request, &input);
            calls.push(async move {
                check(limits)?;
                Ok::<_, Error>((id, pending.run(limits).await))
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
        invocation: Invocation<'_>,
        limits: ExecutionContext,
    ) -> Result<Value> {
        let child = ExecutionContext {
            cancel: limits.cancel.child_token(),
            deadline: limits.deadline,
        };
        let context = self.begin(&child)?;
        let output = drive(&self.code, &context, input, invocation, &child).await?;
        self.commit(context, &limits)?;
        Ok(output)
    }
}

#[async_trait]
impl ControlExecution for Instance {
    async fn run(
        mut self: Box<Self>,
        input: Value,
        host: Arc<dyn Host>,
        limits: ExecutionContext,
    ) -> Result<Value> {
        self.invoke(input, Invocation::Control(host.as_ref()), limits)
            .await
    }
}

#[async_trait]
impl ScriptExecution for Instance {
    async fn start(&mut self, host: Arc<dyn ScriptHost>, limits: ExecutionContext) -> Result<()> {
        if !self.code.hooks.start {
            return Ok(());
        }
        self.invoke(
            Value::Unit,
            Invocation::Script(host.as_ref(), ScriptMethod::Start),
            limits,
        )
        .await
        .map(drop)
    }

    async fn process(
        &mut self,
        port: String,
        value: Value,
        host: Arc<dyn ScriptHost>,
        limits: ExecutionContext,
    ) -> Result<()> {
        self.invoke(
            value,
            Invocation::Script(host.as_ref(), ScriptMethod::Process(port)),
            limits,
        )
        .await
        .map(drop)
    }

    async fn stop(
        mut self: Box<Self>,
        host: Arc<dyn ScriptHost>,
        limits: ExecutionContext,
    ) -> Result<()> {
        if !self.code.hooks.stop {
            return Ok(());
        }
        self.invoke(
            Value::Unit,
            Invocation::Script(host.as_ref(), ScriptMethod::Stop),
            limits,
        )
        .await
        .map(drop)
    }
}
