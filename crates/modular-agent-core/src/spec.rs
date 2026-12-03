use std::ops::Not;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::FnvIndexMap;
use crate::config::ModuleConfigs;
use crate::definition::ModuleConfigSpecs;
use crate::edge::EdgePolicy;
use crate::error::{Error, Result};

/// A map of patch names to their specifications.
pub type PatchSpecs = FnvIndexMap<String, PatchSpec>;

/// The serializable specification of a patch (workflow).
///
/// A patch defines a complete workflow configuration including all modules
/// and their connections. This struct is designed for JSON serialization
/// and can be loaded from or saved to patch files.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PatchSpec {
    /// List of module specifications in this patch.
    pub modules: Vec<ModuleSpec>,

    /// List of connections between modules.
    pub connections: Vec<ConnectionSpec>,

    /// Extension fields for custom data.
    ///
    /// Any JSON fields not matching defined fields are captured here.
    #[serde(flatten)]
    pub extensions: FnvIndexMap<String, JsonValue>,
}

impl PatchSpec {
    /// Adds a module to this patch.
    pub fn add_module(&mut self, module: ModuleSpec) {
        self.modules.push(module);
    }

    /// Removes a module from this patch by its ID, along with every
    /// connection that starts or ends at it.
    ///
    /// Returns the removed connections.
    pub fn remove_module(&mut self, module_id: &str) -> Vec<ConnectionSpec> {
        self.modules.retain(|module| module.id != module_id);
        let (removed, kept) = std::mem::take(&mut self.connections)
            .into_iter()
            .partition(|c| c.source == module_id || c.target == module_id);
        self.connections = kept;
        removed
    }

    /// Adds a connection to this patch.
    pub fn add_connection(&mut self, connection: ConnectionSpec) {
        self.connections.push(connection);
    }

    /// Removes a connection from this patch.
    ///
    /// Returns `Some(ConnectionSpec)` if the connection was found and removed,
    /// or `None` if it was not found.
    pub fn remove_connection(&mut self, connection: &ConnectionSpec) -> Option<ConnectionSpec> {
        let index = self.connections.iter().position(|c| c == connection)?;
        Some(self.connections.remove(index))
    }

    /// Serializes this patch to the pretty-printed JSON stored in a patch file.
    ///
    /// A patch file identifies modules by node id: each module's `id` is
    /// written as its node id and the connections are rewritten to match, so
    /// the file does not change from one load to the next. A spec that is
    /// already in that form is written unchanged.
    pub fn to_json(&self) -> Result<String> {
        let json = serde_json::to_string_pretty(&self.to_definition())
            .map_err(|e| Error::SerializationError(e.to_string()))?;
        Ok(json)
    }

    fn to_definition(&self) -> PatchSpec {
        let mut spec = self.clone();
        let mut node_ids = FnvIndexMap::default();
        for module in &mut spec.modules {
            if module.node_id.is_empty() {
                continue;
            }
            let node_id = std::mem::take(&mut module.node_id);
            let runtime_id = std::mem::replace(&mut module.id, node_id.clone());
            node_ids.insert(runtime_id, node_id);
        }
        for connection in &mut spec.connections {
            if let Some(node_id) = node_ids.get(&connection.source) {
                connection.source = node_id.clone();
            }
            if let Some(node_id) = node_ids.get(&connection.target) {
                connection.target = node_id.clone();
            }
        }
        spec
    }

    /// Deserializes a patch from a JSON string.
    pub fn from_json(json_str: &str) -> Result<Self> {
        let patch: PatchSpec =
            serde_json::from_str(json_str).map_err(|e| Error::SerializationError(e.to_string()))?;
        Ok(patch)
    }
}

/// The runtime specification of a module instance.
///
/// Contains all the information needed to instantiate and configure a module,
/// including its ID, definition reference, ports, and configuration values.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModuleSpec {
    /// Identifier of this module.
    ///
    /// In a loaded patch this is the runtime id: unique in the process and
    /// assigned anew on every load. In a patch file it is the node id (see
    /// [`node_id`](Self::node_id)), and connections in the file refer to it.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub id: String,

    /// Identifier of this module within its patch, the same across loads.
    ///
    /// Set on every module of a loaded patch. A patch file stores it as `id`
    /// instead, so it is empty in a spec read from one.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub node_id: String,

    /// Name of the ModuleDefinition this module is based on.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub def_name: String,

    /// List of input port names (overrides definition if set).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub inputs: Option<Vec<String>>,

    /// List of output port names (overrides definition if set).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub outputs: Option<Vec<String>>,

    /// Configuration values for this module instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configs: Option<ModuleConfigs>,

    /// Configuration specifications (metadata about configs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_specs: Option<ModuleConfigSpecs>,

    /// Whether this module is disabled (will not be started).
    #[serde(default, skip_serializing_if = "<&bool>::not")]
    pub disabled: bool,

    /// Whether this node is shared by every instance of the patch (`true`)
    /// or copied for each instance (`false`). `None` follows the module
    /// type's default; see [`Sharing`](crate::Sharing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,

    /// Extension fields for custom data.
    #[serde(flatten)]
    pub extensions: FnvIndexMap<String, serde_json::Value>,
}

impl ModuleSpec {
    /// Updates this module spec from a JSON value.
    ///
    /// Known fields (id, def_name, inputs, outputs, configs, disabled, shared)
    /// are parsed and applied. `configs` is merged key by key into the current
    /// values; the other fields are replaced. `node_id` cannot be changed and
    /// is ignored. Unknown fields are stored in the extensions map.
    pub fn update(&mut self, value: &JsonValue) -> Result<()> {
        let update_map = value
            .as_object()
            .ok_or_else(|| Error::SerializationError("Expected JSON object".to_string()))?;

        for (k, v) in update_map {
            match k.as_str() {
                "id" => {
                    if let Some(id_str) = v.as_str() {
                        self.id = id_str.to_string();
                    }
                }
                "node_id" => {
                    // Fixed for the life of the node. Named here so it does
                    // not fall through to the extensions, where it would be
                    // serialized as a second `node_id` key.
                }
                "def_name" => {
                    if let Some(def_name_str) = v.as_str() {
                        self.def_name = def_name_str.to_string();
                    }
                }
                "inputs" => {
                    if let Some(inputs_array) = v.as_array() {
                        self.inputs = Some(
                            inputs_array
                                .iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect(),
                        );
                    }
                }
                "outputs" => {
                    if let Some(outputs_array) = v.as_array() {
                        self.outputs = Some(
                            outputs_array
                                .iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect(),
                        );
                    }
                }
                "configs" => {
                    let patch: ModuleConfigs = serde_json::from_value(v.clone())
                        .map_err(|e| Error::SerializationError(e.to_string()))?;
                    // Merge instead of replacing: callers patch single keys,
                    // and replacing would drop the untouched configs - which
                    // modules that regenerate configs/ports in configs_changed
                    // (e.g. from an "n" config) would then rebuild from
                    // defaults, destroying ports that still have connections.
                    match self.configs.as_mut() {
                        Some(configs) => {
                            for (key, value) in patch {
                                configs.set(key, value);
                            }
                        }
                        None => self.configs = Some(patch),
                    }
                }
                "disabled" => {
                    if let Some(disabled_bool) = v.as_bool() {
                        self.disabled = disabled_bool;
                    }
                }
                "shared" => {
                    // null goes back to the module type's default
                    if v.is_null() {
                        self.shared = None;
                    } else if let Some(shared_bool) = v.as_bool() {
                        self.shared = Some(shared_bool);
                    }
                }
                _ => {
                    // Update extensions: null removes the key
                    if v.is_null() {
                        self.extensions.shift_remove(k);
                    } else {
                        self.extensions.insert(k.clone(), v.clone());
                    }
                }
            }
        }

        Ok(())
    }
}

/// A connection between two module ports.
///
/// Defines a directed edge in the module graph, connecting an output port
/// of a source module to an input port of a target module.
///
/// Two specs are equal when they name the same four endpoints: `policy` and
/// `capacity` say how the connection delivers, not which connection it is.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ConnectionSpec {
    /// ID of the source module.
    pub source: String,

    /// Output port name on the source module.
    pub source_handle: String,

    /// ID of the target module.
    pub target: String,

    /// Input port name on the target module.
    pub target_handle: String,

    /// What happens to a value that arrives while the connection's queue is
    /// full. `None` follows the target port's default, which is
    /// [`EdgePolicy::Wait`] unless the module type says otherwise. "Latest
    /// only" is `drop_old` with a capacity of 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<EdgePolicy>,

    /// Number of values the connection's queue holds. `None` means
    /// [`DEFAULT_EDGE_CAPACITY`](crate::DEFAULT_EDGE_CAPACITY).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<usize>,
}

impl PartialEq for ConnectionSpec {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
            && self.source_handle == other.source_handle
            && self.target == other.target
            && self.target_handle == other.target_handle
    }
}

impl Eq for ConnectionSpec {}
