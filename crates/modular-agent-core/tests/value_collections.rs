use std::sync::Arc;

use modular_agent_core::{
    ModuleConfigs, ModuleContext, Value, ValueArray, ValueMap, ValueObject, value_array,
    value_object,
};

#[test]
fn value_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Value>();
}

#[test]
fn updating_one_branch_shares_untouched_data() {
    // Use a tree-backed array. Small vectors can store their elements inline.
    let items: ValueArray = (0..1024).map(Value::integer).collect();
    let original = Value::object(value_object! {
        "items" => Value::array(items),
        "label" => Value::string("original"),
        "weights" => Value::tensor(vec![1.0, 2.0]),
        "active" => Value::boolean(true),
    });
    let mut updated = original.clone();
    updated.set_prop("active", Value::boolean(false)).unwrap();

    assert_eq!(original.get_bool("active"), Some(true));
    assert_eq!(updated.get_bool("active"), Some(false));
    let items = original.get_array("items").unwrap();
    assert!(items.ptr_eq(updated.get_array("items").unwrap()));
    let (Some(Value::String(a)), Some(Value::String(b))) =
        (original.get("label"), updated.get("label"))
    else {
        panic!("expected strings");
    };
    assert!(Arc::ptr_eq(a, b));
    let (Some(Value::Tensor(a)), Some(Value::Tensor(b))) =
        (original.get("weights"), updated.get("weights"))
    else {
        panic!("expected tensors");
    };
    assert!(Arc::ptr_eq(a, b));

    updated
        .get_array_mut("items")
        .unwrap()
        .set(0, Value::unit());
    assert_eq!(items[0], Value::integer(0));
    assert_eq!(updated.get_array("items").unwrap()[0], Value::unit());
}

#[cfg(feature = "image")]
#[test]
fn array_update_shares_untouched_image() {
    let image = Value::image(modular_agent_core::PhotonImage::new(vec![0; 4], 1, 1));
    let original = Value::array(value_array![image, Value::unit()]);
    let mut updated = original.clone();
    updated.set_prop("1", Value::integer(1)).unwrap();
    let (Value::Image(a), Value::Image(b)) = (
        &original.as_array().unwrap()[0],
        &updated.as_array().unwrap()[0],
    ) else {
        panic!("expected images");
    };
    assert!(Arc::ptr_eq(a, b));
}

#[test]
fn nested_objects_serialize_in_key_order() {
    let expected = r#"{"a":[{"x":2,"y":1},0],"z":true}"#;
    for json in [r#"{"z":true,"a":[{"y":1,"x":2},0]}"#, expected] {
        let value: Value = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&value).unwrap(), expected);
    }
}

#[test]
fn collection_macros_accept_empty_inputs_and_owned_keys() {
    assert!(value_array![].is_empty());
    assert!(value_object! {}.is_empty());

    let key = String::from("items");
    let fields = value_object! {
        "items" => Value::unit(),
        key => Value::array(value_array![Value::integer(1),]),
    };
    assert_eq!(fields.len(), 1);
    assert_eq!(fields["items"].as_array().unwrap()[0], Value::integer(1));
}

#[test]
fn collection_macros_build_public_aliases() {
    let items: ValueArray = value_array![Value::integer(1), Value::integer(2)];
    let fields: ValueMap<String, Value> = value_object! {
        "items" => Value::array(items.clone()),
        "active" => Value::boolean(true),
    };
    let original = Value::object(fields);
    let mut updated = original.clone();
    updated
        .get_array_mut("items")
        .unwrap()
        .set(0, Value::integer(3));
    updated.set_prop("active", Value::boolean(false)).unwrap();

    assert_eq!(original.get_array("items"), Some(&items));
    assert_eq!(original.get_bool("active"), Some(true));
    let fields: ValueObject = updated.into_object().unwrap();
    assert_eq!(fields["active"], Value::boolean(false));
    let items: ValueArray = fields["items"].clone().into_array().unwrap();
    assert_eq!(items, value_array![Value::integer(3), Value::integer(2)]);
}

#[test]
fn configs_accept_collection_aliases_and_defaults() {
    let items: ValueArray = value_array![Value::integer(1)];
    let fields: ValueObject = value_object! { "active" => Value::boolean(true) };
    let mut configs = ModuleConfigs::new();
    configs.set("items".into(), Value::from(items.clone()));
    configs.set("fields".into(), Value::from(fields.clone()));

    assert_eq!(configs.get_array("items").unwrap(), &items);
    assert_eq!(configs.get_object("fields").unwrap(), &fields);
    assert_eq!(configs.get_array_or("missing", &items), &items);
    assert_eq!(configs.get_object_or("missing", &fields), &fields);
    assert!(configs.get_array_or_default("missing").is_empty());
    assert!(configs.get_object_or_default("missing").is_empty());
}

#[test]
fn context_updates_preserve_the_original_collection() {
    let original = ModuleContext::new().with_var("items".into(), Value::array_default());
    let items = Value::array(value_array![Value::integer(1)]);
    let updated = original.with_var("items".into(), items.clone());

    assert_eq!(original.get_var("items"), Some(&Value::array_default()));
    assert_eq!(updated.get_var("items"), Some(&items));
}
