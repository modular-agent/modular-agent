use super::program::{Bytecode, Instance};
use super::{ENCODED, ValueAdapter};
use modular_agent_core::{
    AsyncExecution, ExecutionContext, Host, InterpreterPurpose, Result, Value, async_trait,
    value_object,
};
use rquickjs::{CatchResultExt, Context, Function, Runtime};
use std::sync::Arc;

struct Echo;

#[async_trait]
impl Host for Echo {
    async fn call(&self, _: &str, input: Value, _: &ExecutionContext) -> Result<Value> {
        Ok(input.get("value").unwrap().clone())
    }
}

fn instance(source: &str) -> Instance {
    Instance {
        code: Bytecode::compile(InterpreterPurpose::Script, source).unwrap(),
        context: Some(Context::full(&Runtime::new().unwrap()).unwrap()),
    }
}

#[test]
fn pending_host_releases_the_runtime_and_resumes_on_another_thread() {
    use futures_util::FutureExt;
    use tokio::sync::Notify;

    struct Wait(Notify);
    #[async_trait]
    impl Host for Wait {
        async fn call(&self, _: &str, input: Value, _: &ExecutionContext) -> Result<Value> {
            self.0.notified().await;
            Ok(input.get("value").unwrap().clone())
        }
    }

    let mut session =
        instance("async process(port, x) { return (await this.output('wait', x)) + 1; }");
    let context = session.context.clone().unwrap();
    let host = Arc::new(Wait(Notify::new()));
    let mut future = session.run(
        Value::integer(41),
        host.clone(),
        ExecutionContext::default(),
    );
    assert!(future.as_mut().now_or_never().is_none());
    context.with(|ctx| assert_eq!(ctx.eval::<i32, _>("6 * 7").unwrap(), 42));
    host.0.notify_one();
    let result = std::thread::scope(|scope| {
        scope
            .spawn(move || future.now_or_never().unwrap())
            .join()
            .unwrap()
    });
    assert_eq!(result.unwrap(), Value::integer(42));
}

#[tokio::test]
async fn quickjs_limit_excludes_shared_rust_inputs() {
    const MIB: usize = 1024 * 1024;
    let mut session = instance(
        "async process(port, x) {
        if (x === null) return new ArrayBuffer(16 * 1024 * 1024).byteLength;
        globalThis.saved = await this.output('echo', x);
        return saved.meta;
    }",
    );
    session
        .context
        .as_ref()
        .unwrap()
        .runtime()
        .set_memory_limit(4 * MIB);
    let bytes = Arc::new("a".repeat(100 * MIB));
    let weak = Arc::downgrade(&bytes);
    let input = Value::object(value_object! {
        "large" => Value::String(bytes), "meta" => Value::integer(42)
    });
    ENCODED.set(0);
    let output = session
        .run(input, Arc::new(Echo), ExecutionContext::default())
        .await
        .unwrap();
    assert_eq!(output, Value::integer(42));
    // Root, host response and meta. No access to the large branch.
    assert_eq!(ENCODED.get(), 3);
    assert!(weak.upgrade().is_some());
    let error = session
        .run(Value::Unit, Arc::new(Echo), ExecutionContext::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("out of memory"), "{error}");
    assert!(weak.upgrade().is_none());
}

#[test]
fn only_requested_values_cross_the_boundary() {
    let runtime = Runtime::new().unwrap();
    let context = Context::full(&runtime).unwrap();
    context.with(|ctx| {
        let adapter = ValueAdapter::new(&ctx).catch(&ctx).unwrap();
        for kib in [1, 1024, 102400] {
            let docs = (0..kib).map(|_| Value::string("a".repeat(1024))).collect();
            let input = Value::object(value_object! {
                "docs" => Value::array(docs),
                "meta" => Value::object(value_object! {"active" => Value::Boolean(true)}),
            });
            for (expr, expected) in [
                ("x", 1),
                ("({data:x})", 1),
                ("x.meta.active || x.docs[0]", 3),
                ("x.docs.length", 2),
                ("x.docs[0]", 3),
                ("Object.keys(x)", 1),
                ("update(x,['meta','active'],false)", 2),
            ] {
                let function: Function = ctx.eval(format!("(x, update) => {expr}")).unwrap();
                ENCODED.set(0);
                adapter.call(&function, input.clone()).catch(&ctx).unwrap();
                assert_eq!(ENCODED.get(), expected, "{expr}, {kib} KiB");
            }
        }
    });
}
