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

/// Gives the modules new runtime ids and rewrites the connections to match.
///
/// Each module keeps its node id unless that is empty or already in `used`,
/// in which case it gets a new one. `used` holds the node ids already taken
/// in the patch the modules are going into, and receives the ones assigned
/// here.
pub(crate) fn update_ids(
    modules: &Vec<ModuleSpec>,
    connections: &Vec<ConnectionSpec>,
    used: &mut HashSet<String>,
) -> (Vec<ModuleSpec>, Vec<ConnectionSpec>) {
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

    let mut new_connections = Vec::new();
    for connection in connections {
        let source = module_id_map
            .get(&connection.source)
            .cloned()
            .unwrap_or_else(|| connection.source.clone());
        let target = module_id_map
            .get(&connection.target)
            .cloned()
            .unwrap_or_else(|| connection.target.clone());
        let mut new_connection = connection.clone();
        new_connection.source = source.clone();
        new_connection.target = target.clone();
        new_connections.push(new_connection);
    }

    (new_modules, new_connections)
}

/// Keeps the module's node id if it is set and free, otherwise assigns a new
/// one, and records the result in `used`.
pub(crate) fn assign_node_id(module: &mut ModuleSpec, used: &mut HashSet<String>) {
    if module.node_id.is_empty() || used.contains(&module.node_id) {
        module.node_id = new_node_id(used);
    }
    used.insert(module.node_id.clone());
}
