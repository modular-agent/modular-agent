use std::sync::Arc;

use modular_agent_core::{Error, PhotonImage, Value, value_array, value_object};
use modular_agent_javascript::ValueAdapter;
use rquickjs::{CatchResultExt, Context, Function, Runtime};

fn evaluate(input: Value, expression: &str) -> Result<Value, String> {
    let runtime = Runtime::new().unwrap();
    let context = Context::full(&runtime).unwrap();
    context.with(|ctx| {
        let adapter = ValueAdapter::new(&ctx).catch(&ctx).unwrap();
        let function: Function = ctx
            .eval(format!("(x, update) => ({expression})"))
            .catch(&ctx)
            .unwrap();
        adapter
            .call(&function, input)
            .catch(&ctx)
            .map_err(|e| e.to_string())
    })
}

fn example() -> Value {
    Value::object(value_object! {
        "meta" => Value::object(value_object! {"active" => Value::Boolean(true)}),
        "docs" => Value::array(value_array![Value::string("日本語"), Value::Unit]),
        "key" => Value::string("active"),
    })
}

#[test]
fn properties_enumeration_and_short_circuiting() {
    let checks = [
        "x.meta[x.key] && x.meta === x.meta",
        "Array.isArray(x.docs) && x.docs.length === 2 && x.docs[0] === '日本語'",
        "x.docs['01'] === undefined && x.docs[-1] === undefined && !(2 in x.docs)",
        "x.docs[1] === null && 1 in x.docs && 'length' in x.docs",
        "x.absent === undefined && x.absent?.bad === undefined",
        "!(false && x.absent.bad) && (true || x.absent.bad)",
        "Object.keys(x).sort().join() === 'docs,key,meta'",
        "Object.keys(x.docs).join() === '0,1'",
        "Reflect.ownKeys(x.docs).join() === '0,1,length'",
        "Object.hasOwn(x, 'meta') && !Object.hasOwn(x, 'absent')",
        "Object.entries(x.meta)[0][1] && [...x.docs].join() === '日本語,'",
        "x.docs.map(v => v ?? 'nil').join() === '日本語,nil'",
    ];
    for check in checks {
        assert_eq!(
            evaluate(example(), check),
            Ok(Value::Boolean(true)),
            "{check}"
        );
    }
    assert_eq!(
        evaluate(Value::Unit, "x === null"),
        Ok(Value::Boolean(true))
    );
    assert_eq!(evaluate(example(), "x.docs[1]"), Ok(Value::Unit));
}

#[test]
fn read_only_even_without_strict_mode() {
    for expression in [
        "x.meta.active = false",
        "delete x.meta",
        "delete x.docs[0]",
        "x.docs[1] = 1",
        "x.docs.length = 0",
        "x.docs.push(3)",
        "Object.defineProperty(x, 'a', {value: 1})",
        "Object.setPrototypeOf(x, {})",
        "Object.preventExtensions(x)",
        "Reflect.set(x, 'abc', 1)",
        "update(x, ['key'], 1).key = 2",
    ] {
        let err = evaluate(example(), expression).unwrap_err();
        assert!(err.contains("read-only"), "{expression}: {err}");
    }
}

#[test]
fn handles_and_callbacks_are_private_even_if_builtins_change() {
    let expression = r#"(() => {
        if ([typeof originals, typeof read, typeof replace, typeof describe, typeof finish,
             typeof view, typeof getChild, typeof globalThis.update].some(t => t !== 'undefined'))
            throw Error('global leak');
        const trap = () => { throw Error('intercepted'); };
        WeakMap.prototype.get = WeakMap.prototype.set = Map.prototype.get = Map.prototype.set = trap;
        globalThis.Proxy = globalThis.WeakMap = globalThis.Map = trap;
        return update(x, ['meta','backup'], {a:x.docs, b:x.key});
    })()"#;
    let result = evaluate(example(), expression).unwrap();
    let backup = result.get("meta").unwrap().get("backup").unwrap();
    assert_eq!(backup.get("a"), example().get("docs"));
    assert_eq!(backup.get("b"), example().get("key"));
}

#[test]
fn shares_untouched_branches_and_updates_only_the_requested_path() {
    let mut input = example();
    let docs = (0..1024).map(|_| Value::string("a".repeat(1024))).collect();
    input.set_prop("docs", Value::array(docs)).unwrap();
    let docs = input.get_array("docs").unwrap();
    let root = evaluate(input.clone(), "x").unwrap();
    let wrapped = evaluate(input.clone(), "({data:x})").unwrap();
    let updated = evaluate(input.clone(), "update(x,['meta',x.key],false)").unwrap();
    for out in [&root, wrapped.get("data").unwrap(), &updated] {
        assert!(docs.ptr_eq(out.get_array("docs").unwrap()));
    }
    assert_eq!(input.get("meta").unwrap().get_bool("active"), Some(true));
    assert_eq!(updated.get("meta").unwrap().get_bool("active"), Some(false));

    let changed = evaluate(input.clone(), "update(x,['docs',1],x.docs[0])").unwrap();
    let changed = changed.get_array("docs").unwrap();
    let Value::String(first) = &docs[0] else {
        panic!()
    };
    for item in [
        &changed[0],
        &changed[1],
        &evaluate(input.clone(), "x.docs[0]").unwrap(),
    ] {
        assert!(matches!(item, Value::String(s) if Arc::ptr_eq(s, first)));
    }
    assert!(matches!(&docs[1], Value::String(s) if !Arc::ptr_eq(s, first)));
}

#[test]
fn path_validation_and_new_properties() {
    let out = evaluate(example(), "update(x,['extra'],{docs:x.docs}).extra.docs").unwrap();
    assert_eq!(&out, example().get("docs").unwrap());
    for expr in [
        "update({},['a'],1)",
        "update(x, [], 1)",
        "update(x,'meta',1)",
        "update(x,['a','b'],1)",
        "update(x,['key','a'],1)",
        "update(x,['docs',2],1)",
        "update(x,['docs',-1],1)",
        "update(x,['docs','01'],1)",
        "update(x,[null],1)",
        "update(x,['key'],undefined)",
        "update(x,['key'],[,,])",
    ] {
        assert!(evaluate(example(), expr).is_err(), "{expr}");
    }
}

#[test]
fn native_payloads_remain_shared() {
    let image = Arc::new(PhotonImage::new(vec![0; 8], 2, 1));
    let tensor = Arc::new(vec![1.0, 2.0]);
    let error = Arc::new(Error::Other("example".into()));
    let input = Value::array(value_array![
        Value::Image(image.clone()),
        Value::Tensor(tensor.clone()),
        Value::Error(error.clone())
    ]);
    let out = evaluate(input, "[x[0],x[1],x[2],x[0].width,x[0].height]").unwrap();
    let out = out.as_array().unwrap();
    assert!(matches!(&out[0], Value::Image(i) if Arc::ptr_eq(i, &image)));
    assert!(matches!(&out[1], Value::Tensor(t) if Arc::ptr_eq(t, &tensor)));
    assert!(matches!(&out[2], Value::Error(e) if Arc::ptr_eq(e, &error)));
    assert_eq!(out[3], Value::Integer(2));
    assert_eq!(out[4], Value::Integer(1));
}

#[test]
fn numbers_are_checked_before_narrowing() {
    const MAX: i64 = (1 << 53) - 1;
    for n in [i64::MIN, -MAX - 1, -MAX, 0, MAX, MAX + 1, i64::MAX] {
        let input = Value::Integer(n);
        let ty = if (-MAX..=MAX).contains(&n) {
            "number"
        } else {
            "bigint"
        };
        assert_eq!(evaluate(input.clone(), "typeof x"), Ok(Value::string(ty)));
        let out = evaluate(input, "[x]").unwrap();
        assert!(matches!(out.as_array().unwrap()[0], Value::Integer(i) if i == n));
    }
    assert!(matches!(
        evaluate(Value::Number(1.), "x"),
        Ok(Value::Number(1.))
    ));
    assert!(matches!(
        evaluate(Value::Unit, "1.0"),
        Ok(Value::Integer(1))
    ));
    assert!(matches!(
        evaluate(Value::Unit, "1n + 1n"),
        Ok(Value::Integer(2))
    ));
    assert!(matches!(
        evaluate(Value::Unit, "1/4"),
        Ok(Value::Number(0.25))
    ));
    assert!(matches!(evaluate(Value::Unit, "-0"), Ok(Value::Number(n)) if n.is_sign_negative()));
    assert_eq!(
        evaluate(Value::Number(-0.), "Object.is(x,-0)"),
        Ok(Value::Boolean(true))
    );
}

#[test]
fn unsupported_values_are_errors_even_inside_containers() {
    for expression in [
        "undefined",
        "x.absent",
        "({a:undefined})",
        "[()=>0]",
        "Symbol()",
        "new Promise(()=>{})",
        "({p:Promise.resolve(42)})",
        "new Date()",
        "new Proxy({}, {})",
        "[,1]",
        "[1,,]",
        "Array(100000000)",
        "(Array.prototype[0]=1,[,])",
        "(()=>{const a={};a.a=a;return a})()",
        "(()=>{const a=[];a.push({a});return a})()",
        "Array.from({length:65}).reduce(a=>[a],null)",
        "9223372036854775808n",
        "-9223372036854775809n",
        "1n << 128n",
        "9007199254740992",
        "-9007199254740992",
        "NaN",
        "Infinity",
        "1n+1",
    ] {
        assert!(evaluate(example(), expression).is_err(), "{expression}");
    }
}

#[test]
fn repeated_result_objects_share_their_converted_children() {
    let out = evaluate(
        Value::Unit,
        "(()=>{const a=Array(1024).fill(1);return [a,a]})()",
    )
    .unwrap();
    let out = out.as_array().unwrap();
    assert!(
        out[0]
            .as_array()
            .unwrap()
            .ptr_eq(out[1].as_array().unwrap())
    );
}

#[test]
fn large_string_is_a_primitive_and_can_be_forwarded() {
    let text = Arc::new("a".repeat(1024 * 1024));
    let input = Value::String(text.clone());
    let out = evaluate(input, "[x,x.length,x.slice(-2)]").unwrap();
    let out = out.as_array().unwrap();
    assert!(matches!(&out[0], Value::String(s) if Arc::ptr_eq(&text, s)));
    assert_eq!(out[1], Value::Integer(1024 * 1024));
    assert_eq!(out[2], Value::string("aa"));
}

#[test]
fn fresh_references_and_release_after_success_or_failure() {
    let runtime = Runtime::new().unwrap();
    let context = Context::full(&runtime).unwrap();
    context.with(|ctx| {
        let adapter = ValueAdapter::new(&ctx).catch(&ctx).unwrap();
        for expr in [
            "x.meta.active",
            "x.key.length",
            "x.key.missing",
            "x.docs[0].bad()",
        ] {
            let f: Function = ctx.eval(format!("x => {expr}")).unwrap();
            let input = example();
            let Value::String(data) = input.get("key").unwrap() else {
                panic!()
            };
            let weak = Arc::downgrade(data);
            let result = adapter.call(&f, input).catch(&ctx);
            assert_eq!(
                result.is_ok(),
                matches!(expr, "x.meta.active" | "x.key.length")
            );
            drop(result);
            assert!(weak.upgrade().is_none(), "{expr}");
        }
    });
}
