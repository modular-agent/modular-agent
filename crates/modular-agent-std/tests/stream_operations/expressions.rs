use super::patch::{Event::*, *};
use super::{array, numbers};
use modular_agent_core::{Error, Value};
use modular_agent_javascript::JavaScriptInterpreter;
use serde_json::json;

const MAP: &str = "modular_agent_std::stream::MapModule";
const FILTER: &str = "modular_agent_std::stream::FilterModule";

async fn patch() -> Patch {
    let p = Patch::new().await;
    JavaScriptInterpreter::register(&p.ma);
    p
}

async fn transform(p: &Patch, from: &str, def: &str, expr: Option<&str>) -> String {
    let id = p.add(def, None).await;
    if let Some(expr) = expr {
        p.ma.update_module_spec(&id, &json!({"configs": {"expr": expr}}))
            .await
            .unwrap();
    }
    p.wire(from, "value", &id, "value", None).await;
    id
}

#[test]
fn language_is_detail_only_and_expr_stays_visible() {
    let ma = modular_agent_core::ModularAgent::init().unwrap();
    for def in [MAP, FILTER] {
        let configs = ma.get_module_config_specs(def).unwrap();
        assert!(configs["language"].detail);
        assert!(!configs["expr"].detail);
    }
}

#[tokio::test]
async fn defaults_preserve_values_and_empty_streams() {
    let p = patch().await;
    let map = transform(&p, &p.input, MAP, None).await;
    let filter = transform(&p, &map, FILTER, None).await;
    let mut out = p.record(&filter, "value").await;
    p.start().await;
    p.single(array(&[3, 1])).await;
    out.expect(0, framed([array(&[3, 1])])).await;
    p.open().await.finish().await.unwrap();
    out.expect(1, [Start, End]).await;
    p.stop().await;
}

#[tokio::test]
async fn take_finishes_while_the_filter_branch_keeps_reading() {
    let p = patch().await;
    let map = transform(&p, &p.input, MAP, Some("x * 2")).await;
    let filter = transform(&p, &map, FILTER, Some("x > 2")).await;
    let take = p.add(TAKE, Some(2)).await;
    p.wire(&map, "value", &take, "value", None).await;
    let mut prefix = p.collect(&take).await;
    let mut matches = p.collect(&filter).await;
    p.start().await;
    let mut input = p.open().await;
    for v in numbers(&[3, 1]) {
        input.write(v).await.unwrap();
    }
    prefix.expect(0, framed([array(&[6, 2])])).await;
    input.write(Value::integer(2)).await.unwrap();
    input.finish().await.unwrap();
    matches.expect(0, framed([array(&[6, 4])])).await;
    p.single(Value::integer(1)).await;
    matches.expect(1, framed([array(&[])])).await;
    p.stop().await;
}

#[tokio::test]
async fn overlapping_streams_keep_their_program_and_private_state() {
    let p = patch().await;
    let sum = "{ globalThis.sum ??= 0; return globalThis.sum += x; }";
    let map = transform(&p, &p.input, MAP, Some(sum)).await;
    let mut out = p.record(&map, "value").await;
    p.start().await;
    let mut a = p.open().await;
    a.write(Value::integer(1)).await.unwrap();
    let mut b = p.open().await;
    out.expect(0, [Start, Item(Value::integer(1))]).await;
    out.expect(1, [Start]).await;
    for expr in ["x +", "x * 2"] {
        let configs = serde_json::from_value(json!({"expr":expr})).unwrap();
        let result = p.ma.apply_module_configs(map.clone(), configs).await;
        assert_eq!(result.is_err(), expr == "x +");
        assert_eq!(
            p.ma.get_module_config_errors(None).contains_key(&map),
            result.is_err()
        );
    }
    p.single(Value::integer(5)).await;
    out.expect(2, framed(numbers(&[10]))).await;
    b.write(Value::integer(4)).await.unwrap();
    out.expect(1, [Item(Value::integer(4))]).await;
    drop(b);
    out.expect(1, [Abandoned]).await;
    a.write(Value::integer(2)).await.unwrap();
    a.finish().await.unwrap();
    out.expect(0, [Item(Value::integer(3)), End]).await;
    p.stop().await;
}

async fn expect_error(errors: &mut Log, index: usize) -> String {
    errors.expect(index, [Start]).await;
    let (id, Item(Value::Error(error))) = errors.next().await else {
        panic!("expected an error on the err port");
    };
    assert_eq!(id, index);
    errors.expect(index, [End]).await;
    error.to_string()
}

#[tokio::test]
async fn invalid_settings_block_new_streams_until_fixed() {
    let p = patch().await;
    let map = transform(&p, &p.input, MAP, None).await;
    let mut errors = p.record(&map, "err").await;
    let mut out = p.collect(&map).await;
    p.start().await;
    for (index, config) in [
        json!({"expr": "x +"}),
        json!({"expr": "x", "language": "missing"}),
    ]
    .into_iter()
    .enumerate()
    {
        let result =
            p.ma.update_module_spec(&map, &json!({"configs": config}))
                .await;
        assert!(matches!(result, Err(Error::InvalidConfig(_))));
        p.single(Value::integer(1)).await;
        assert_eq!(
            expect_error(&mut errors, index).await,
            result.unwrap_err().to_string()
        );
    }
    p.ma.update_module_spec(&map, &json!({"configs": {"language": "javascript"}}))
        .await
        .unwrap();
    p.single(Value::integer(2)).await;
    out.expect(0, framed([array(&[2])])).await;
    p.stop().await;
    out.assert_empty();
}

#[tokio::test]
async fn bad_item_abandons_only_its_own_collection() {
    for (def, expr, message) in [
        (FILTER, "x === 0 ? 1 : true", "boolean"),
        (
            FILTER,
            "{ if (!x) throw Error('bad input'); return true; }",
            "bad input",
        ),
        (
            MAP,
            "{ if (!x) throw Error('bad input'); return x; }",
            "bad input",
        ),
    ] {
        let p = patch().await;
        let id = transform(&p, &p.input, def, Some(expr)).await;
        let mut errors = p.record(&id, "err").await;
        let mut out = p.collect(&id).await;
        let mut branch = p.collect(&p.input).await;
        p.start().await;
        let mut bad = p.open().await;
        let mut good = p.open().await;
        bad.write(Value::integer(1)).await.unwrap();
        good.write(Value::integer(2)).await.unwrap();
        bad.write(Value::integer(0)).await.unwrap();
        let error = expect_error(&mut errors, 0).await;
        assert!(error.contains(message), "{error}");
        bad.write(Value::integer(3)).await.unwrap();
        bad.finish().await.unwrap();
        branch.expect(0, framed([array(&[1, 0, 3])])).await;
        good.write(Value::integer(4)).await.unwrap();
        good.finish().await.unwrap();
        out.expect(0, framed([array(&[2, 4])])).await;
        p.single(Value::integer(5)).await;
        out.expect(1, framed([array(&[5])])).await;
        p.stop().await;
        errors.assert_empty();
        out.assert_empty();
    }
}
