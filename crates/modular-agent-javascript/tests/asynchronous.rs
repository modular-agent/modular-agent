use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use modular_agent_core::{
    ControlExecution, Error, Execution, ExecutionContext, Host, Interpreter, InterpreterPurpose,
    Program, Result, ScriptExecution, ScriptHost, Value, async_trait, value_array, value_object,
};
use modular_agent_javascript::JavaScriptInterpreter;
use tokio::sync::{mpsc, oneshot};

async fn start_script(
    program: &dyn Program,
    host: Arc<dyn ScriptHost>,
) -> Box<dyn ScriptExecution> {
    let Execution::Script(mut module) = program.start().unwrap() else {
        panic!("expected script")
    };
    module
        .start(host, ExecutionContext::default())
        .await
        .unwrap();
    module
}

async fn script(source: &str) -> Box<dyn ScriptExecution> {
    let program = JavaScriptInterpreter
        .compile(InterpreterPurpose::Script, source)
        .unwrap();
    start_script(&*program, Arc::new(Outputs::default())).await
}

fn start_control(program: &dyn Program) -> Box<dyn ControlExecution> {
    let Execution::Control(call) = program.start().unwrap() else {
        panic!("expected control")
    };
    call
}

fn control(source: &str) -> Box<dyn ControlExecution> {
    let program = JavaScriptInterpreter
        .compile(InterpreterPurpose::Control, source)
        .unwrap();
    start_control(&*program)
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

#[derive(Default)]
struct Outputs(Mutex<Vec<(String, Value)>>);

#[async_trait]
impl ScriptHost for Outputs {
    async fn output(&self, port: &str, value: Value, _: &ExecutionContext) -> Result<()> {
        if port == "deny" {
            return Err(Error::Other("permission denied".into()));
        }
        self.0.lock().unwrap().push((port.into(), value));
        Ok(())
    }
}

struct Echo;

#[async_trait]
impl Host for Echo {
    async fn call(&self, operation: &str, input: Value, _: &ExecutionContext) -> Result<Value> {
        assert_eq!(operation, "get_external_outputs");
        Ok(input)
    }
}

// An external service can outlive its caller. Delivering a late response must
// fail even if the module has since been restarted.
struct Request {
    input: Value,
    limits: ExecutionContext,
    reply: oneshot::Sender<Value>,
}
struct Service(mpsc::UnboundedSender<Request>);

fn service() -> (Arc<Service>, mpsc::UnboundedReceiver<Request>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Arc::new(Service(tx)), rx)
}

// Drive the invocation until the host is actually waiting for a reply.
async fn request<T: std::fmt::Debug>(
    requests: &mut mpsc::UnboundedReceiver<Request>,
    future: impl Future<Output = Result<T>>,
) -> Request {
    tokio::select! {
        result = future => panic!("unexpected completion: {result:?}"),
        call = requests.recv() => call.unwrap(),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("host call timed out"),
    }
}

#[async_trait]
impl ScriptHost for Service {
    async fn output(&self, port: &str, value: Value, limits: &ExecutionContext) -> Result<()> {
        assert_eq!(port, "wait");
        self.wait(value, limits).await.map(drop)
    }
}

#[async_trait]
impl Host for Service {
    async fn call(
        &self,
        operation: &str,
        input: Value,
        limits: &ExecutionContext,
    ) -> Result<Value> {
        assert_eq!(operation, "get_external_outputs");
        self.wait(input, limits).await
    }
}

impl Service {
    async fn wait(&self, input: Value, limits: &ExecutionContext) -> Result<Value> {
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

#[test]
fn programs_validate_source() {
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
    }
}

#[tokio::test]
async fn scripts_isolate_module_state_and_revoke_each_output_grant() {
    let program = JavaScriptInterpreter.compile(InterpreterPurpose::Script, "
        start() { this.total = 0; this.old = this.output; }
        async process(port, x) {
            if (typeof ma !== 'undefined' || typeof host !== 'undefined') throw Error('host exposed');
            try { await this.old('expired', x); throw Error('unexpected access'); }
            catch (e) { if (!e.message.includes('expired')) throw e; }
            this.old = this.output;
            await this.output(port, this.total += x);
            return () => 1;
        }
        async stop() { await this.output('stopped', this.total); }
    ").unwrap();
    let host = Arc::new(Outputs::default());
    let mut a = start_script(&*program, host.clone()).await;
    let mut b = start_script(&*program, host.clone()).await;
    for (session, port) in [(&mut a, "left"), (&mut b, "right")] {
        session
            .process(
                port.into(),
                Value::integer(2),
                host.clone(),
                ExecutionContext::default(),
            )
            .await
            .unwrap();
    }
    a.process(
        "next".into(),
        Value::integer(1),
        host.clone(),
        ExecutionContext::default(),
    )
    .await
    .unwrap();
    assert_eq!(Arc::strong_count(&host), 1);
    a.stop(host.clone(), ExecutionContext::default())
        .await
        .unwrap();
    b.stop(host.clone(), ExecutionContext::default())
        .await
        .unwrap();
    assert_eq!(
        *host.0.lock().unwrap(),
        [
            ("left".into(), Value::integer(2)),
            ("right".into(), Value::integer(2)),
            ("next".into(), Value::integer(3)),
            ("stopped".into(), Value::integer(3)),
            ("stopped".into(), Value::integer(2)),
        ]
    );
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
async fn control_calls_isolate_globals_and_release_the_host() {
    let program = JavaScriptInterpreter.compile(InterpreterPurpose::Control, r#"{
        if (typeof ma.output !== "undefined" || typeof host !== "undefined") throw Error("host exposed");
        if (globalThis.saved) throw Error("previous invocation leaked");
        globalThis.saved = ma;
        return await ma.get_external_outputs({method: typeof ma.create_patch, value: x});
    }"#).unwrap();
    for n in [1, 2] {
        let host = Arc::new(Echo);
        let weak = Arc::downgrade(&host);
        let result = start_control(&*program)
            .run(Value::integer(n), host, ExecutionContext::default())
            .await
            .unwrap();
        assert_eq!(result.get_str("method"), Some("function"));
        assert_eq!(result.get("value"), Some(&Value::integer(n)));
        assert!(weak.upgrade().is_none());
    }
}

#[tokio::test]
async fn host_arguments_results_and_update_preserve_shared_values() {
    let session = control(
        "{
        const y = await ma.get_external_outputs({data: x, key: x.key});
        return update(y.data, ['more'], await ma.get_external_outputs(y.key));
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

    let identity = control("{ await ma.get_external_outputs(); return x; }");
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
    let a = control(
        "Promise.all([
            ma.get_external_outputs(x),
            ma.get_external_outputs(x + 1).then(y => ma.get_external_outputs(y))
        ])",
    );
    let (host, mut requests) = service();
    let limits = deadline(5000);
    let mut future = a.run(Value::Number(1.5), host, limits.clone());
    let first = request(&mut requests, &mut future).await;
    let second = request(&mut requests, &mut future).await;
    assert_eq!(first.limits.deadline, limits.deadline);
    assert!(matches!(first.input, Value::Number(1.5)));
    assert_eq!(second.input, Value::Number(2.5));
    let n = control("ma.get_external_outputs(x)")
        .run(
            Value::integer(3),
            Arc::new(Echo),
            ExecutionContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(n, Value::integer(3));
    second.reply.send(Value::integer(20)).unwrap();
    // Wait for the continuation to prove that the second promise resolved first.
    let followup = request(&mut requests, &mut future).await;
    assert_eq!(followup.input, Value::integer(20));
    followup.reply.send(followup.input).unwrap();
    first.reply.send(Value::integer(10)).unwrap();
    assert_eq!(
        future.await.unwrap(),
        Value::array(value_array![Value::integer(10), Value::integer(20)])
    );
    assert!(first.limits.cancel.is_cancelled());
    assert!(!limits.cancel.is_cancelled());
}

#[tokio::test]
async fn control_reports_unawaited_operations_without_starting_them() {
    #[derive(Default)]
    struct Skipped(Mutex<Vec<(String, Value)>>);

    #[async_trait]
    impl Host for Skipped {
        fn skipped(&self, operation: &str, input: &Value) {
            self.0
                .lock()
                .unwrap()
                .push((operation.into(), input.clone()));
        }

        async fn call(&self, _: &str, _: Value, _: &ExecutionContext) -> Result<Value> {
            panic!("operation started after the control body returned")
        }
    }

    let host = Arc::new(Skipped::default());
    control("{ ma.get_external_outputs(x); return null; }")
        .run(
            Value::Number(1.0),
            host.clone(),
            ExecutionContext::default(),
        )
        .await
        .unwrap();
    assert!(matches!(
        host.0.lock().unwrap().as_slice(),
        [(operation, Value::Number(1.0))] if operation == "get_external_outputs"
    ));
}

#[tokio::test]
async fn successful_return_cancels_losing_requests() {
    let session = control("Promise.race([ma.get_external_outputs(1), ma.get_external_outputs(2)])");
    let (host, mut requests) = service();
    let mut future = session.run(Value::Unit, host, deadline(5000));
    let a = request(&mut requests, &mut future).await;
    let b = request(&mut requests, &mut future).await;
    a.reply.send(Value::integer(7)).unwrap();
    assert_eq!(future.await.unwrap(), Value::integer(7));
    assert!(b.limits.cancel.is_cancelled());
    assert!(b.reply.send(Value::Unit).is_err());
}

#[tokio::test]
async fn cancellation_and_dropped_futures_discard_the_vm_and_revoke_the_host() {
    let program = JavaScriptInterpreter
        .compile(
            InterpreterPurpose::Script,
            "
        async process(port, x) {
            if (globalThis.saved) throw Error('stale input');
            if (!x) return;
            globalThis.saved = x;
            await this.output(port, null);
            await this.output('must not start', x);
        }",
        )
        .unwrap();
    for drop_future in [false, true] {
        let (input, weak) = tracked_input();
        let limits = ExecutionContext::default();
        let (host, mut requests) = service();
        let weak_host = Arc::downgrade(&host);
        let mut session = start_script(&*program, host.clone()).await;
        let mut future = session.process("wait".into(), input, host, limits.clone());
        let call = request(&mut requests, &mut future).await;
        assert!(weak.upgrade().is_some());
        if drop_future {
            drop(future);
            assert!(!limits.cancel.is_cancelled());
        } else {
            limits.cancel.cancel();
            assert!(matches!(future.await, Err(Error::Cancelled)));
        }
        assert!(call.limits.cancel.is_cancelled());
        assert!(weak.upgrade().is_none());
        assert!(weak_host.upgrade().is_none());
        drop(session);
        let host = Arc::new(Outputs::default());
        let mut restarted = start_script(&*program, host.clone()).await;
        restarted
            .process(
                "wait".into(),
                Value::Unit,
                host,
                ExecutionContext::default(),
            )
            .await
            .unwrap();
        assert!(call.reply.send(Value::integer(42)).is_err());
    }
}

#[tokio::test]
async fn host_rejections_are_catchable_and_unhandled_failures_release_state() {
    let mut session = script(
        "async process(port, x) {
        try { await this.output('deny', x); }
        catch (e) { await this.output(port, e.message.includes('permission denied')); }
    }",
    )
    .await;
    let host = Arc::new(Outputs::default());
    session
        .process(
            "caught".into(),
            Value::Unit,
            host.clone(),
            ExecutionContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        *host.0.lock().unwrap(),
        [("caught".into(), Value::boolean(true))]
    );
    for (failure, reason) in [
        ("await this.output('deny', x)", "permission denied"),
        ("await this.output(42, x)", "Invalid output port"),
        ("throw Error('broken')", "broken"),
        ("await this.output('echo', undefined)", "Unsupported result"),
        ("x.key = 1", "read-only"),
    ] {
        let mut session = script(&format!(
            "async process(port, x) {{
            globalThis.saved = x; await Promise.resolve(); {failure}; }}"
        ))
        .await;
        let (input, weak) = tracked_input();
        let err = session
            .process(
                "in".into(),
                input,
                host.clone(),
                ExecutionContext::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(reason), "{failure}: {err}");
        assert!(weak.upgrade().is_none());
    }
    let err = control("() => 1")
        .run(Value::Unit, Arc::new(Echo), ExecutionContext::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Unsupported result"), "{err}");
}

#[tokio::test]
async fn deadlines_cover_cpu_jobs_unresolved_promises_and_host_waits() {
    for source in [
        "async process() { for (;;) {} }",
        "async process(port, x) { await this.output(port, x); for (;;) {} }",
        "async process() { for (;;) await 0; }",
        "async process() { return new Promise(() => {}); }",
    ] {
        let result = script(source)
            .await
            .process(
                "out".into(),
                Value::Unit,
                Arc::new(Outputs::default()),
                deadline(50),
            )
            .await;
        assert!(
            matches!(result, Err(Error::Timeout(_))),
            "{source}: {result:?}"
        );
    }
    let (host, mut requests) = service();
    let result = script("async process(port, x) { await this.output(port, null); }")
        .await
        .process("wait".into(), Value::Unit, host, deadline(200))
        .await;
    assert!(matches!(result, Err(Error::Timeout(_))));
    let request = requests.try_recv().unwrap();
    assert!(request.limits.cancel.is_cancelled());
    assert!(request.reply.send(Value::Unit).is_err());
}

#[tokio::test]
async fn cancellation_interrupts_running_code_and_wakes_an_idle_promise() {
    for body in ["return new Promise(() => {})", "for (;;) {}"] {
        let mut module = script(&format!(
            "async process(port, x) {{ globalThis.saved = x.key; {body} }}"
        ))
        .await;
        let limits = deadline(5000);
        let cancel = limits.cancel.clone();
        let (input, weak) = tracked_input();
        let worker = tokio::spawn(async move {
            module
                .process("in".into(), input, Arc::new(Outputs::default()), limits)
                .await
        });
        // Accessing x.key creates the second string reference in the JS view.
        tokio::time::timeout(Duration::from_secs(2), async {
            while weak.strong_count() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        assert!(matches!(worker.await.unwrap(), Err(Error::Cancelled)));
        assert!(weak.upgrade().is_none());
    }
}

#[tokio::test]
async fn stopped_invocations_never_start_operations_or_retain_globals() {
    for cancel in [true, false] {
        let mut session = script(
            "async process(port, x) {
            globalThis.saved = x;
            if (x.stop) await this.output('unexpected', x);
        }",
        )
        .await;
        let host = Arc::new(Outputs::default());
        let (input, weak) = tracked_input();
        session
            .process(
                "in".into(),
                input,
                host.clone(),
                ExecutionContext::default(),
            )
            .await
            .unwrap();
        assert!(weak.upgrade().is_some());
        let limits = if cancel {
            let limits = ExecutionContext::default();
            limits.cancel.cancel();
            limits
        } else {
            deadline(0)
        };
        let result = session
            .process(
                "in".into(),
                Value::object(value_object! {"stop" => Value::boolean(true)}),
                host.clone(),
                limits,
            )
            .await;
        if cancel {
            assert!(matches!(result, Err(Error::Cancelled)));
        } else {
            assert!(matches!(result, Err(Error::Timeout(_))));
        }
        assert!(host.0.lock().unwrap().is_empty());
        assert!(weak.upgrade().is_none());
    }
}
