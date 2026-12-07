extern crate modular_agent_core as ma;

use im::vector;
use ma::test_utils::{self, ProbeReceiver, probe_receiver, recv_probe};
use ma::{ConnectionSpec, Error, ModularAgent, ModuleContext, Value};

const ZIP_TO_ARRAY_DEF: &str = "modular_agent_std::array::ZipToArrayModule";
const MAP_DEF: &str = "modular_agent_std::array::MapModule";
const COLLECT_DEF: &str = "modular_agent_std::array::CollectModule";
const COLLECT_OK_DEF: &str = "modular_agent_std::array::CollectOkModule";
const FROM_JSON_DEF: &str = "modular_agent_std::data::FromJsonModule";
const PROBE_DEF: &str = "modular_agent_core::test_utils::TestProbeModule";

/// Add a probe module wired to `source`'s `out_port` and return its receiver
/// factory id (call `probe_receiver` after the patch is started).
async fn add_probe(ma: &ModularAgent, patch_id: &str, source: &str, out_port: &str) -> String {
    let probe_def = ma.get_module_definition(PROBE_DEF).unwrap();
    let probe_id = ma
        .add_module(patch_id.to_string(), probe_def.to_spec())
        .await
        .unwrap();
    ma.add_connection(
        patch_id,
        ConnectionSpec {
            source: source.to_string(),
            source_handle: out_port.into(),
            target: probe_id.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    probe_id
}

#[tokio::test]
async fn test_map_emits_items_in_order_with_frames() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = ma.new_patch().unwrap();
    let map_id = ma
        .add_module(
            patch_id.clone(),
            ma.get_module_definition(MAP_DEF).unwrap().to_spec(),
        )
        .await
        .unwrap();
    let probe_id = add_probe(&ma, &patch_id, &map_id, "value").await;
    ma.start_patch(&patch_id).await.unwrap();
    let probe = probe_receiver(&ma, &probe_id).await.unwrap();

    let ctx = ModuleContext::new();
    let module = ma.get_module(&map_id).unwrap();
    module
        .lock()
        .await
        .process(
            ctx.clone(),
            "array".into(),
            Value::array(vector![
                Value::integer(10),
                Value::integer(20),
                Value::integer(30),
            ]),
        )
        .await
        .unwrap();

    // One emission per item, in order, each carrying a map frame (index, length)
    for (i, expected) in [10, 20, 30].iter().enumerate() {
        let (out_ctx, value) = recv_probe(&probe).await.unwrap();
        assert_eq!(value, Value::integer(*expected));
        assert_eq!(out_ctx.current_map_frame().unwrap(), Some((i, 3)));
        assert_eq!(out_ctx.id(), ctx.id());
    }

    ma.quit();
}

#[tokio::test]
async fn test_map_collect_roundtrip() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = ma.new_patch().unwrap();
    let map_id = ma
        .add_module(
            patch_id.clone(),
            ma.get_module_definition(MAP_DEF).unwrap().to_spec(),
        )
        .await
        .unwrap();
    let collect_id = ma
        .add_module(
            patch_id.clone(),
            ma.get_module_definition(COLLECT_DEF).unwrap().to_spec(),
        )
        .await
        .unwrap();
    ma.add_connection(
        &patch_id,
        ConnectionSpec {
            source: map_id.clone(),
            source_handle: "value".into(),
            target: collect_id.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let probe_id = add_probe(&ma, &patch_id, &collect_id, "array").await;
    ma.start_patch(&patch_id).await.unwrap();
    let probe = probe_receiver(&ma, &probe_id).await.unwrap();

    let input = Value::array(vector![
        Value::string("a"),
        Value::string("b"),
        Value::string("c"),
    ]);
    let ctx = ModuleContext::new();
    let module = ma.get_module(&map_id).unwrap();
    module
        .lock()
        .await
        .process(ctx.clone(), "array".into(), input.clone())
        .await
        .unwrap();

    // Collect reassembles the mapped items and pops the map frame
    let (out_ctx, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(value, input);
    assert_eq!(out_ctx.current_map_frame().unwrap(), None);
    assert_eq!(out_ctx.id(), ctx.id());

    ma.quit();
}

#[tokio::test]
async fn test_zip_to_array_fifo_pairs_in_arrival_order() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = ma.new_patch().unwrap();
    let zip_id = ma
        .add_module(
            patch_id.clone(),
            ma.get_module_definition(ZIP_TO_ARRAY_DEF)
                .unwrap()
                .to_spec(),
        )
        .await
        .unwrap();
    let probe_id = add_probe(&ma, &patch_id, &zip_id, "array").await;
    ma.start_patch(&patch_id).await.unwrap();
    let probe = probe_receiver(&ma, &probe_id).await.unwrap();

    let ctx = ModuleContext::new();
    let module = ma.get_module(&zip_id).unwrap();
    {
        let mut guard = module.lock().await;
        // Port 1 values queue up until port 0 arrives, then pair head-first
        for (port, v) in [("1", 10), ("1", 20), ("0", 1), ("0", 2)] {
            guard
                .process(ctx.clone(), port.into(), Value::integer(v))
                .await
                .unwrap();
        }
    }

    let (_c, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(
        value,
        Value::array(vector![Value::integer(1), Value::integer(10)])
    );
    let (_c, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(
        value,
        Value::array(vector![Value::integer(2), Value::integer(20)])
    );

    ma.quit();
}

#[tokio::test]
async fn test_zip_to_array_n3() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = ma.new_patch().unwrap();
    let mut zip_spec = ma
        .get_module_definition(ZIP_TO_ARRAY_DEF)
        .unwrap()
        .to_spec();
    if let Some(configs) = zip_spec.configs.as_mut() {
        configs.set("n".into(), Value::integer(3));
    }
    let zip_id = ma.add_module(patch_id.clone(), zip_spec).await.unwrap();
    let probe_id = add_probe(&ma, &patch_id, &zip_id, "array").await;
    ma.start_patch(&patch_id).await.unwrap();
    let probe = probe_receiver(&ma, &probe_id).await.unwrap();

    let ctx = ModuleContext::new();
    let module = ma.get_module(&zip_id).unwrap();
    {
        let mut guard = module.lock().await;
        for (port, v) in [("0", 1), ("1", 2), ("2", 3)] {
            guard
                .process(ctx.clone(), port.into(), Value::integer(v))
                .await
                .unwrap();
        }
    }

    let (_c, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(
        value,
        Value::array(vector![
            Value::integer(1),
            Value::integer(2),
            Value::integer(3),
        ])
    );

    ma.quit();
}

/// Wire a context-mode ZipToArray to a probe on its `array` output.
async fn setup_ctx_zip_with_probe(ma: &ModularAgent) -> (String, ProbeReceiver) {
    let patch_id = ma.new_patch().unwrap();

    let zip_def = ma.get_module_definition(ZIP_TO_ARRAY_DEF).unwrap();
    let mut zip_spec = zip_def.to_spec();
    if let Some(configs) = zip_spec.configs.as_mut() {
        configs.set("use_ctx".into(), Value::boolean(true));
    }
    let zip_id = ma.add_module(patch_id.clone(), zip_spec).await.unwrap();

    let probe_def = ma.get_module_definition(PROBE_DEF).unwrap();
    let probe_id = ma
        .add_module(patch_id.clone(), probe_def.to_spec())
        .await
        .unwrap();
    ma.add_connection(
        &patch_id,
        ConnectionSpec {
            source: zip_id.clone(),
            source_handle: "array".into(),
            target: probe_id.clone(),
            target_handle: "value".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ma.start_patch(&patch_id).await.unwrap();

    let probe = probe_receiver(ma, &probe_id).await.unwrap();
    (zip_id, probe)
}

#[tokio::test]
async fn test_zip_to_array_context_mode_interleaved() {
    let ma = test_utils::setup_modular_agent().await;
    let (zip_id, probe) = setup_ctx_zip_with_probe(&ma).await;

    // Two flows interleave: flow B completes first even though flow A started
    // first, so values pair by ctx, not by arrival order (FIFO would pair 1
    // with 4 here)
    let ctx_a = ModuleContext::new();
    let ctx_b = ModuleContext::new();

    let module = ma.get_module(&zip_id).unwrap();
    {
        let mut guard = module.lock().await;
        guard
            .process(ctx_a.clone(), "0".into(), Value::integer(1))
            .await
            .unwrap();
        guard
            .process(ctx_b.clone(), "0".into(), Value::integer(3))
            .await
            .unwrap();
        guard
            .process(ctx_b.clone(), "1".into(), Value::integer(4))
            .await
            .unwrap();
    }

    let (out_ctx, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(
        value,
        Value::array(vector![Value::integer(3), Value::integer(4)])
    );
    assert_eq!(out_ctx.id(), ctx_b.id());

    {
        let mut guard = module.lock().await;
        guard
            .process(ctx_a.clone(), "1".into(), Value::integer(2))
            .await
            .unwrap();
    }

    let (out_ctx, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(
        value,
        Value::array(vector![Value::integer(1), Value::integer(2)])
    );
    assert_eq!(out_ctx.id(), ctx_a.id());

    ma.quit();
}

/// Add a module of `def` with a probe on its `array` output, and start the patch.
async fn setup_collect_with_probe(ma: &ModularAgent, def: &str) -> (String, ProbeReceiver) {
    let patch_id = ma.new_patch().unwrap();
    let collect_id = ma
        .add_module(
            patch_id.clone(),
            ma.get_module_definition(def).unwrap().to_spec(),
        )
        .await
        .unwrap();
    let probe_id = add_probe(ma, &patch_id, &collect_id, "array").await;
    ma.start_patch(&patch_id).await.unwrap();
    let probe = probe_receiver(ma, &probe_id).await.unwrap();
    (collect_id, probe)
}

/// Send `items` to `module_id` as the items of one map, in order.
async fn send_mapped(ma: &ModularAgent, module_id: &str, ctx: &ModuleContext, items: Vec<Value>) {
    let n = items.len();
    let module = ma.get_module(module_id).unwrap();
    let mut guard = module.lock().await;
    for (i, item) in items.into_iter().enumerate() {
        guard
            .process(ctx.push_map_frame(i, n).unwrap(), "value".into(), item)
            .await
            .unwrap();
    }
}

fn failed(message: &str) -> Value {
    Value::from(Error::InvalidValue(message.into()))
}

#[tokio::test]
async fn test_collect_ok_leaves_out_failed_item() {
    let ma = test_utils::setup_modular_agent().await;
    let (collect_id, probe) = setup_collect_with_probe(&ma, COLLECT_OK_DEF).await;

    let ctx = ModuleContext::new();
    let items = (0..10)
        .map(|i| {
            if i == 3 {
                failed("fetch failed")
            } else {
                Value::integer(i)
            }
        })
        .collect();
    send_mapped(&ma, &collect_id, &ctx, items).await;

    let (out_ctx, value) = recv_probe(&probe).await.unwrap();
    let expected: im::Vector<Value> = (0..10).filter(|i| *i != 3).map(Value::integer).collect();
    assert_eq!(value, Value::array(expected));
    assert_eq!(out_ctx.current_map_frame().unwrap(), None);
    assert_eq!(out_ctx.id(), ctx.id());

    ma.quit();
}

#[tokio::test]
async fn test_collect_ok_emits_empty_array_when_every_item_failed() {
    let ma = test_utils::setup_modular_agent().await;
    let (collect_id, probe) = setup_collect_with_probe(&ma, COLLECT_OK_DEF).await;

    let ctx = ModuleContext::new();
    send_mapped(&ma, &collect_id, &ctx, vec![failed("a"), failed("b")]).await;

    let (_c, value) = recv_probe(&probe).await.unwrap();
    assert_eq!(value, Value::array(vector![]));

    ma.quit();
}

#[tokio::test]
async fn test_collect_keeps_error_in_position() {
    let ma = test_utils::setup_modular_agent().await;
    let (collect_id, probe) = setup_collect_with_probe(&ma, COLLECT_DEF).await;

    let ctx = ModuleContext::new();
    send_mapped(
        &ma,
        &collect_id,
        &ctx,
        vec![Value::integer(1), failed("fetch failed"), Value::integer(3)],
    )
    .await;

    let (_c, value) = recv_probe(&probe).await.unwrap();
    let Value::Array(items) = value else {
        panic!("expected an array, got {value:?}");
    };
    assert_eq!(items.len(), 3);
    assert_eq!(items[0], Value::integer(1));
    assert!(matches!(items[1], Value::Error(_)));
    assert_eq!(items[2], Value::integer(3));

    ma.quit();
}

/// A module that fails for one item of a map sends the error from its `err` output
/// with the item's map frame, so wiring `err` to Collect Ok completes the array.
#[tokio::test]
async fn test_collect_ok_completes_from_err_output_of_failed_module() {
    let ma = test_utils::setup_modular_agent().await;

    let patch_id = ma.new_patch().unwrap();
    let mut ids = Vec::new();
    for def in [MAP_DEF, FROM_JSON_DEF, COLLECT_OK_DEF] {
        let id = ma
            .add_module(
                patch_id.clone(),
                ma.get_module_definition(def).unwrap().to_spec(),
            )
            .await
            .unwrap();
        ids.push(id);
    }
    let (map_id, parse_id, collect_id) = (&ids[0], &ids[1], &ids[2]);
    for (source, source_handle, target, target_handle) in [
        (map_id, "value", parse_id, "json"),
        (parse_id, "value", collect_id, "value"),
        (parse_id, "err", collect_id, "value"),
    ] {
        ma.add_connection(
            &patch_id,
            ConnectionSpec {
                source: source.clone(),
                source_handle: source_handle.into(),
                target: target.clone(),
                target_handle: target_handle.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let array_probe_id = add_probe(&ma, &patch_id, collect_id, "array").await;
    let err_probe_id = add_probe(&ma, &patch_id, parse_id, "err").await;
    ma.start_patch(&patch_id).await.unwrap();
    let array_probe = probe_receiver(&ma, &array_probe_id).await.unwrap();
    let err_probe = probe_receiver(&ma, &err_probe_id).await.unwrap();

    let ctx = ModuleContext::new();
    let module = ma.get_module(map_id).unwrap();
    module
        .lock()
        .await
        .process(
            ctx.clone(),
            "array".into(),
            Value::array(vector![
                Value::string("1"),
                Value::string("not json"),
                Value::string("3"),
            ]),
        )
        .await
        .unwrap();

    let (out_ctx, value) = recv_probe(&array_probe).await.unwrap();
    assert_eq!(
        value,
        Value::array(vector![Value::integer(1), Value::integer(3)])
    );
    assert_eq!(out_ctx.current_map_frame().unwrap(), None);

    // The failure is still there to receive, with the position of its item
    let (err_ctx, err) = recv_probe(&err_probe).await.unwrap();
    assert!(matches!(err, Value::Error(_)));
    assert_eq!(err_ctx.current_map_frame().unwrap(), Some((1, 3)));

    ma.quit();
}
