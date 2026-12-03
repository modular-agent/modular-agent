use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;

use crate::{
    FnvIndexMap,
    spec::{ConnectionSpec, ModuleSpec},
};

static ID_COUNTER: AtomicUsize = AtomicUsize::new(1);

pub(crate) fn new_id() -> String {
    ID_COUNTER
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .to_string()
}

/// Returns a node id that is not in `used`.
///
/// Node ids are random rather than counted: a counter would hand a deleted
/// node's id to a later node, and anything still holding the old definition
/// would take the new node for the old one.
pub(crate) fn new_node_id(used: &HashSet<String>) -> String {
    loop {
        // The OS random source does not fail on the platforms this crate
        // builds for, and there is nothing to fall back to if it did.
        let bits = getrandom::u64().expect("OS random source is unavailable");
        let id = format!("{bits:016x}");
        if !used.contains(&id) {
            return id;
        }
    }
}

/// A connection [`update_ids`] could not resolve, as it was given, with the
/// endpoint id that names no module.
pub(crate) type UnresolvedConnection = (ConnectionSpec, String);

/// Gives the modules new runtime ids and rewrites the connections to match.
///
/// Each module keeps its node id unless that is empty or already in `used`,
/// in which case it gets a new one. `used` holds the node ids already taken
/// in the patch the modules are going into, and receives the ones assigned
/// here.
///
/// A connection endpoint is one of `modules`, or a module already in the
/// target patch, whose runtime ids are in `existing` and are kept as they
/// are. A connection with any other endpoint is returned apart, unchanged:
/// its id means nothing here, and left in place it could equal the runtime
/// id of an unrelated module, in this patch or in another one.
pub(crate) fn update_ids(
    modules: &Vec<ModuleSpec>,
    connections: &Vec<ConnectionSpec>,
    used: &mut HashSet<String>,
    existing: &HashSet<String>,
) -> (
    Vec<ModuleSpec>,
    Vec<ConnectionSpec>,
    Vec<UnresolvedConnection>,
) {
    let mut new_modules = Vec::new();
    let mut module_id_map = FnvIndexMap::default();
    for module in modules {
        let new_id = new_id();
        module_id_map.insert(module.id.clone(), new_id.clone());
        let mut new_module = module.clone();
        new_module.id = new_id;
        assign_node_id(&mut new_module, used);
        new_modules.push(new_module);
    }

    let resolve = |id: &String| {
        module_id_map
            .get(id)
            .cloned()
            .or_else(|| existing.contains(id).then(|| id.clone()))
            .ok_or_else(|| id.clone())
    };

    let mut new_connections = Vec::new();
    let mut unresolved = Vec::new();
    for connection in connections {
        match (resolve(&connection.source), resolve(&connection.target)) {
            (Ok(source), Ok(target)) => new_connections.push(ConnectionSpec {
                source,
                target,
                ..connection.clone()
            }),
            (Err(missing), _) | (_, Err(missing)) => {
                unresolved.push((connection.clone(), missing));
            }
        }
    }

    (new_modules, new_connections, unresolved)
}

/// Keeps the module's node id if it is set and free, otherwise assigns a new
/// one, and records the result in `used`.
pub(crate) fn assign_node_id(module: &mut ModuleSpec, used: &mut HashSet<String>) {
    if module.node_id.is_empty() || used.contains(&module.node_id) {
        module.node_id = new_node_id(used);
    }
    used.insert(module.node_id.clone());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(id: &str) -> ModuleSpec {
        ModuleSpec {
            id: id.into(),
            ..Default::default()
        }
    }

    fn connection(source: &str, target: &str) -> ConnectionSpec {
        ConnectionSpec {
            source: source.into(),
            target: target.into(),
            ..Default::default()
        }
    }

    #[test]
    fn connections_to_unknown_modules_are_set_apart() {
        let existing = HashSet::from(["kept".to_string()]);
        let (modules, connections, unresolved) = update_ids(
            &vec![module("a"), module("b")],
            &vec![
                connection("a", "b"),
                connection("a", "kept"),
                connection("stale", "b"),
                connection("a", "stale"),
            ],
            &mut HashSet::new(),
            &existing,
        );

        let (a, b) = (&modules[0].id, &modules[1].id);
        assert_eq!(connections, vec![connection(a, b), connection(a, "kept")]);
        assert_eq!(
            unresolved,
            vec![
                (connection("stale", "b"), "stale".to_string()),
                (connection("a", "stale"), "stale".to_string()),
            ]
        );
    }
}
