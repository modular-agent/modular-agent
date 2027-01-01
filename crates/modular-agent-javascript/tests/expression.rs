use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use modular_agent_core::{
    CancellationToken, Error, ExpressionBinding, InterpreterConfig, ModularAgent, ModuleContext,
    Value, value_array, value_object,
};
use modular_agent_javascript::JavaScriptInterpreter;

fn agent() -> ModularAgent {
    let agent = ModularAgent::new();
    agent.register_interpreter("javascript", Arc::new(JavaScriptInterpreter));
    agent
}

fn config(source: &str) -> InterpreterConfig {
    InterpreterConfig {
        language: "javascript".into(),
        source: source.into(),
    }
}

fn binding(source: &str) -> ExpressionBinding {
    let mut binding = ExpressionBinding::default();
    binding.configure(&agent(), &config(source)).unwrap();
    binding
}

#[test]
fn supported_syntax_and_capabilities() {
    assert!(
        ExpressionBinding::default()
            .configure(&agent(), &config("await host('read', x)"))
            .is_err()
    );
    for (source, expected) in [
        ("x * 2 // comment", Value::integer(6)),
        (
            "({ value: x })",
            Value::object(value_object! {"value" => Value::integer(3)}),
        ),
        ("{ const y = x * 2; return y; }", Value::integer(6)),
        (
            "[x,x].map(v => v + 1).reduce((a,b) => a+b)",
            Value::integer(8),
        ),
        (
            "[typeof fetch, typeof require, typeof process, typeof host, typeof ma, typeof patch].every(t => t === 'undefined')",
            Value::boolean(true),
        ),
    ] {
        let mut expr = binding(source).start_stream(&ModuleContext::new()).unwrap();
        assert_eq!(
            expr.evaluate(Value::integer(3), None).unwrap(),
            expected,
            "{source}"
        );
    }
}

#[test]
fn configuration_rejects_code_outside_the_arrow_body() {
    let agent = agent();
    let mut module = ExpressionBinding::default();
    for source in [
        "{ return x; }; foo()",
        "x); foo(); (x",
        "{ return x; }); const extra = 1; (x",
        "x, () => 42",
        "x)(1",
        "x) || (false",
    ] {
        assert!(
            matches!(
                module.configure(&agent, &config(source)),
                Err(Error::InvalidConfig(_))
            ),
            "{source}"
        );
    }
}

#[test]
fn validation_allows_nested_syntax_and_delimiters_inside_the_body() {
    for source in [
        "(x, x * 2)",
        "{ const f = n => { return n * 2; }; return f(x); }",
        "/* }); extra(); ( */ x * 2",
        r#"") ; (" && x * 2"#,
        "`}); ${x} (` && x * 2",
        r#"/[};)]/.test(")") ? x * 2 : 0"#,
    ] {
        let mut expr = binding(source).start_stream(&ModuleContext::new()).unwrap();
        assert_eq!(
            expr.evaluate(Value::integer(3), None).unwrap(),
            Value::integer(6),
            "{source}"
        );
    }
}

#[test]
fn state_is_local_to_each_stream_even_with_the_same_flow_and_program() {
    let source = "{
        let local = 0;
        globalThis.sum ??= 0;
        Array.prototype.count ??= 0;
        return [globalThis.sum += x, ++Array.prototype.count, ++local];
    }";
    let module = binding(source);
    let flow = ModuleContext::new();
    let mut a = module.start_stream(&flow).unwrap();
    let mut b = module.start_stream(&flow.clone()).unwrap();
    let result = |sum, count| {
        Value::array(value_array![
            Value::integer(sum),
            Value::integer(count),
            Value::integer(1)
        ])
    };
    assert_eq!(a.evaluate(Value::integer(1), None).unwrap(), result(1, 1));
    assert_eq!(b.evaluate(Value::integer(2), None).unwrap(), result(2, 1));
    assert_eq!(a.evaluate(Value::integer(3), None).unwrap(), result(4, 2));
    assert_eq!(b.evaluate(Value::integer(4), None).unwrap(), result(6, 2));
    for _ in 0..3 {
        let mut single = module.start_stream(&flow).unwrap();
        assert_eq!(
            single.evaluate(Value::integer(1), None).unwrap(),
            result(1, 1)
        );
    }
}

#[test]
fn edits_affect_only_future_streams_and_invalid_settings_never_fall_back() {
    let agent = agent();
    let flow = ModuleContext::new();
    let mut module = ExpressionBinding::default();
    assert!(matches!(module.start_stream(&flow), Err(Error::NoConfig)));
    module
        .configure(&agent, &config("globalThis.n = (globalThis.n ?? 0) + x"))
        .unwrap();
    let mut old = module.start_stream(&flow).unwrap();
    let mut unopened_input = module.start_stream(&flow).unwrap();
    assert_eq!(
        old.evaluate(Value::integer(2), None).unwrap(),
        Value::integer(2)
    );
    for source in ["", "x +", "{ let x = ; }"] {
        assert!(matches!(
            module.configure(&agent, &config(source)),
            Err(Error::InvalidConfig(_))
        ));
        assert!(matches!(
            module.start_stream(&flow),
            Err(Error::InvalidConfig(_))
        ));
    }
    assert_eq!(
        old.evaluate(Value::integer(1), None).unwrap(),
        Value::integer(3)
    );
    module
        .configure(&agent, &config("globalThis.n = (globalThis.n ?? 1) * x"))
        .unwrap();
    let mut new = module.start_stream(&flow).unwrap();
    // Even a stream that had not received its first item keeps the original code.
    assert_eq!(
        unopened_input.evaluate(Value::integer(4), None).unwrap(),
        Value::integer(4)
    );
    assert_eq!(
        new.evaluate(Value::integer(3), None).unwrap(),
        Value::integer(3)
    );
    assert_eq!(
        old.evaluate(Value::integer(3), None).unwrap(),
        Value::integer(6)
    );
    assert_eq!(
        new.evaluate(Value::integer(3), None).unwrap(),
        Value::integer(9)
    );
}

fn tracked_input() -> (Value, std::sync::Weak<String>) {
    let text = Arc::new("payload".to_owned());
    let weak = Arc::downgrade(&text);
    (
        Value::object(value_object! {"key" => Value::String(text)}),
        weak,
    )
}

#[test]
fn reading_a_property_does_not_keep_the_input_alive() {
    let mut stream = binding("x.key.length")
        .start_stream(&ModuleContext::new())
        .unwrap();
    for _ in 0..100 {
        let (input, weak) = tracked_input();
        assert_eq!(stream.evaluate(input, None).unwrap(), Value::integer(7));
        assert!(weak.upgrade().is_none());
    }
}

#[test]
fn lazy_string_from_an_older_view_is_released_after_use() {
    let mut stream = binding(
        "{
            if (x) { globalThis.saved = x; return true; }
            const text = globalThis.saved.key;
            delete globalThis.saved;
            return text;
        }",
    )
    .start_stream(&ModuleContext::new())
    .unwrap();
    let (input, weak) = tracked_input();
    stream.evaluate(input, None).unwrap();
    let output = stream.evaluate(Value::Unit, None).unwrap();
    assert!(matches!(&output, Value::String(s) if weak.ptr_eq(&Arc::downgrade(s))));
    drop(output);
    assert!(weak.upgrade().is_none());
}

#[test]
fn update_is_reused_only_within_its_stream() {
    let module = binding("update.calls = (update.calls ?? 0) + 1");
    let flow = ModuleContext::new();
    let mut first = module.start_stream(&flow).unwrap();
    let mut second = module.start_stream(&flow).unwrap();
    assert_eq!(
        first.evaluate(Value::Unit, None).unwrap(),
        Value::integer(1)
    );
    assert_eq!(
        first.evaluate(Value::Unit, None).unwrap(),
        Value::integer(2)
    );
    assert_eq!(
        second.evaluate(Value::Unit, None).unwrap(),
        Value::integer(1)
    );
}

#[test]
fn expired_deadline_releases_previously_saved_input() {
    let mut stream = binding("{ globalThis.saved = x; return true; }")
        .start_stream(&ModuleContext::new())
        .unwrap();
    let (input, weak) = tracked_input();
    stream.evaluate(input, None).unwrap();
    assert!(weak.upgrade().is_some());
    assert!(matches!(
        stream.evaluate(Value::Unit, Some(Instant::now())),
        Err(Error::Timeout(_))
    ));
    assert!(weak.upgrade().is_none());
}

#[test]
fn another_stream_can_evaluate_while_the_first_waits_for_delivery() {
    let module = binding("globalThis.n = (globalThis.n ?? 0) + 1");
    let flow = ModuleContext::new();
    let mut first = module.start_stream(&flow).unwrap();
    let mut second = module.start_stream(&flow).unwrap();
    let (output, receiver) = std::sync::mpsc::sync_channel(0);
    let (ready, waiting) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let value = first.evaluate(Value::Unit, None).unwrap();
        ready.send(()).unwrap();
        output.send(value).unwrap();
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(
        second.evaluate(Value::Unit, Some(deadline)).unwrap(),
        Value::integer(1)
    );
    assert_eq!(receiver.recv().unwrap(), Value::integer(1));
    worker.join().unwrap();
}

#[test]
fn saved_views_can_be_updated_but_are_released_at_stream_end() {
    let module = binding(
        "{
        if (!globalThis.saved) { globalThis.saved = x; return true; }
        return update(saved, ['n'], x);
    }",
    );
    let flow = ModuleContext::new();
    let (input, weak) = tracked_input();
    let mut stream = module.start_stream(&flow).unwrap();
    stream.evaluate(input, None).unwrap();
    let output = stream.evaluate(Value::integer(7), None).unwrap();
    assert_eq!(output.get("n"), Some(&Value::integer(7)));
    assert!(matches!(output.get("key"), Some(Value::String(s)) if weak.ptr_eq(&Arc::downgrade(s))));
    drop(output);
    assert!(weak.upgrade().is_some());
    drop(stream);
    assert!(weak.upgrade().is_none());
    let mut next = module.start_stream(&flow).unwrap();
    assert_eq!(
        next.evaluate(Value::integer(2), None).unwrap(),
        Value::boolean(true)
    );
}

#[test]
fn failures_discard_only_the_affected_environment() {
    for fail in [
        "throw Error('broken')",
        "return Promise.resolve(1)",
        "Promise.resolve().then(() => 1); return true",
        "x.key = 1",
        "while(true) {}",
    ] {
        let module = binding(&format!(
            "{{ globalThis.n ??= 0; if (x) {{ globalThis.saved = x; {fail} }} return ++globalThis.n; }}"
        ));
        let flow = ModuleContext::new();
        let mut a = module.start_stream(&flow).unwrap();
        let mut b = module.start_stream(&flow).unwrap();
        for stream in [&mut a, &mut b] {
            assert_eq!(
                stream.evaluate(Value::Unit, None).unwrap(),
                Value::integer(1)
            );
        }
        let (input, weak) = tracked_input();
        let err = a
            .evaluate(input, Some(Instant::now() + Duration::from_millis(100)))
            .unwrap_err();
        if fail.starts_with("while") {
            assert!(matches!(err, Error::Timeout(_)));
        } else {
            assert!(matches!(err, Error::Other(_)), "{err}");
        }
        assert!(weak.upgrade().is_none(), "{fail}");
        assert_eq!(b.evaluate(Value::Unit, None).unwrap(), Value::integer(2));
    }
}

#[test]
fn streams_of_one_flow_can_run_concurrently_and_share_cancellation() {
    let module = binding("{ if (x) { globalThis.saved = x; for (;;) {} } return 42; }");
    let cancel = CancellationToken::new();
    let flow = ModuleContext::new().with_cancel_token(cancel.clone());
    let mut a = module.start_stream(&flow).unwrap();
    let mut b = module.start_stream(&flow).unwrap();
    // The adapter holds a second reference to the string during the call.
    // Wait for that reference instead of guessing when the worker has started.
    let text = Arc::new("payload".to_owned());
    let weak = Arc::downgrade(&text);
    let input = Value::String(text);
    let worker =
        thread::spawn(move || a.evaluate(input, Some(Instant::now() + Duration::from_secs(5))));
    let until = Instant::now() + Duration::from_secs(2);
    while weak.strong_count() < 2 {
        assert!(Instant::now() < until);
        thread::yield_now();
    }
    assert_eq!(
        b.evaluate(Value::Unit, Some(until)).unwrap(),
        Value::integer(42)
    );
    cancel.cancel();
    assert!(matches!(worker.join().unwrap(), Err(Error::Cancelled)));
    assert!(weak.upgrade().is_none());
    assert!(matches!(
        b.evaluate(Value::Unit, None),
        Err(Error::Cancelled)
    ));
}
