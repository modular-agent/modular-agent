use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::error::{Error, Result};
use crate::id::{UnresolvedConnection, new_id, update_ids};
use crate::modular_agent::ModularAgent;
use crate::spec::PatchSpec;
use crate::{ConnectionSpec, ModuleSpec};

/// A runtime instance of a workflow patch.
///
/// A patch represents a running or runnable workflow, containing modules
/// and their connections. It manages the lifecycle (start/stop) of all
/// modules within the workflow.
pub struct Patch {
    /// Unique identifier for this patch instance.
    id: String,

    /// Optional user-defined name for this patch.
    name: Option<String>,

    /// Whether this patch is currently running.
    running: bool,

    /// The specification containing modules and connections.
    spec: PatchSpec,
}

impl Patch {
    /// Creates a new patch with the given specification.
    ///
    /// Every module gets a new runtime id, and the connections are rewritten
    /// to match. The id a module had in the spec becomes its node id, unless
    /// the spec already carries one (a spec taken from a loaded patch does).
    /// A connection to a module the spec does not have is dropped.
    pub fn new(spec: PatchSpec) -> Self {
        Self::from_spec(spec).0
    }

    /// [`Patch::new`], also returning the connections it dropped.
    pub(crate) fn from_spec(mut spec: PatchSpec) -> (Self, Vec<UnresolvedConnection>) {
        for module in &mut spec.modules {
            if module.node_id.is_empty() {
                module.node_id = module.id.clone();
            }
        }
        let (modules, connections, dropped) = update_ids(
            &spec.modules,
            &spec.connections,
            &mut HashSet::new(),
            &HashSet::new(),
        );
        spec.modules = modules;
        spec.connections = connections;

        let patch = Self {
            id: new_id(),
            name: None,
            running: false,
            spec,
        };
        (patch, dropped)
    }

    /// Returns the unique identifier of this patch.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns a reference to the patch specification.
    pub fn spec(&self) -> &PatchSpec {
        &self.spec
    }

    pub(crate) fn spec_mut(&mut self) -> &mut PatchSpec {
        &mut self.spec
    }

    /// Returns the node ids of the modules in this patch.
    pub(crate) fn node_ids(&self) -> HashSet<String> {
        self.spec
            .modules
            .iter()
            .map(|module| module.node_id.clone())
            .collect()
    }

    /// Updates the patch specification from a JSON value.
    ///
    /// Note: The "modules", "connections" and "frames" fields are ignored;
    /// only extension fields are updated.
    pub fn update_spec(&mut self, value: &JsonValue) -> Result<()> {
        let update_map = value
            .as_object()
            .ok_or_else(|| Error::SerializationError("Expected JSON object".to_string()))?;

        for (k, v) in update_map {
            match k.as_str() {
                "modules" => {
                    // just ignore
                }
                "connections" => {
                    // just ignore
                }
                "frames" => {
                    // just ignore
                }
                _ => {
                    // Update extensions
                    self.spec.extensions.insert(k.clone(), v.clone());
                }
            }
        }
        Ok(())
    }

    /// Returns whether this patch is currently running.
    pub fn running(&self) -> bool {
        self.running
    }

    /// Returns the user-defined name of this patch, if set.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Sets the user-defined name of this patch.
    pub fn set_name(&mut self, name: String) {
        self.name = Some(name);
    }

    /// Clears the user-defined name of this patch.
    pub fn clear_name(&mut self) {
        self.name = None;
    }

    /// Adds a module to this patch.
    pub fn add_module(&mut self, module: ModuleSpec) {
        self.spec.add_module(module);
    }

    /// Removes a module from this patch by its ID, along with its
    /// connections, which are returned.
    pub fn remove_module(&mut self, module_id: &str) -> Vec<ConnectionSpec> {
        self.spec.remove_module(module_id)
    }

    /// Applies a JSON patch to the stored spec entry of a module.
    ///
    /// This is for spec-only modules (whose definition is not registered in
    /// this build), which have no live instance to receive the patch.
    /// Returns `Ok(false)` when the module is not part of this patch spec.
    pub fn update_module_spec(&mut self, module_id: &str, value: &JsonValue) -> Result<bool> {
        let Some(module) = self.spec.modules.iter_mut().find(|a| a.id == module_id) else {
            return Ok(false);
        };
        module.update(value)?;
        Ok(true)
    }

    /// Adds a connection to this patch.
    pub fn add_connection(&mut self, connection: ConnectionSpec) {
        self.spec.add_connection(connection);
    }

    /// Removes a connection from this patch.
    pub fn remove_connection(&mut self, connection: &ConnectionSpec) -> Option<ConnectionSpec> {
        self.spec.remove_connection(connection)
    }

    /// Starts all enabled modules in this patch.
    ///
    /// If the patch is already running, this method returns immediately.
    /// Disabled modules are skipped.
    pub async fn start(&mut self, ma: &ModularAgent) -> Result<()> {
        if self.running {
            // Already running
            return Ok(());
        }
        self.running = true;

        // A previous stop left the patch's parent cancellation token fired;
        // install a fresh one before modules derive their child tokens.
        ma.reset_patch_token(&self.id);
        ma.set_instances_running(&self.id);

        let mut started = Vec::new();
        for module in self.spec.modules.iter() {
            if module.disabled {
                continue;
            }
            match ma.start_module_loop(&module.id).await {
                Ok(true) => started.push(module.id.as_str()),
                Ok(false) => {}
                Err(e) => log::error!("Failed to start module {}: {}", module.id, e),
            }
        }
        ma.send_patch_started(started);

        Ok(())
    }

    /// Stops all modules in this patch and releases its instances.
    pub async fn stop(&mut self, ma: &ModularAgent) -> Result<()> {
        // Cancel every module's in-flight process() up front so the
        // per-module stops below are not serialized behind long-running work.
        ma.cancel_patch_token(&self.id);
        #[cfg(feature = "structured-execution")]
        ma.finish_executions(&self.id, None).await;
        // An instance does not outlive the run it was made in.
        ma.release_instances(&self.id).await;

        for module in self.spec.modules.iter() {
            ma.stop_module(&module.id).await.unwrap_or_else(|e| {
                log::error!("Failed to stop module {}: {}", module.id, e);
            });
        }
        // Every module has stopped; drop the fired parent token so a later
        // start_module derives a live token instead of a born-cancelled child
        // that would silently skip all inputs.
        ma.remove_patch_token(&self.id);
        self.running = false;
        Ok(())
    }
}

/// Summary information about a patch.
///
/// A lightweight struct containing only essential patch metadata,
/// useful for listing patches without loading full specifications.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PatchInfo {
    /// Unique identifier of the patch.
    pub id: String,

    /// User-defined name of the patch, if set.
    pub name: Option<String>,

    /// Whether the patch is currently running.
    pub running: bool,
}

impl From<&Patch> for PatchInfo {
    fn from(patch: &Patch) -> Self {
        Self {
            id: patch.id.clone(),
            name: patch.name.clone(),
            running: patch.running,
        }
    }
}

/// Checks that `name` is usable as a patch name that maps onto a file path.
///
/// `/` separates folders. Rejects names that would escape the patches
/// directory or that are not valid file names on every platform.
pub fn validate_patch_name(name: &str) -> Result<()> {
    let invalid = |reason: &str| Err(Error::InvalidPatchName(format!("\"{name}\": {reason}")));
    if name.trim().is_empty() {
        return invalid("must not be empty");
    }
    if name.contains('\\') {
        return invalid("must use '/' as the folder separator");
    }
    // Path::components() normalizes "." away, so check the raw segments.
    if name
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return invalid("must be a relative path without empty, \".\" or \"..\" components");
    }
    if let Some(c) = name
        .chars()
        .find(|c| matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return invalid(&format!("must not contain '{c}'"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_name_validation() {
        for ok in ["MyPatch", "Folder/MyPatch", "v1.2", "a b/c d"] {
            assert!(validate_patch_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            " ",
            "../escape",
            "/absolute",
            "trailing/",
            "a//b",
            "a\\b",
            "a/./b",
            "C:/x",
            "a*b",
            "a?b",
            "a|b",
        ] {
            assert!(validate_patch_name(bad).is_err(), "{bad}");
        }
    }
}
