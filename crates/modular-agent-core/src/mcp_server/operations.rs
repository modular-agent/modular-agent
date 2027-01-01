//! Patch operations shared by the individual tools and the Control host.
//! Keep transport response formatting and script execution outside this layer.

use std::{path::PathBuf, sync::Arc};

use serde_json::{Map, Value as JsonValue};

use super::{
    AddModuleParams, ConnectionParams, CreatePatchParams, CreatePatchResponse, DEFAULT_POLL_LIMIT,
    EventRing, GetExternalOutputsParams, GetExternalOutputsResponse, GetModuleDefinitionParams,
    GetModuleErrorsParams, GetModuleErrorsResponse, ListPatchesResponse, PatchIdParams,
    RemoveModuleParams, SavePatchParams, SetModuleConfigsParams, UpdateModuleSpecParams,
    WriteChannelParams,
};
use crate::{
    ChannelKey, ConnectionSpec, Error, ModularAgent, ModuleConfigs, ModuleContext,
    ModuleDefinition, ModuleSpec, PatchSpec, Result, Value, validate_patch_name,
};

type JsonObject = Map<String, JsonValue>;

pub(super) struct Operations {
    pub(super) ma: ModularAgent,
    pub(super) patches_dir: Option<PathBuf>,
    pub(super) ring: Arc<EventRing>,
}

#[derive(Debug)]
pub(super) struct OperationError {
    pub(super) message: String,
    // Some failures happen after a change was committed (e.g. configs_changed).
    pub(super) partial: bool,
}

impl OperationError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            partial: false,
        }
    }

    fn partial(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            partial: true,
        }
    }
}

impl From<String> for OperationError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<Error> for OperationError {
    fn from(error: Error) -> Self {
        Self::new(error.to_string())
    }
}

fn ok_json(value: &impl serde::Serialize) -> Result<JsonObject, OperationError> {
    match serde_json::to_value(value) {
        Ok(JsonValue::Object(map)) => Ok(map),
        Ok(other) => Err(OperationError::new(format!(
            "Result is not a JSON object: {other}"
        ))),
        Err(e) => Err(OperationError::new(format!(
            "Failed to serialize result: {e}"
        ))),
    }
}

/// Error text for a module id that has no live instance.
///
/// A spec-only module (its definition is not registered in this build) is
/// still listed by get_patch_spec, so pointing the caller there would send
/// it in circles; name the unregistered definition instead. Only a truly
/// absent id gets the get_patch_spec hint. `role` is the label used for the
/// module in the message ("Module", "Source module", ...).
async fn missing_module_text(ma: &ModularAgent, role: &str, module_id: &str) -> String {
    match ma.find_stored_module_spec(module_id).await {
        Some(spec) => format!(
            "{role} \"{module_id}\" exists in the patch, but its definition \"{}\" is not \
             registered in this build, so this tool cannot operate on it.",
            spec.def_name
        ),
        None => format!("{role} \"{module_id}\" not found. Use get_patch_spec to list module ids."),
    }
}

/// Maps a patch-name error to guidance the calling module can act on.
fn patch_error_text(e: Error) -> String {
    match e {
        Error::PatchNameExists(name) => format!(
            "Patch name \"{name}\" already exists. Use list_patches to see open patches \
             (and their ids), then pick a different name or work with the existing patch."
        ),
        e => e.to_string(),
    }
}

/// Strips `config_specs` (per-config UI metadata) from serialized module
/// specs: it is bulky and irrelevant for external editing modules.
fn strip_config_specs(value: &mut JsonValue) {
    if let Some(obj) = value.as_object_mut() {
        obj.remove("config_specs");
    }
}

fn patch_spec_result(spec: &PatchSpec) -> Result<JsonObject, OperationError> {
    let mut map = ok_json(spec)?;
    if let Some(modules) = map.get_mut("modules").and_then(|a| a.as_array_mut()) {
        for module in modules {
            strip_config_specs(module);
        }
    }
    Ok(map)
}

/// Truncates long default values so the definition listing stays compact.
fn compact_default(value: &Value) -> String {
    let mut s = serde_json::to_string(value).unwrap_or_else(|_| "?".into());
    if s.chars().count() > 40 {
        s = format!("{}\u{2026}", s.chars().take(40).collect::<String>());
    }
    s
}

fn definition_line(def: &ModuleDefinition) -> String {
    let title = def.title.as_deref().unwrap_or("-");
    let category = def.category.as_deref().unwrap_or("-");
    let description = def
        .description
        .as_deref()
        .and_then(|d| d.lines().next())
        .unwrap_or("")
        .trim();
    let inputs = def
        .inputs
        .as_deref()
        .map(|p| p.join(","))
        .unwrap_or_default();
    let outputs = def
        .outputs
        .as_deref()
        .map(|p| p.join(","))
        .unwrap_or_default();
    let configs = def
        .configs
        .iter()
        .flatten()
        .filter(|(_, spec)| !spec.hidden && !spec.readonly)
        .map(|(key, spec)| {
            format!(
                "{key}:{}={}",
                spec.type_.as_deref().unwrap_or("any"),
                compact_default(&spec.value)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{} | {title} ({category}) | {description} | in: {inputs} | out: {outputs} | configs: {configs}",
        def.name
    )
}

/// Rejects global config keys: secrets live in the application settings and
/// must never be written onto a module instance. Global configs belong to the
/// definition, so this check never needs a live spec.
fn reject_global_config_keys<'a>(
    def: &ModuleDefinition,
    keys: impl Iterator<Item = &'a String>,
) -> Result<(), String> {
    for key in keys {
        if def
            .global_configs
            .as_ref()
            .is_some_and(|g| g.contains_key(key))
        {
            return Err(format!(
                "\"{key}\" is a GLOBAL configuration of {}. Global configs (API keys, tokens, secrets) \
                 are set by the user in the application settings and must never be set on a module instance.",
                def.name
            ));
        }
    }
    Ok(())
}

/// Checks candidate config keys against a module definition and, when the
/// instance already exists, against its live spec.
///
/// Modules may generate `c0`..`c(n-1)` from their `n` config in
/// `new()` / `configs_changed()`, so the definition alone does not know which
/// keys an instance accepts; `live` is the authority whenever it is
/// available. Keys starting with `_` are the stale keys parked by
/// [`ModuleDefinition::reconcile_spec`] and are never settable.
pub(super) fn validate_config_keys<'a>(
    def: &ModuleDefinition,
    live: Option<&ModuleSpec>,
    keys: impl Iterator<Item = &'a String>,
) -> Result<(), String> {
    let keys: Vec<&String> = keys.collect();
    reject_global_config_keys(def, keys.iter().copied())?;

    let live_keys: Option<Vec<&str>> = live.and_then(|spec| {
        let config_specs = spec.config_specs.as_ref();
        let configs = spec.configs.as_ref();
        if config_specs.is_none() && configs.is_none() {
            return None;
        }
        let mut merged: Vec<&str> = Vec::new();
        for key in config_specs
            .into_iter()
            .flat_map(|cs| cs.keys())
            .chain(configs.into_iter().flat_map(|c| c.keys()))
        {
            if !merged.contains(&key.as_str()) {
                merged.push(key);
            }
        }
        Some(merged)
    });

    let valid_list = || {
        let valid: Vec<&str> = match &live_keys {
            Some(live_keys) => live_keys.clone(),
            None => def
                .configs
                .iter()
                .flatten()
                .map(|(k, _)| k.as_str())
                .collect(),
        };
        valid
            .into_iter()
            .filter(|k| !k.starts_with('_'))
            .collect::<Vec<_>>()
            .join(", ")
    };

    for key in keys {
        if key.starts_with('_') {
            return Err(format!(
                "Config \"{key}\" of {} is reserved: keys starting with \"_\" hold values parked by a \
                 definition change and cannot be set. Valid configs: [{}]",
                def.name,
                valid_list()
            ));
        }
        let known = match &live_keys {
            Some(live_keys) => live_keys.contains(&key.as_str()),
            None => def.configs.as_ref().is_some_and(|c| c.contains_key(key)),
        };
        if !known {
            return Err(format!(
                "Unknown config \"{key}\" for {}. Valid configs: [{}]",
                def.name,
                valid_list()
            ));
        }
    }
    Ok(())
}

fn json_to_value(key: &str, value: JsonValue) -> Result<Value, String> {
    serde_json::from_value(value).map_err(|e| format!("Invalid value for config \"{key}\": {e}"))
}

impl Operations {
    pub(super) async fn list_module_definitions(&self) -> Result<String, OperationError> {
        let defs = self.ma.get_module_definitions();
        let mut lines = vec![
            "Format: def_name | Title (Category) | description | in: input_ports | out: output_ports | configs: key:type=default, ...".to_string(),
            String::new(),
        ];
        lines.extend(defs.values().map(definition_line));
        Ok(lines.join("\n"))
    }

    fn definition(&self, name: &str) -> Result<ModuleDefinition, OperationError> {
        self.ma.get_module_definition(name).ok_or_else(|| {
            OperationError::new(format!(
                "Unknown module definition \"{name}\". Use list_module_definitions to see available definitions."
            ))
        })
    }

    pub(super) async fn get_module_definition(
        &self,
        p: GetModuleDefinitionParams,
    ) -> Result<JsonObject, OperationError> {
        ok_json(&self.definition(&p.def_name)?)
    }

    pub(super) async fn list_patches(&self) -> Result<ListPatchesResponse, OperationError> {
        let patches = self
            .ma
            .get_patch_infos()
            .await
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|e| OperationError::new(format!("Failed to serialize result: {e}")))?;
        Ok(ListPatchesResponse { patches })
    }

    pub(super) async fn create_patch(
        &self,
        p: CreatePatchParams,
    ) -> Result<CreatePatchResponse, OperationError> {
        validate_patch_name(&p.name)?;
        match self.ma.new_patch_with_name(p.name) {
            Ok(id) => Ok(CreatePatchResponse { patch_id: id }),
            Err(e) => Err(OperationError::new(patch_error_text(e))),
        }
    }

    pub(super) async fn get_patch_spec(
        &self,
        p: PatchIdParams,
    ) -> Result<JsonObject, OperationError> {
        match self.ma.get_patch_spec(&p.patch_id).await {
            Some(spec) => patch_spec_result(&spec),
            None => Err(OperationError::new(format!(
                "Patch \"{}\" not found. Use list_patches to see open patches.",
                p.patch_id
            ))),
        }
    }

    pub(super) async fn add_module(
        &self,
        p: AddModuleParams,
    ) -> Result<JsonObject, OperationError> {
        let def = self.definition(&p.def_name)?;
        if let Some(configs) = &p.configs {
            reject_global_config_keys(&def, configs.keys())?;
        }

        // Configs the definition declares go into the spec the module is built
        // from. The rest may still be valid - a module can generate
        // configs from `n` in new() - so they are applied and validated once
        // the instance exists. Values are converted up front either way, so a
        // type error fails before anything is created.
        let mut spec = def.to_spec();
        let mut deferred: Vec<(String, Value)> = Vec::new();
        if let Some(configs) = p.configs {
            for (key, value) in configs {
                let value = json_to_value(&key, value)?;
                match spec.configs.as_mut() {
                    Some(spec_configs) if spec_configs.contains_key(&key) => {
                        spec_configs.set(key, value);
                    }
                    _ => deferred.push((key, value)),
                }
            }
        }
        for (key, value) in [
            ("x", p.x),
            ("y", p.y),
            ("width", p.width),
            ("height", p.height),
        ] {
            if let Some(value) = value {
                spec.extensions.insert(key.into(), serde_json::json!(value));
            }
        }

        let patch_id = p.patch_id.clone();
        let module_id = self.ma.add_module(p.patch_id, spec).await?;

        let mut warning = None;
        if !deferred.is_empty() {
            let constructed = self.ma.get_module_spec(&module_id).await;
            let validated = match &constructed {
                Some(constructed) => validate_config_keys(
                    &def,
                    Some(constructed),
                    deferred.iter().map(|(key, _)| key),
                ),
                None => Err(format!(
                    "Module \"{module_id}\" vanished right after it was added"
                )),
            };
            if let Err(e) = validated {
                let mut message = format!(
                    "{e}\nSome modules derive extra configs and ports from another config (e.g. \"n\"). \
                     Set that config when adding the module, then read the returned spec for the keys \
                     it generated."
                );
                if let Err(rollback) = self.ma.remove_module(&patch_id, &module_id).await {
                    log::warn!("Failed to roll back module {module_id}: {rollback}");
                    message.push_str(&format!(
                        "\nRolling the module back failed, so it remains in the patch as \"{module_id}\": {rollback}"
                    ));
                    return Err(OperationError::partial(message));
                }
                return Err(OperationError::new(message));
            }

            let mut merged: ModuleConfigs = constructed
                .and_then(|spec| spec.configs)
                .unwrap_or_default();
            for (key, value) in deferred {
                merged.set(key, value);
            }
            // A config error here is reported by a module that has already
            // committed the new values, so the module stays and the error is a
            // warning on the created spec.
            if let Err(e) = self.ma.set_module_configs(module_id.clone(), merged).await {
                warning = Some(format!(
                    "Module created, but applying configs reported: {e}"
                ));
            }
        }

        match self.ma.get_module_spec(&module_id).await {
            Some(created) => {
                let mut value = match serde_json::to_value(&created) {
                    Ok(v) => v,
                    Err(e) => {
                        return Err(OperationError::partial(format!(
                            "Failed to serialize module spec {module_id}: {e}"
                        )));
                    }
                };
                strip_config_specs(&mut value);
                if let Some(warning) = warning
                    && let Some(object) = value.as_object_mut()
                {
                    object.insert("warning".into(), JsonValue::String(warning));
                }
                ok_json(&value)
            }
            None => ok_json(&serde_json::json!({ "module_id": module_id })),
        }
    }

    // A module may reject a config in configs_changed after storing it.
    // Compare the live spec on the error path instead of assuming rollback.
    async fn edit_error(&self, before: &ModuleSpec, error: Error) -> OperationError {
        let changed = self
            .ma
            .get_module_spec(&before.id)
            .await
            .is_some_and(|after| {
                serde_json::to_value(before).ok() != serde_json::to_value(after).ok()
            });
        OperationError {
            message: error.to_string(),
            partial: changed,
        }
    }

    pub(super) async fn update_module_spec(
        &self,
        p: UpdateModuleSpecParams,
    ) -> Result<String, OperationError> {
        let patch = p.patch;
        if patch.contains_key("id") || patch.contains_key("def_name") {
            return Err(OperationError::new(
                "\"id\" and \"def_name\" cannot be changed",
            ));
        }

        let Some(current) = self.ma.get_module_spec(&p.module_id).await else {
            return Err(OperationError::new(
                missing_module_text(&self.ma, "Module", &p.module_id).await,
            ));
        };
        if let Some(configs_patch) = patch.get("configs") {
            let JsonValue::Object(configs_patch) = configs_patch else {
                return Err(OperationError::new("\"configs\" must be a JSON object"));
            };
            if let Some(def) = self.ma.get_module_definition(&current.def_name) {
                validate_config_keys(&def, Some(&current), configs_patch.keys())?;
            }
        }

        match self
            .ma
            .update_module_spec(&p.module_id, &JsonValue::Object(patch))
            .await
        {
            Ok(()) => Ok("Module spec updated".into()),
            Err(e) => Err(self.edit_error(&current, e).await),
        }
    }

    pub(super) async fn set_module_configs(
        &self,
        p: SetModuleConfigsParams,
    ) -> Result<String, OperationError> {
        let Some(current) = self.ma.get_module_spec(&p.module_id).await else {
            return Err(OperationError::new(
                missing_module_text(&self.ma, "Module", &p.module_id).await,
            ));
        };
        if let Some(def) = self.ma.get_module_definition(&current.def_name) {
            validate_config_keys(&def, Some(&current), p.configs.keys())?;
        }

        let mut merged: ModuleConfigs = current.configs.clone().unwrap_or_default();
        for (key, value) in p.configs {
            let value = json_to_value(&key, value)?;
            merged.set(key, value);
        }

        match self.ma.set_module_configs(p.module_id, merged).await {
            Ok(()) => Ok("Module configs updated".into()),
            Err(e) => Err(self.edit_error(&current, e).await),
        }
    }

    pub(super) async fn remove_module(
        &self,
        p: RemoveModuleParams,
    ) -> Result<String, OperationError> {
        self.ma.remove_module(&p.patch_id, &p.module_id).await?;
        Ok("Module removed".into())
    }

    pub(super) async fn add_connection(
        &self,
        p: ConnectionParams,
    ) -> Result<String, OperationError> {
        let Some(source_spec) = self.ma.get_module_spec(&p.source).await else {
            return Err(OperationError::new(
                missing_module_text(&self.ma, "Source module", &p.source).await,
            ));
        };
        let Some(target_spec) = self.ma.get_module_spec(&p.target).await else {
            return Err(OperationError::new(
                missing_module_text(&self.ma, "Target module", &p.target).await,
            ));
        };

        let outputs = source_spec.outputs.unwrap_or_default();
        if p.source_handle != "err" && !outputs.contains(&p.source_handle) {
            return Err(OperationError::new(format!(
                "Invalid source_handle \"{}\" for module {} ({}). Valid source handles: [{}] or \"err\".",
                p.source_handle,
                p.source,
                source_spec.def_name,
                outputs.join(", ")
            )));
        }

        let inputs = target_spec.inputs.unwrap_or_default();
        let config_keys: Vec<String> = target_spec
            .configs
            .as_ref()
            .map(|c| c.keys().cloned().collect())
            .unwrap_or_default();
        let target_valid = match p.target_handle.strip_prefix("config:") {
            Some(key) => config_keys.iter().any(|k| k == key),
            None => inputs.contains(&p.target_handle),
        };
        if !target_valid {
            let config_handles = config_keys
                .iter()
                .map(|k| format!("config:{k}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(OperationError::new(format!(
                "Invalid target_handle \"{}\" for module {} ({}). Valid target handles: [{}] or [{}].",
                p.target_handle,
                p.target,
                target_spec.def_name,
                inputs.join(", "),
                config_handles
            )));
        }

        let connection = ConnectionSpec {
            source: p.source,
            source_handle: p.source_handle,
            target: p.target,
            target_handle: p.target_handle,
            ..Default::default()
        };
        self.ma.add_connection(&p.patch_id, connection).await?;
        Ok("Connection added".into())
    }

    pub(super) async fn remove_connection(
        &self,
        p: ConnectionParams,
    ) -> Result<String, OperationError> {
        let connection = ConnectionSpec {
            source: p.source,
            source_handle: p.source_handle,
            target: p.target,
            target_handle: p.target_handle,
            ..Default::default()
        };
        self.ma.remove_connection(&p.patch_id, &connection).await?;
        Ok("Connection removed".into())
    }

    pub(super) async fn save_patch(&self, p: SavePatchParams) -> Result<String, OperationError> {
        let Some(patches_dir) = &self.patches_dir else {
            return Err(OperationError::new(
                "Saving is unavailable: this MCP server was started without a patches directory.",
            ));
        };

        let current_name = self
            .ma
            .get_patch_info(&p.patch_id)
            .await
            .and_then(|info| info.name);
        let Some(name) = p.name.or(current_name.clone()) else {
            return Err(OperationError::new(
                "Patch has no name; pass the \"name\" parameter to save it.",
            ));
        };
        validate_patch_name(&name)?;
        let renamed_from = match &current_name {
            Some(old) if old != &name => Some(old.clone()),
            _ => None,
        };
        if renamed_from.is_some()
            && let Err(e) = self.ma.rename_patch(&p.patch_id, name.clone()).await
        {
            return Err(OperationError::new(patch_error_text(e)));
        }

        let save_error = |message: String| {
            if renamed_from.is_some() {
                OperationError::partial(format!("Patch renamed to \"{name}\". {message}"))
            } else {
                OperationError::new(message)
            }
        };
        let path = patches_dir.join(format!("{name}.json"));
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Err(save_error(format!("Failed to create patch directory: {e}")));
        }
        let path_str = path.to_string_lossy().to_string();
        match self.ma.save_patch(&p.patch_id, &path_str).await {
            Ok(()) => {
                // A rename-on-save is a move: drop the old file so the two
                // names cannot diverge.
                if let Some(old_name) = renamed_from {
                    let old_path = patches_dir.join(format!("{old_name}.json"));
                    if old_path.exists()
                        && let Err(e) = std::fs::remove_file(&old_path)
                    {
                        log::warn!(
                            "Failed to remove old patch file {}: {e}",
                            old_path.display()
                        );
                    }
                }
                Ok(format!("Saved patch \"{name}\""))
            }
            Err(e) => Err(save_error(e.to_string())),
        }
    }

    pub(super) async fn start_patch(&self, p: PatchIdParams) -> Result<String, OperationError> {
        self.ma.start_patch(&p.patch_id).await?;
        Ok("Patch started".into())
    }

    pub(super) async fn stop_patch(&self, p: PatchIdParams) -> Result<String, OperationError> {
        self.ma.stop_patch(&p.patch_id).await?;
        Ok("Patch stopped".into())
    }

    pub(super) async fn write_channel(
        &self,
        p: WriteChannelParams,
    ) -> Result<String, OperationError> {
        let value: Value = match serde_json::from_value(p.value) {
            Ok(v) => v,
            Err(e) => return Err(OperationError::new(format!("Invalid value: {e}"))),
        };
        self.ma
            .write_channel(&ChannelKey::global(p.channel), ModuleContext::new(), value)
            .await;
        Ok("Input written".into())
    }

    pub(super) async fn get_module_errors(
        &self,
        p: GetModuleErrorsParams,
    ) -> Result<GetModuleErrorsResponse, OperationError> {
        let since_seq = p.since_seq.unwrap_or(0);
        let errors = self.ring.collect_errors(
            p.patch_id.as_deref(),
            since_seq,
            p.limit.unwrap_or(DEFAULT_POLL_LIMIT),
        );
        // The cursor is the seq of the last record actually returned, not
        // a global counter read: a record whose seq is already allocated
        // but not yet pushed would otherwise be skipped forever by the
        // next poll.
        let latest_seq = errors.last().map_or(since_seq, |r| r.seq);
        Ok(GetModuleErrorsResponse {
            latest_seq,
            dropped: self.ring.dropped(),
            errors,
        })
    }

    pub(super) async fn get_external_outputs(
        &self,
        p: GetExternalOutputsParams,
    ) -> Result<GetExternalOutputsResponse, OperationError> {
        let since_seq = p.since_seq.unwrap_or(0);
        let outputs = self.ring.collect_outputs(
            p.channel.as_deref(),
            since_seq,
            p.limit.unwrap_or(DEFAULT_POLL_LIMIT),
        );
        let latest_seq = outputs.last().map_or(since_seq, |r| r.seq);
        // OutputRecord carries an Value, which has no JsonSchema, so
        // records are pre-serialized and typed as plain JSON in the schema.
        let outputs = outputs
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| OperationError::new(format!("Failed to serialize output record: {e}")))?;
        Ok(GetExternalOutputsResponse {
            latest_seq,
            dropped: self.ring.dropped(),
            outputs,
        })
    }
}
