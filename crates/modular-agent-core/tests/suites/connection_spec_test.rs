use modular_agent_core::{ConnectionSpec, EdgePolicy, PatchSpec};

const PLAIN: &str = r#"{"source":"a","source_handle":"out","target":"b","target_handle":"in"}"#;

#[test]
fn connection_without_policy_loads_and_saves_unchanged() {
    let connection: ConnectionSpec = serde_json::from_str(PLAIN).unwrap();
    assert_eq!(connection.policy, None);
    assert_eq!(connection.capacity, None);
    assert_eq!(serde_json::to_string(&connection).unwrap(), PLAIN);
}

#[test]
fn latest_only_is_stored_as_drop_old_with_capacity_one() {
    let json = r#"{"source":"a","source_handle":"out","target":"b","target_handle":"in","policy":"drop_old","capacity":1}"#;
    let connection: ConnectionSpec = serde_json::from_str(json).unwrap();
    assert_eq!(connection.policy, Some(EdgePolicy::DropOld));
    assert_eq!(connection.capacity, Some(1));
    assert_eq!(serde_json::to_string(&connection).unwrap(), json);
}

#[test]
fn policy_names_are_snake_case() {
    for (policy, name) in [
        (EdgePolicy::Wait, "\"wait\""),
        (EdgePolicy::DropNew, "\"drop_new\""),
        (EdgePolicy::DropOld, "\"drop_old\""),
    ] {
        assert_eq!(serde_json::to_string(&policy).unwrap(), name);
    }
}

#[test]
fn policy_and_capacity_do_not_identify_a_connection() {
    let plain: ConnectionSpec = serde_json::from_str(PLAIN).unwrap();
    let latest = ConnectionSpec {
        policy: Some(EdgePolicy::DropOld),
        capacity: Some(1),
        ..plain.clone()
    };
    assert_eq!(plain, latest);

    // A host that only knows the four endpoints can still remove it.
    let mut patch = PatchSpec::default();
    patch.add_connection(latest);
    let removed = patch.remove_connection(&plain).unwrap();
    assert_eq!(removed.policy, Some(EdgePolicy::DropOld));
    assert!(patch.connections.is_empty());
}
