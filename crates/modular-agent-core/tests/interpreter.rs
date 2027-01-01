//! Exercise the same public boundary an application-supplied adapter uses.

use std::sync::Arc;
use std::time::{Duration, Instant};

use modular_agent_core::{
    CancellationToken, ControlExecution, Error, Execution, ExecutionContext, ExpressionBinding,
    ExpressionExecution, Host, Interpreter, InterpreterConfig, InterpreterPurpose, ModularAgent,
    ModuleConfigs, ModuleContext, Program, Result, ScriptExecution, ScriptHost, Value, async_trait,
};
use serde_json::json;
use tokio::sync::Notify;

use InterpreterPurpose::{Control, Expression, Script};

fn config(source: &str) -> InterpreterConfig {
    InterpreterConfig {
        language: "test".into(),
        source: source.into(),
    }
}

// The entire expression language is the identity expression.
struct Identity;

impl Interpreter for Identity {
    fn supports(&self, purpose: InterpreterPurpose) -> bool {
        purpose == Expression
    }

    fn compile(
        &self,
        purpose: InterpreterPurpose,
        source: &str,
    ) -> Result<Arc<dyn Program>, String> {
        assert_eq!(purpose, Expression);
        match source {
            "x" => Ok(Arc::new(Identity)),
            _ => Err("expected x".into()),
        }
    }
}

impl Program for Identity {
    fn start(&self) -> Result<Execution> {
        Ok(Execution::Expression(Box::new(Identity)))
    }
}

impl ExpressionExecution for Identity {
    fn evaluate(&mut self, input: Value, context: &ExecutionContext) -> Result<Value> {
        if context.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Ok(input)
    }
}

// Scripts count inputs by module. Control programs name a host operation.
struct Commands;
enum Command {
    Count,
    Call(String),
}
struct Counter(i64);
struct Call(String);

impl Interpreter for Commands {
    fn supports(&self, purpose: InterpreterPurpose) -> bool {
        matches!(purpose, Script | Control)
    }

    fn compile(
        &self,
        purpose: InterpreterPurpose,
        source: &str,
    ) -> Result<Arc<dyn Program>, String> {
        match purpose {
            Script if source == "count" => Ok(Arc::new(Command::Count)),
            Control => Ok(Arc::new(Command::Call(source.into()))),
            _ => Err("unsupported command".into()),
        }
    }
}

impl Program for Command {
    fn start(&self) -> Result<Execution> {
        Ok(match self {
            Self::Count => Execution::Script(Box::new(Counter(0))),
            Self::Call(operation) => Execution::Control(Box::new(Call(operation.clone()))),
        })
    }
}

#[async_trait]
impl ControlExecution for Call {
    async fn run(
        self: Box<Self>,
        input: Value,
        host: Arc<dyn Host>,
        context: ExecutionContext,
    ) -> Result<Value> {
        host.call(&self.0, input, &context).await
    }
}

#[async_trait]
impl ScriptExecution for Counter {
    async fn start(&mut self, host: Arc<dyn ScriptHost>, context: ExecutionContext) -> Result<()> {
        host.output("start", Value::integer(self.0), &context).await
    }

    async fn process(
        &mut self,
        port: String,
        _: Value,
        host: Arc<dyn ScriptHost>,
        context: ExecutionContext,
    ) -> Result<()> {
        self.0 += 1;
        host.output(&port, Value::integer(self.0), &context).await
    }

    async fn stop(
        self: Box<Self>,
        host: Arc<dyn ScriptHost>,
        context: ExecutionContext,
    ) -> Result<()> {
        host.output("stop", Value::integer(self.0), &context).await
    }
}

#[derive(Default)]
struct Outputs(std::sync::Mutex<Vec<(String, Value)>>);

#[async_trait]
impl ScriptHost for Outputs {
    async fn output(&self, port: &str, value: Value, _: &ExecutionContext) -> Result<()> {
        self.0.lock().unwrap().push((port.into(), value));
        Ok(())
    }
}

// Each host allows reading just one resource. Notifications let the test
// suspend and resume a particular call without relying on timing.
struct ReadHost {
    resource: &'static str,
    entered: Notify,
    resume: Notify,
}

impl ReadHost {
    fn new(resource: &'static str) -> Self {
        Self {
            resource,
            entered: Notify::new(),
            resume: Notify::new(),
        }
    }
}

#[async_trait]
impl Host for ReadHost {
    async fn call(
        &self,
        operation: &str,
        input: Value,
        context: &ExecutionContext,
    ) -> Result<Value> {
        if operation != "read" || input.as_str() != Some(self.resource) {
            return Err(Error::Other("denied".into()));
        }
        if context.deadline.is_some_and(|d| d <= Instant::now()) {
            return Err(Error::Timeout(operation.into()));
        }
        self.entered.notify_one();
        tokio::select! {
            _ = context.cancel.cancelled() => Err(Error::Cancelled),
            _ = self.resume.notified() => Ok(input),
        }
    }
}

#[test]
fn expression_handles_keep_the_flow_abortable_and_allow_wind_down() {
    let ma = ModularAgent::new();
    ma.register_interpreter("test", Arc::new(Identity));
    let mut module = ExpressionBinding::default();
    module.configure(&ma, &config("x")).unwrap();
    let token = Arc::new(CancellationToken::new());
    let registry = Arc::downgrade(&token);
    let flow = ModuleContext::new().with_cancel_token(token);
    let mut regular = module.start_stream(&flow).unwrap();
    let mut closing = module.start_stream(&flow.with_wind_down()).unwrap();
    drop(flow);
    registry.upgrade().unwrap().cancel();
    assert!(matches!(
        regular.evaluate(Value::Unit, None),
        Err(Error::Cancelled)
    ));
    assert_eq!(closing.evaluate(Value::Unit, None).unwrap(), Value::Unit);
    drop(regular);
    assert!(registry.upgrade().is_none());
}

#[test]
fn only_language_and_source_round_trip_through_module_configs() {
    let mut configs = ModuleConfigs::new();
    configs.set(
        "expression".into(),
        Value::from_serialize(&config("x")).unwrap(),
    );
    let saved = serde_json::to_value(configs).unwrap();
    assert_eq!(
        saved,
        json!({"expression": {"language": "test", "source": "x"}})
    );
    let loaded: ModuleConfigs = serde_json::from_value(saved).unwrap();
    let restored: InterpreterConfig = loaded.get("expression").unwrap().to_deserialize().unwrap();
    assert_eq!(restored, config("x"));
}

#[test]
fn configuration_errors_identify_the_language_and_problem() {
    let ma = ModularAgent::new();
    assert!(matches!(
        ma.compile_program(&config("x"), Expression),
        Err(Error::InvalidConfig(message)) if message.contains("test")
    ));
    ma.register_interpreter("test", Arc::new(Identity));
    assert!(matches!(
        ma.compile_program(&config("x"), Control),
        Err(Error::InvalidConfig(message)) if message.contains("test") && message.contains("Control")
    ));
    assert!(matches!(
        ma.compile_program(&config("invalid"), Expression),
        Err(Error::InvalidConfig(message)) if message.contains("test") && message.contains("expected x")
    ));
}

#[test]
fn replacing_a_factory_affects_only_future_lookups_on_the_same_agent() {
    let ma = ModularAgent::new();
    let other_handle = ma.clone();
    ma.register_interpreter("test", Arc::new(Identity));
    let original = other_handle
        .compile_program(&config("x"), Expression)
        .unwrap();
    assert!(
        ModularAgent::new()
            .get_interpreter("test", Expression)
            .is_err()
    );

    other_handle.register_interpreter("test", Arc::new(Commands));
    assert!(ma.get_interpreter("test", Expression).is_err());
    assert!(ma.get_interpreter("test", Script).is_ok());
    assert!(ma.get_interpreter("test", Control).is_ok());

    let Execution::Expression(mut expr) = original.start().unwrap() else {
        panic!("expected the original expression");
    };
    let context = ExecutionContext::default();
    for input in [Value::integer(1), Value::string("two")] {
        assert_eq!(expr.evaluate(input.clone(), &context).unwrap(), input);
    }
    context.cancel.cancel();
    assert!(matches!(
        expr.evaluate(Value::unit(), &context),
        Err(Error::Cancelled)
    ));
}

#[test]
fn public_types_meet_threading_requirements() {
    fn shared<T: Send + Sync + ?Sized>() {}
    fn movable<T: Send + ?Sized>() {}
    shared::<dyn Interpreter>();
    shared::<dyn Program>();
    shared::<dyn Host>();
    shared::<dyn ScriptHost>();
    movable::<Execution>();
    movable::<dyn ExpressionExecution>();
    movable::<dyn ScriptExecution>();
    movable::<dyn ControlExecution>();

    fn send_future<T>(_: impl Future<Output = Result<T>> + Send) {}
    let host: Arc<dyn Host> = Arc::new(ReadHost::new("a"));
    send_future(host.call("read", Value::unit(), &ExecutionContext::default()));
    let call: Box<dyn ControlExecution> = Box::new(Call("read".into()));
    send_future(call.run(Value::unit(), host, ExecutionContext::default()));
    let mut script: Box<dyn ScriptExecution> = Box::new(Counter(0));
    let host: Arc<dyn ScriptHost> = Arc::new(Outputs::default());
    send_future(host.output("a", Value::Unit, &ExecutionContext::default()));
    send_future(script.start(host.clone(), ExecutionContext::default()));
    send_future(script.process(
        "a".into(),
        Value::Unit,
        host.clone(),
        ExecutionContext::default(),
    ));
    send_future(script.stop(host, ExecutionContext::default()));
}

#[tokio::test]
async fn script_modules_have_independent_state_and_explicit_outputs() {
    let ma = ModularAgent::new();
    ma.register_interpreter("test", Arc::new(Commands));
    let program = ma.compile_program(&config("count"), Script).unwrap();
    let host = Arc::new(Outputs::default());
    for port in ["left", "right"] {
        let Execution::Script(mut script) = program.start().unwrap() else {
            panic!("expected a script");
        };
        script
            .start(host.clone(), ExecutionContext::default())
            .await
            .unwrap();
        script
            .process(
                port.into(),
                Value::Unit,
                host.clone(),
                ExecutionContext::default(),
            )
            .await
            .unwrap();
        script
            .stop(host.clone(), ExecutionContext::default())
            .await
            .unwrap();
        assert_eq!(
            std::mem::take(&mut *host.0.lock().unwrap()),
            [
                ("start".into(), Value::integer(0)),
                (port.into(), Value::integer(1)),
                ("stop".into(), Value::integer(1))
            ]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_control_calls_isolate_inputs_permissions_and_cancellation() {
    let ma = ModularAgent::new();
    ma.register_interpreter("test", Arc::new(Commands));
    let program = ma.compile_program(&config("read"), Control).unwrap();

    let launch = |resource: &'static str| {
        let Execution::Control(session) = program.start().unwrap() else {
            panic!("expected a control call");
        };
        let host = Arc::new(ReadHost::new(resource));
        let context = ExecutionContext::default();
        let cancel = context.cancel.clone();
        let granted = host.clone();
        let input = Value::string(resource);
        let handle = tokio::spawn(async move { session.run(input, granted, context).await });
        (host, cancel, handle)
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        let (a, cancel_a, first) = launch("a");
        a.entered.notified().await;
        let (b, cancel_b, second) = launch("b");
        b.entered.notified().await;
        cancel_a.cancel();
        assert!(matches!(first.await.unwrap(), Err(Error::Cancelled)));
        assert!(!cancel_b.is_cancelled());
        b.resume.notify_one();
        assert_eq!(second.await.unwrap().unwrap(), Value::string("b"));
    })
    .await
    .expect("both calls must be able to make progress independently");
}

#[tokio::test]
async fn host_permissions_and_deadlines_are_checked_for_each_call() {
    let ma = ModularAgent::new();
    ma.register_interpreter("test", Arc::new(Commands));
    let program = ma.compile_program(&config("read"), Control).unwrap();
    let start = || match program.start().unwrap() {
        Execution::Control(call) => call,
        _ => panic!("expected a control call"),
    };
    let host = Arc::new(ReadHost::new("a"));
    host.resume.notify_one();
    let result = start()
        .run(Value::string("a"), host, ExecutionContext::default())
        .await
        .unwrap();
    assert_eq!(result, Value::string("a"));

    let restricted = Arc::new(ReadHost::new("b"));
    restricted.resume.notify_one();
    let denied = start()
        .run(
            Value::string("a"),
            restricted.clone(),
            ExecutionContext::default(),
        )
        .await;
    assert!(matches!(denied, Err(Error::Other(message)) if message == "denied"));
    let expired = ExecutionContext {
        deadline: Some(Instant::now()),
        ..Default::default()
    };
    let timeout = start().run(Value::string("b"), restricted, expired).await;
    assert!(matches!(timeout, Err(Error::Timeout(_))));
}
