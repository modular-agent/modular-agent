use super::program::{Bytecode, Instance};
use super::{ENCODED, ValueAdapter};
use modular_agent_core::{
    ExecutionContext, InterpreterPurpose, Result, ScriptExecution, ScriptHost, Value, async_trait,
    value_object,
};
use rquickjs::{CatchResultExt, Context, Function, Runtime};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[derive(Default)]
struct Outputs {
    entered: Notify,
    resume: Notify,
    sent: Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl ScriptHost for Outputs {
    async fn output(&self, port: &str, value: Value, _: &ExecutionContext) -> Result<()> {
        if port == "wait" {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        self.sent.lock().unwrap().push((port.into(), value));
        Ok(())
    }
}

fn instance(source: &str) -> Instance {
    Instance {
        code: Bytecode::compile(InterpreterPurpose::Script, source).unwrap(),
        context: Some(Context::full(&Runtime::new().unwrap()).unwrap()),
    }
}

#[tokio::test]
async fn pending_host_releases_the_runtime_and_resumes_on_another_thread() {
    let mut session = instance(
        "async process(port, x) {
            await this.output(port, x);
            await this.output('result', x + 1);
        }",
    );
    let context = session.context.clone().unwrap();
    let host = Arc::new(Outputs::default());
    session
        .start(host.clone(), ExecutionContext::default())
        .await
        .unwrap();
    let mut future = session.process(
        "wait".into(),
        Value::integer(41),
        host.clone(),
        ExecutionContext::default(),
    );
    tokio::select! {
        result = &mut future => panic!("expected a suspended output, got {result:?}"),
        _ = host.entered.notified() => {}
    }
    context.with(|ctx| assert_eq!(ctx.eval::<i32, _>("6 * 7").unwrap(), 42));
    host.resume.notify_one();
    let runtime = tokio::runtime::Handle::current();
    std::thread::scope(|scope| {
        scope
            .spawn(move || runtime.block_on(future))
            .join()
            .unwrap()
            .unwrap();
    });
    assert_eq!(
        *host.sent.lock().unwrap(),
        [
            ("wait".into(), Value::integer(41)),
            ("result".into(), Value::integer(42)),
        ]
    );
}

#[tokio::test]
async fn quickjs_limit_excludes_shared_rust_inputs() {
    const MIB: usize = 1024 * 1024;
    let mut session = instance(
        "async process(port, x) {
        if (x === null) return new ArrayBuffer(16 * 1024 * 1024).byteLength;
        globalThis.saved = x;
        await this.output(port, saved.meta);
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
    let host = Arc::new(Outputs::default());
    session
        .start(host.clone(), ExecutionContext::default())
        .await
        .unwrap();
    session
        .process(
            "meta".into(),
            input,
            host.clone(),
            ExecutionContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        *host.sent.lock().unwrap(),
        [("meta".into(), Value::integer(42))]
    );
    // The saved view retains the input without materializing the large branch.
    assert_eq!(weak.strong_count(), 1);
    let error = session
        .process(
            "meta".into(),
            Value::Unit,
            host,
            ExecutionContext::default(),
        )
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
