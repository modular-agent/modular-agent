use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use modular_agent_core::{
    AsyncExecution, Error, Execution, ExecutionContext, Host, Interpreter, InterpreterPurpose,
    Program, Result, Value, async_trait, value_array, value_object,
};
use modular_agent_javascript::JavaScriptInterpreter;
use tokio::sync::oneshot;

fn script(source: &str) -> Box<dyn AsyncExecution> {
    let program = JavaScriptInterpreter
        .compile(InterpreterPurpose::Script, source)
        .unwrap();
    start(&*program)
}

fn start(program: &dyn Program) -> Box<dyn AsyncExecution> {
    let Execution::Async(session) = program.start().unwrap() else {
        panic!("expected async execution")
    };
    session
}

fn deadline(ms: u64) -> ExecutionContext {
    ExecutionContext {
        deadline: Some(Instant::now() + Duration::from_millis(ms)),
        ..Default::default()
    }
}

fn tracked_input() -> (Value, Weak<String>) {
    let text = Arc::new("payload".to_owned());
    let weak = Arc::downgrade(&text);
    (
        Value::object(value_object! { "key" => Value::String(text) }),
        weak,
    )
}

struct Echo;

#[async_trait]
impl Host for Echo {
    async fn call(&self, operation: &str, input: Value, _: &ExecutionContext) -> Result<Value> {
        match (operation, input.get_str("port")) {
            ("output", Some("deny")) => Err(Error::Other("permission denied".into())),
            ("output", Some("echo")) | ("write_channel", _) => {
                Ok(input.get("value").unwrap().clone())
            }
            _ => panic!("unexpected operation {operation}"),
        }
    }
}

// An external service can outlive its caller. Delivering a late response must
// fail even if the same session has since been restarted.
struct Request {
    input: Value,
    limits: ExecutionContext,
    reply: oneshot::Sender<Value>,
}
struct Service(mpsc::Sender<Request>);

fn service() -> (Arc<Service>, mpsc::Receiver<Request>) {
    let (tx, rx) = mpsc::channel();
    (Arc::new(Service(tx)), rx)
}

#[async_trait]
impl Host for Service {
    async fn call(
        &self,
        operation: &str,
        input: Value,
        limits: &ExecutionContext,
    ) -> Result<Value> {
        assert_eq!(operation, "output");
        assert_eq!(input.get_str("port"), Some("wait"));
        let input = input.get("value").unwrap().clone();
        let (reply, rx) = oneshot::channel();
        self.0
            .send(Request {
                input,
                limits: limits.clone(),
                reply,
            })
            .unwrap();
        rx.await.map_err(|_| Error::Cancelled)
    }
}

#[tokio::test]
async fn programs_validate_source_and_isolate_state_and_grants() {
    for purpose in [InterpreterPurpose::Script, InterpreterPurpose::Control] {
        for source in [
            "await",
            "x); this.output('escape', null); (x",
            "x, async () => 42",
        ] {
            assert!(
                JavaScriptInterpreter.compile(purpose, source).is_err(),
                "{source}"
            );
        }
        let (header, send) = match purpose {
            InterpreterPurpose::Script => ("async process(port, x)", "this.output"),
            InterpreterPurpose::Control => ("", "ma.write_channel"),
            _ => unreachable!(),
        };
        let body = "
            if (typeof host !== 'undefined') throw Error('raw host exposed');
            globalThis.total ??= 0;
            if (globalThis.old) {
                try { await old('wait', x); return -1; }
                catch (e) { if (!e.message.includes('expired')) throw e; }
            }
            globalThis.old = send;
            return globalThis.total += await send('echo', await send('echo', x));";
        let source = format!("{header} {{ const send = {send}; {body} }}");
        let program = JavaScriptInterpreter.compile(purpose, &source).unwrap();
        let mut a = start(&*program);
        let mut b = start(&*program);
        for session in [&mut a, &mut b] {
            let host = Arc::new(Echo);
            let weak = Arc::downgrade(&host);
            let n = session
                .run(Value::integer(2), host, ExecutionContext::default())
                .await
                .unwrap();
            assert_eq!(n, Value::integer(2));
            assert!(weak.upgrade().is_none());
        }
        assert_eq!(
            a.run(
                Value::integer(1),
                Arc::new(Echo),
                ExecutionContext::default()
            )
            .await
            .unwrap(),
            Value::integer(3)
        );
    }
}

#[test]
fn script_requires_instance_methods_and_reserves_output() {
    for source in [
        "",
        "start() {}",
        "static process() {}",
        "get process() {}",
        "*process() {}",
        "process() {} process() {}",
        "process() {} output() {}",
        "process() {} static { throw Error('outside the method') }",
        "process() {} }); run(); (class { process() {}",
        "await ma.output('value', x)",
    ] {
        assert!(
            JavaScriptInterpreter
                .compile(InterpreterPurpose::Script, source)
                .is_err(),
            "{source}"
        );
    }
}

#[tokio::test]
async fn ma_is_control_only_and_expires_with_its_invocation() {
    let mut module = script("process() { return typeof ma; }");
    assert_eq!(
        module
            .run(Value::Unit, Arc::new(Echo), ExecutionContext::default())
            .await
            .unwrap(),
        Value::string("undefined"),
    );
    let program = JavaScriptInterpreter
        .compile(
            InterpreterPurpose::Control,
            r#"{
        if (typeof ma.output !== "undefined") throw Error("Script output exposed");
        if (!globalThis.saved) {
            globalThis.saved = ma;
            return typeof ma.create_patch;
        }
        try { await saved.list_patches(); }
        catch (e) { return e.message; }
        return "unexpected access";
    }"#,
        )
        .unwrap();
    let mut control = start(&*program);
    for expected in ["function", "Host call has expired"] {
        let result = control
            .run(Value::Unit, Arc::new(Echo), ExecutionContext::default())
            .await
            .unwrap();
        assert_eq!(result, Value::string(expected));
    }
}

#[tokio::test]
async fn host_arguments_results_and_update_preserve_shared_values() {
    let mut session = script(
        "async process(port, x) {
        const y = await this.output('echo', {data: x, key: x.key});
        return update(y.data, ['more'], await this.output('echo', y.key));
    }",
    );
    let (input, weak) = tracked_input();
    let output = session
        .run(input, Arc::new(Echo), ExecutionContext::default())
        .await
        .unwrap();
    for key in ["key", "more"] {
        assert!(
            matches!(output.get(key), Some(Value::String(s)) if weak.ptr_eq(&Arc::downgrade(s)))
        );
    }
    drop(output);
    assert!(weak.upgrade().is_none());

    let mut identity =
        script("async process(port, x) { await this.output('echo', null); return x; }");
    assert!(matches!(
        identity
            .run(
                Value::Number(1.0),
                Arc::new(Echo),
                ExecutionContext::default()
            )
            .await,
        Ok(Value::Number(1.0))
    ));
}

#[tokio::test]
async fn concurrent_requests_complete_out_of_order_without_blocking_other_sessions() {
    let mut a = script(
        "async process(port, x) { return Promise.all([this.output('wait', x), this.output('wait', x + 1)]); }",
    );
    let (host, requests) = service();
    let limits = deadline(5000);
    let mut future = a.run(Value::Number(1.5), host, limits.clone());
    assert!(future.as_mut().now_or_never().is_none());
    let first = requests.try_recv().unwrap();
    let second = requests.try_recv().unwrap();
    assert_eq!(first.limits.deadline, limits.deadline);
    assert!(matches!(first.input, Value::Number(1.5)));
    assert_eq!(second.input, Value::Number(2.5));
    let n = script("async process(port, x) { return await this.output('echo', x); }")
        .run(
            Value::integer(3),
            Arc::new(Echo),
            ExecutionContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(n, Value::integer(3));
    second.reply.send(Value::integer(20)).unwrap();
    assert!(future.as_mut().now_or_never().is_none());
    first.reply.send(Value::integer(10)).unwrap();
    assert_eq!(
        future.await.unwrap(),
        Value::array(value_array![Value::integer(10), Value::integer(20)])
    );
    assert!(first.limits.cancel.is_cancelled());
    assert!(!limits.cancel.is_cancelled());
}

#[tokio::test]
async fn successful_return_cancels_losing_requests() {
    let mut session = script(
        "async process(port, x) { return Promise.race([this.output('wait', 1), this.output('wait', 2)]); }",
    );
    let (host, requests) = service();
    let mut future = session.run(Value::Unit, host, deadline(5000));
    assert!(future.as_mut().now_or_never().is_none());
    let a = requests.try_recv().unwrap();
    let b = requests.try_recv().unwrap();
    a.reply.send(Value::integer(7)).unwrap();
    assert_eq!(future.await.unwrap(), Value::integer(7));
    assert!(b.limits.cancel.is_cancelled());
    assert!(b.reply.send(Value::Unit).is_err());
}

#[tokio::test]
async fn cancellation_and_dropped_futures_discard_the_vm_and_revoke_the_host() {
    for drop_future in [false, true] {
        let mut session = script(
            "async process(port, x) {
            if (!x) return typeof globalThis.saved;
            globalThis.saved = x;
            await this.output('wait', null);
            return this.output('must not start', x);
        }",
        );
        let (input, weak) = tracked_input();
        let limits = ExecutionContext::default();
        let (host, requests) = service();
        let weak_host = Arc::downgrade(&host);
        let mut future = session.run(input, host, limits.clone());
        assert!(future.as_mut().now_or_never().is_none());
        let call = requests.try_recv().unwrap();
        assert!(weak.upgrade().is_some());
        if drop_future {
            drop(future);
            assert!(!limits.cancel.is_cancelled());
        } else {
            limits.cancel.cancel();
            limits.cancel.cancel();
            assert!(matches!(future.await, Err(Error::Cancelled)));
        }
        assert!(call.limits.cancel.is_cancelled());
        assert!(weak.upgrade().is_none());
        assert!(weak_host.upgrade().is_none());
        assert_eq!(
            session
                .run(Value::Unit, Arc::new(Echo), ExecutionContext::default())
                .await
                .unwrap(),
            Value::string("undefined")
        );
        assert!(call.reply.send(Value::integer(42)).is_err());
    }
}

#[tokio::test]
async fn host_rejections_are_catchable_and_unhandled_failures_reset_state() {
    let mut session = script(
        "async process(port, x) {
        try { await this.output('deny', x); }
        catch (e) { return e.message.includes('permission denied'); }
    }",
    );
    assert_eq!(
        session
            .run(Value::Unit, Arc::new(Echo), ExecutionContext::default())
            .await
            .unwrap(),
        Value::boolean(true)
    );
    for (failure, reason) in [
        ("await this.output('deny', x)", "permission denied"),
        ("throw Error('broken')", "broken"),
        ("return () => 1", "Unsupported result"),
        ("await this.output('echo', undefined)", "Unsupported result"),
        ("x.key = 1", "read-only"),
    ] {
        let mut session = script(&format!(
            "async process(port, x) {{ if (!x) return typeof globalThis.saved;
            globalThis.saved = x; await Promise.resolve(); {failure}; }}"
        ));
        let (input, weak) = tracked_input();
        let err = session
            .run(input, Arc::new(Echo), ExecutionContext::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains(reason), "{failure}: {err}");
        assert!(weak.upgrade().is_none());
        assert_eq!(
            session
                .run(Value::Unit, Arc::new(Echo), ExecutionContext::default())
                .await
                .unwrap(),
            Value::string("undefined")
        );
    }
}

#[tokio::test]
async fn deadlines_cover_cpu_jobs_unresolved_promises_and_host_waits() {
    for source in [
        "async process() { for (;;) {} }",
        "async process(port, x) { await this.output('echo', x); for (;;) {} }",
        "async process() { for (;;) await 0; }",
        "async process() { return new Promise(() => {}); }",
    ] {
        let result = script(source)
            .run(Value::Unit, Arc::new(Echo), deadline(50))
            .await;
        assert!(
            matches!(result, Err(Error::Timeout(_))),
            "{source}: {result:?}"
        );
    }
    let (host, requests) = service();
    let result = script("async process(port, x) { return await this.output('wait', null); }")
        .run(Value::Unit, host, deadline(100))
        .await;
    assert!(matches!(result, Err(Error::Timeout(_))));
    let request = requests.try_recv().unwrap();
    assert!(request.limits.cancel.is_cancelled());
    assert!(request.reply.send(Value::Unit).is_err());
}

#[tokio::test]
async fn cancellation_interrupts_running_code_and_wakes_an_idle_promise() {
    let mut idle =
        script("async process(port, x) { globalThis.saved = x; return new Promise(() => {}); }");
    let limits = ExecutionContext::default();
    let (input, weak) = tracked_input();
    let mut future = idle.run(input, Arc::new(Echo), limits.clone());
    assert!(future.as_mut().now_or_never().is_none());
    limits.cancel.cancel();
    assert!(matches!(future.await, Err(Error::Cancelled)));
    assert!(weak.upgrade().is_none());

    let mut busy = script("async process(port, x) { globalThis.saved = x.key; for (;;) {} }");
    let limits = deadline(5000);
    let cancel = limits.cancel.clone();
    let (input, weak) = tracked_input();
    let worker = std::thread::spawn(move || {
        busy.run(input, Arc::new(Echo), limits)
            .now_or_never()
            .unwrap()
    });
    // Accessing x.key creates the second string reference in the JS view.
    let until = Instant::now() + Duration::from_secs(2);
    while weak.strong_count() < 2 {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    cancel.cancel();
    assert!(matches!(worker.join().unwrap(), Err(Error::Cancelled)));
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn stopped_invocations_never_start_operations_or_reuse_globals() {
    let mut session = script(
        "async process(port, x) {
        if (!x) return typeof globalThis.saved;
        globalThis.saved = x;
        return x.stop ? this.output('unexpected', x) : true;
    }",
    );
    for cancel in [true, false] {
        let (input, weak) = tracked_input();
        session
            .run(input, Arc::new(Echo), ExecutionContext::default())
            .await
            .unwrap();
        assert!(weak.upgrade().is_some());
        let limits = if cancel {
            ExecutionContext::default()
        } else {
            deadline(0)
        };
        if cancel {
            limits.cancel.cancel();
        }
        let result = session
            .run(
                Value::object(value_object! {"stop" => Value::boolean(true)}),
                Arc::new(Echo),
                limits,
            )
            .await;
        if cancel {
            assert!(matches!(result, Err(Error::Cancelled)));
        } else {
            assert!(matches!(result, Err(Error::Timeout(_))));
        }
        assert!(weak.upgrade().is_none());
        assert_eq!(
            session
                .run(Value::Unit, Arc::new(Echo), ExecutionContext::default())
                .await
                .unwrap(),
            Value::string("undefined")
        );
    }
}
