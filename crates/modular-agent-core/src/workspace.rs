//! A workspace: a directory a host runs patches from, and the settings that
//! apply there.
//!
//! ```text
//! ~/.modular_agent/       # the user's config directory (MA_CONFIG_DIR moves it)
//!   settings.json         # user settings: the base for every workspace
//!
//! <workspace>/            # any directory; relative paths in patches resolve here
//!   .modular_agent/
//!     settings.json       # workspace settings: override the user's key by key
//!     patches/            # patch JSON files; '/' in a patch name is a subdirectory
//!     mcp.json            # MCP servers whose tools the patches can call
//!     saved/              # values the modules of the patches keep across restarts
//! ```
//!
//! Settings come from up to three places, each overriding the one before it:
//! the user's `settings.json`, the workspace's, and the settings a host was
//! given on its command line. The home directory is a workspace like any
//! other; its `.modular_agent/` is the user's config directory, so there the
//! user and workspace settings are one file.
//!
//! The desktop app and the `ma` CLI open the same layout with the same rules,
//! so a workspace built in the editor runs unchanged under `ma serve`.

use std::fmt;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::config::ModuleConfigs;
use crate::env::CONFIG_DIR_NAME;
use crate::error::{Error, Result};
use crate::modular_agent::ModularAgent;
use crate::patch::validate_patch_name;
use crate::value::Value;

const SETTINGS_FILE: &str = "settings.json";
const PATCHES_DIR: &str = "patches";
const MCP_FILE: &str = "mcp.json";
const SAVED_DIR: &str = "saved";

/// The contents of a `settings.json`. Every source uses this one schema.
///
/// Values are kept as written, `${VAR}` references included, so saving never
/// writes a secret resolved from the environment back to the file.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Global configs: `{def_name: {key: value}}`. A higher source overrides
    /// a lower one key by key.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub modules: IndexMap<String, IndexMap<String, JsonValue>>,

    /// The built-in MCP server. A higher source overrides a lower one field
    /// by field.
    #[serde(default, skip_serializing_if = "McpServerSettings::is_empty")]
    pub mcp_server: McpServerSettings,

    /// Names of the patches to open and start when the workspace is loaded.
    /// They name files in the `patches/` next to this `settings.json`, so only
    /// the opened workspace's own settings are read for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_start_patches: Vec<String>,
}

impl Settings {
    /// Reads the value of a `--settings` option: a JSON object, or the path
    /// of a file holding one.
    pub fn from_arg(arg: &str) -> Result<Self> {
        let settings: Self = if arg.trim_start().starts_with('{') {
            serde_json::from_str(arg)
                .map_err(|e| Error::JsonParseError(format!("--settings: {e}")))?
        } else {
            read_settings(Path::new(arg))?.ok_or_else(|| {
                Error::IoError(format!("--settings: {arg} is not a file or a JSON object"))
            })?
        };
        if !settings.auto_start_patches.is_empty() {
            return Err(Error::InvalidConfig(
                "--settings: auto_start_patches belongs to a workspace's settings.json".into(),
            ));
        }
        Ok(settings)
    }
}

/// Settings of the built-in MCP server. A field left out falls through to the
/// next source, and to the host's default after the last.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,

    /// Bearer token clients must send. `${VAR}` is allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl McpServerSettings {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Where a setting comes from, lowest precedence first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsSource {
    /// `settings.json` in the user's config directory.
    User,
    /// `.modular_agent/settings.json` in the workspace.
    Workspace,
    /// Settings the host was started with. Never written to a file.
    CommandLine,
}

impl fmt::Display for SettingsSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::User => "user settings",
            Self::Workspace => "workspace settings",
            Self::CommandLine => "--settings",
        })
    }
}

/// A global config entry that [`Workspace::apply_global_configs`] skipped,
/// and the settings it was read from.
///
/// Whether these are fatal is up to the host: a headless runner should refuse
/// to start, since nobody would notice a setting that silently does nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceWarning {
    pub source: SettingsSource,
    pub kind: WarningKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarningKind {
    /// No registered module definition has this name.
    UnknownModule { def_name: String },
    /// The module definition has no global config with this key.
    UnknownConfig { def_name: String, key: String },
    /// The value references an environment variable that is not set.
    UndefinedVariable {
        def_name: String,
        key: String,
        var: String,
    },
    /// The value could not be converted to a config value.
    InvalidValue {
        def_name: String,
        key: String,
        message: String,
    },
}

impl fmt::Display for WorkspaceWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.source, self.kind)
    }
}

impl fmt::Display for WarningKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WarningKind::UnknownModule { def_name } => {
                write!(f, "unknown module definition \"{def_name}\"")
            }
            WarningKind::UnknownConfig { def_name, key } => {
                write!(f, "{def_name}: unknown global config \"{key}\"")
            }
            WarningKind::UndefinedVariable { def_name, key, var } => {
                write!(f, "{def_name}.{key}: environment variable {var} is not set")
            }
            WarningKind::InvalidValue {
                def_name,
                key,
                message,
            } => write!(f, "{def_name}.{key}: {message}"),
        }
    }
}

/// How to open a workspace.
#[derive(Debug, Default, Clone)]
pub struct OpenOptions {
    /// The user's config directory, normally [`crate::user_config_dir`].
    /// `None` opens the workspace without user settings.
    pub config_dir: Option<PathBuf>,
    /// Settings from the command line. They win over every file.
    pub overrides: Option<Settings>,
}

#[derive(Debug, Clone)]
struct Layer {
    source: SettingsSource,
    /// The file the settings are read from and saved to; `None` for the
    /// command line.
    path: Option<PathBuf>,
    settings: Settings,
}

/// A workspace directory and the settings in effect there.
#[derive(Debug, Clone)]
pub struct Workspace {
    dir: PathBuf,
    /// Lowest precedence first.
    layers: Vec<Layer>,
    /// Index of the layer read from this workspace's own `settings.json`.
    own: usize,
}

impl Workspace {
    /// Opens the workspace at `dir`.
    ///
    /// A missing `settings.json` means default settings. Fails when `dir` is
    /// not a directory, or when a `settings.json` is not valid JSON or has
    /// keys the schema does not know.
    pub fn open(dir: impl Into<PathBuf>, options: OpenOptions) -> Result<Self> {
        let dir = dir.into();
        if !dir.is_dir() {
            return Err(Error::IoError(format!(
                "workspace {} is not a directory",
                dir.display()
            )));
        }
        let own_dir = dir.join(CONFIG_DIR_NAME);

        let mut layers = Vec::new();
        let mut own_source = SettingsSource::Workspace;
        if let Some(config_dir) = options.config_dir {
            if same_dir(&config_dir, &own_dir) {
                // The home directory opened as a workspace: one file is both.
                own_source = SettingsSource::User;
            } else {
                layers.push(Layer::read(
                    SettingsSource::User,
                    config_dir.join(SETTINGS_FILE),
                )?);
            }
        }
        let own = layers.len();
        layers.push(Layer::read(own_source, own_dir.join(SETTINGS_FILE))?);
        if let Some(settings) = options.overrides {
            layers.push(Layer {
                source: SettingsSource::CommandLine,
                path: None,
                settings,
            });
        }
        Ok(Self { dir, layers, own })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The workspace's `.modular_agent` directory. It exists once something
    /// has been saved to the workspace.
    pub fn config_dir(&self) -> PathBuf {
        self.dir.join(CONFIG_DIR_NAME)
    }

    pub fn patches_dir(&self) -> PathBuf {
        self.config_dir().join(PATCHES_DIR)
    }

    /// Where the workspace keeps the saved values of its patches' modules:
    /// the directory of the [`DirSavedStore`](crate::DirSavedStore) a host
    /// gives to [`ModularAgent::set_saved_store`]. It exists once a value
    /// has been written.
    pub fn saved_dir(&self) -> PathBuf {
        self.config_dir().join(SAVED_DIR)
    }

    /// The workspace's `mcp.json`, whether or not it exists.
    pub fn mcp_json_path(&self) -> PathBuf {
        self.config_dir().join(MCP_FILE)
    }

    /// The file a patch name maps to; see [`patch_file`].
    pub fn patch_path(&self, name: &str) -> Result<PathBuf> {
        patch_file(&self.patches_dir(), name)
    }

    /// Opens the named patch, or returns its id if a patch with that name is
    /// already loaded.
    pub async fn open_patch(&self, ma: &ModularAgent, name: &str) -> Result<String> {
        if let Some(id) = ma.find_patch_id_by_name(name) {
            return Ok(id);
        }
        let path = self.patch_path(name)?;
        ma.open_patch_from_file(&path.to_string_lossy(), Some(name.to_string()))
            .await
    }

    /// The sources in effect, lowest precedence first.
    pub fn sources(&self) -> impl Iterator<Item = SettingsSource> + '_ {
        self.layers.iter().map(|layer| layer.source)
    }

    /// The source read from this workspace's own `settings.json`:
    /// [`SettingsSource::Workspace`], or [`SettingsSource::User`] when the
    /// workspace's `.modular_agent` is the user's config directory.
    pub fn own_source(&self) -> SettingsSource {
        self.layers[self.own].source
    }

    /// The settings as written in one source.
    pub fn settings(&self, source: SettingsSource) -> Option<&Settings> {
        self.layer(source).map(|layer| &layer.settings)
    }

    /// The file a source is read from and saved to.
    pub fn settings_path(&self, source: SettingsSource) -> Option<&Path> {
        self.layer(source)?.path.as_deref()
    }

    /// The settings of a source that can be saved. Fails for the command line
    /// and for a source this workspace does not have.
    pub fn settings_mut(&mut self, source: SettingsSource) -> Result<&mut Settings> {
        self.layers
            .iter_mut()
            .find(|layer| layer.source == source && layer.path.is_some())
            .map(|layer| &mut layer.settings)
            .ok_or_else(|| Error::InvalidConfig(format!("{source} cannot be changed here")))
    }

    /// Sets one global config in `source`, or removes it with `None` so the
    /// value falls through to a lower source or the definition's default.
    pub fn set_module_config(
        &mut self,
        source: SettingsSource,
        def_name: &str,
        key: &str,
        value: Option<JsonValue>,
    ) -> Result<()> {
        let modules = &mut self.settings_mut(source)?.modules;
        match value {
            Some(value) => {
                modules
                    .entry(def_name.to_string())
                    .or_default()
                    .insert(key.to_string(), value);
            }
            None => {
                if let Some(entries) = modules.get_mut(def_name) {
                    entries.shift_remove(key);
                    if entries.is_empty() {
                        modules.shift_remove(def_name);
                    }
                }
            }
        }
        Ok(())
    }

    /// The MCP server settings in effect: each field from the highest source
    /// that sets it. The token is as written, `${VAR}` unexpanded.
    pub fn mcp_server(&self) -> McpServerSettings {
        let mut merged = McpServerSettings::default();
        for layer in &self.layers {
            let mcp = &layer.settings.mcp_server;
            if mcp.enabled.is_some() {
                merged.enabled = mcp.enabled;
            }
            if mcp.port.is_some() {
                merged.port = mcp.port;
            }
            if mcp.token.is_some() {
                merged.token.clone_from(&mcp.token);
            }
        }
        merged
    }

    /// The patches this workspace starts automatically.
    pub fn auto_start_patches(&self) -> &[String] {
        &self.layers[self.own].settings.auto_start_patches
    }

    /// Save with [`Workspace::save`] and [`Workspace::own_source`].
    pub fn auto_start_patches_mut(&mut self) -> &mut Vec<String> {
        &mut self.layers[self.own].settings.auto_start_patches
    }

    /// Writes one source back to its `settings.json`, creating the directory
    /// on the first save.
    pub fn save(&self, source: SettingsSource) -> Result<()> {
        let layer = self.layer(source);
        let Some((layer, path)) = layer.and_then(|layer| Some((layer, layer.path.as_ref()?)))
        else {
            return Err(Error::InvalidConfig(format!("{source} cannot be saved")));
        };
        let io_error = |e: std::io::Error| Error::IoError(format!("{}: {e}", path.display()));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let json = serde_json::to_string_pretty(&layer.settings)
            .map_err(|e| Error::SerializationError(e.to_string()))?;
        std::fs::write(path, json).map_err(io_error)
    }

    /// Sets every definition's global configs from the settings in effect,
    /// expanding `${VAR}` from the environment. A config no source sets goes
    /// back to its default. Entries that cannot be applied are skipped and
    /// returned.
    pub fn apply_global_configs(&self, ma: &ModularAgent) -> Vec<WorkspaceWarning> {
        self.apply_global_configs_with(ma, |var| std::env::var(var).ok())
    }

    fn apply_global_configs_with(
        &self,
        ma: &ModularAgent,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Vec<WorkspaceWarning> {
        let defs = ma.get_module_definitions();
        let mut effective = self.effective_modules();
        let mut warnings = Vec::new();

        for (def_name, def) in &defs {
            let Some(specs) = &def.global_configs else {
                continue;
            };
            // Start from the defaults: set_global_configs only adds and
            // replaces, so a key removed from the settings would otherwise
            // keep its old value.
            let mut configs: ModuleConfigs = specs
                .iter()
                .map(|(key, spec)| (key.clone(), spec.value.clone()))
                .collect();
            // Only the winning value is expanded, so a variable referenced by
            // an overridden one does not have to be set.
            for (key, (source, raw)) in effective
                .shift_remove(def_name.as_str())
                .unwrap_or_default()
            {
                let kind = if !specs.contains_key(key) {
                    WarningKind::UnknownConfig {
                        def_name: def_name.clone(),
                        key: key.to_string(),
                    }
                } else {
                    match expand_json(raw, &lookup) {
                        Err(var) => WarningKind::UndefinedVariable {
                            def_name: def_name.clone(),
                            key: key.to_string(),
                            var,
                        },
                        Ok(expanded) => match Value::from_json(expanded) {
                            Ok(value) => {
                                configs.set(key.to_string(), value);
                                continue;
                            }
                            Err(e) => WarningKind::InvalidValue {
                                def_name: def_name.clone(),
                                key: key.to_string(),
                                message: e.to_string(),
                            },
                        },
                    }
                };
                warnings.push(WorkspaceWarning { source, kind });
            }
            ma.set_global_configs(def_name.clone(), configs);
        }

        // What is left names no definition with global configs.
        for def_name in effective.keys() {
            let source = self
                .layers
                .iter()
                .rev()
                .find(|layer| layer.settings.modules.contains_key(*def_name))
                .map_or(self.own_source(), |layer| layer.source);
            warnings.push(WorkspaceWarning {
                source,
                kind: WarningKind::UnknownModule {
                    def_name: def_name.to_string(),
                },
            });
        }
        warnings
    }

    /// `modules` of every source merged: each key from the highest source
    /// that sets it.
    fn effective_modules(&self) -> IndexMap<&str, IndexMap<&str, (SettingsSource, &JsonValue)>> {
        let mut merged: IndexMap<&str, IndexMap<&str, _>> = IndexMap::new();
        for layer in &self.layers {
            for (def_name, entries) in &layer.settings.modules {
                let merged_entries = merged.entry(def_name.as_str()).or_default();
                for (key, value) in entries {
                    merged_entries.insert(key.as_str(), (layer.source, value));
                }
            }
        }
        merged
    }

    /// Opens and starts every patch in `auto_start_patches`. Keeps going past
    /// failures and returns them with the patch name.
    pub async fn auto_start(&self, ma: &ModularAgent) -> Vec<(String, Error)> {
        let mut failures = Vec::new();
        for name in self.auto_start_patches() {
            let result = match self.open_patch(ma, name).await {
                Ok(id) => ma.start_patch(&id).await,
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                failures.push((name.clone(), e));
            }
        }
        failures
    }

    fn layer(&self, source: SettingsSource) -> Option<&Layer> {
        self.layers.iter().find(|layer| layer.source == source)
    }
}

impl Layer {
    fn read(source: SettingsSource, path: PathBuf) -> Result<Self> {
        Ok(Self {
            source,
            settings: read_settings(&path)?.unwrap_or_default(),
            path: Some(path),
        })
    }
}

/// `None` when the file does not exist.
fn read_settings(path: &Path) -> Result<Option<Settings>> {
    match std::fs::read_to_string(path) {
        Ok(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| Error::JsonParseError(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::IoError(format!("{}: {e}", path.display()))),
    }
}

/// Whether two paths name the same directory. Neither has to exist: a new
/// user has no `~/.modular_agent` yet.
fn same_dir(a: &Path, b: &Path) -> bool {
    let resolve = |path: &Path| path.canonicalize().or_else(|_| std::path::absolute(path));
    matches!((resolve(a), resolve(b)), (Ok(a), Ok(b)) if a == b)
}

/// The file a patch name maps to under `patches_dir`: `/` separates folders,
/// and `.json` is appended (not substituted, so `v1.2` maps to `v1.2.json`).
pub fn patch_file(patches_dir: &Path, name: &str) -> Result<PathBuf> {
    validate_patch_name(name)?;
    let mut path = patches_dir.to_path_buf();
    path.extend(name.split('/'));
    path.as_mut_os_string().push(".json");
    Ok(path)
}

/// Expands `${VAR}` in every string inside `value`. Returns the name of the
/// first undefined variable on failure.
fn expand_json(
    value: &JsonValue,
    lookup: &impl Fn(&str) -> Option<String>,
) -> std::result::Result<JsonValue, String> {
    Ok(match value {
        JsonValue::String(s) => JsonValue::String(crate::env::expand_vars(s, lookup)?),
        JsonValue::Array(items) => JsonValue::Array(
            items
                .iter()
                .map(|v| expand_json(v, lookup))
                .collect::<std::result::Result<_, _>>()?,
        ),
        JsonValue::Object(map) => JsonValue::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), expand_json(v, lookup)?)))
                .collect::<std::result::Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::ModuleDefinition;
    use serde_json::json;

    fn lookup(var: &str) -> Option<String> {
        match var {
            "TOKEN" => Some("secret".into()),
            "EMPTY" => Some(String::new()),
            _ => None,
        }
    }

    /// A workspace directory and a separate user config directory, each with
    /// the given `settings.json`.
    fn layered(user: &str, workspace: &str) -> (tempfile::TempDir, tempfile::TempDir) {
        let user_dir = tempfile::tempdir().unwrap();
        std::fs::write(user_dir.path().join(SETTINGS_FILE), user).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let own_dir = ws_dir.path().join(CONFIG_DIR_NAME);
        std::fs::create_dir(&own_dir).unwrap();
        std::fs::write(own_dir.join(SETTINGS_FILE), workspace).unwrap();
        (user_dir, ws_dir)
    }

    fn open(user_dir: &tempfile::TempDir, ws_dir: &tempfile::TempDir) -> Workspace {
        let options = OpenOptions {
            config_dir: Some(user_dir.path().to_path_buf()),
            overrides: None,
        };
        Workspace::open(ws_dir.path(), options).unwrap()
    }

    fn ma_with_def() -> ModularAgent {
        let ma = ModularAgent::new();
        ma.register_module_definition(
            ModuleDefinition::new("test", "ws_def", None)
                .string_global_config("token", "")
                .string_global_config("other", "keep"),
        );
        ma
    }

    #[test]
    fn expands_variables_in_nested_json() {
        assert_eq!(
            expand_json(&json!({"a": ["${TOKEN}", 1], "b": null}), &lookup),
            Ok(json!({"a": ["secret", 1], "b": null}))
        );
    }

    #[test]
    fn patch_path_maps_folders_and_appends_extension() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::open(dir.path(), OpenOptions::default()).unwrap();
        let patches = dir.path().join(CONFIG_DIR_NAME).join("patches");
        assert_eq!(
            ws.patch_path("a/b").unwrap(),
            patches.join("a").join("b.json")
        );
        assert_eq!(ws.patch_path("v1.2").unwrap(), patches.join("v1.2.json"));
        assert!(ws.patch_path("../x").is_err());
    }

    #[test]
    fn open_and_save_settings() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Workspace::open(dir.path(), OpenOptions::default());

        let mut ws = open().unwrap();
        assert_eq!(ws.own_source(), SettingsSource::Workspace);
        assert_eq!(
            ws.settings(SettingsSource::Workspace),
            Some(&Settings::default())
        );
        assert!(ws.settings(SettingsSource::User).is_none());

        ws.set_module_config(
            SettingsSource::Workspace,
            "def",
            "token",
            Some(json!("${TOKEN}")),
        )
        .unwrap();
        ws.auto_start_patches_mut().push("a/b".into());
        // The first save creates .modular_agent.
        ws.save(SettingsSource::Workspace).unwrap();
        let reopened = open().unwrap();
        assert_eq!(
            reopened.settings(SettingsSource::Workspace),
            ws.settings(SettingsSource::Workspace)
        );
        assert_eq!(reopened.auto_start_patches(), ["a/b"]);

        let path = dir.path().join(CONFIG_DIR_NAME).join(SETTINGS_FILE);
        std::fs::write(path, r#"{"auto_start": []}"#).unwrap();
        assert!(open().is_err());

        assert!(Workspace::open(dir.path().join("missing"), OpenOptions::default()).is_err());
    }

    #[test]
    fn workspace_overrides_user_key_by_key() {
        let (user_dir, ws_dir) = layered(
            r#"{
                "modules": { "ws_def": { "token": "user", "other": "user" } },
                "mcp_server": { "enabled": true, "port": 1, "token": "t" },
                "auto_start_patches": ["home_only"]
            }"#,
            r#"{
                "modules": { "ws_def": { "token": "workspace" } },
                "mcp_server": { "port": 2 },
                "auto_start_patches": ["mine"]
            }"#,
        );
        let ws = open(&user_dir, &ws_dir);
        assert_eq!(
            ws.sources().collect::<Vec<_>>(),
            [SettingsSource::User, SettingsSource::Workspace]
        );

        let ma = ma_with_def();
        assert_eq!(ws.apply_global_configs_with(&ma, lookup), []);
        let configs = ma.get_global_configs("ws_def").unwrap();
        assert_eq!(configs.get_string("token").unwrap(), "workspace");
        assert_eq!(configs.get_string("other").unwrap(), "user");

        assert_eq!(
            ws.mcp_server(),
            McpServerSettings {
                enabled: Some(true),
                port: Some(2),
                token: Some("t".into()),
            }
        );
        // The user's list names patches of the home workspace.
        assert_eq!(ws.auto_start_patches(), ["mine"]);
    }

    #[test]
    fn command_line_overrides_files_and_is_not_saved() {
        let (user_dir, ws_dir) = layered(
            r#"{ "mcp_server": { "enabled": true, "port": 1 } }"#,
            r#"{ "modules": { "ws_def": { "token": "workspace" } } }"#,
        );
        let options = OpenOptions {
            config_dir: Some(user_dir.path().to_path_buf()),
            overrides: Some(
                Settings::from_arg(
                    r#"{ "modules": { "ws_def": { "token": "cli" } }, "mcp_server": { "port": 9 } }"#,
                )
                .unwrap(),
            ),
        };
        let mut ws = Workspace::open(ws_dir.path(), options).unwrap();

        let ma = ma_with_def();
        assert_eq!(ws.apply_global_configs_with(&ma, lookup), []);
        let configs = ma.get_global_configs("ws_def").unwrap();
        assert_eq!(configs.get_string("token").unwrap(), "cli");
        assert_eq!(ws.mcp_server().port, Some(9));
        assert_eq!(ws.mcp_server().enabled, Some(true));

        assert!(ws.settings_mut(SettingsSource::CommandLine).is_err());
        assert!(ws.save(SettingsSource::CommandLine).is_err());
        assert!(ws.settings_path(SettingsSource::CommandLine).is_none());
    }

    #[test]
    fn settings_arg_is_json_or_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("debug.json");
        std::fs::write(&path, r#"{ "mcp_server": { "port": 7 } }"#).unwrap();
        let from_file = Settings::from_arg(&path.to_string_lossy()).unwrap();
        assert_eq!(from_file.mcp_server.port, Some(7));
        assert_eq!(
            Settings::from_arg(r#" { "mcp_server": { "port": 7 } }"#).unwrap(),
            from_file
        );

        assert!(Settings::from_arg(&dir.path().join("missing.json").to_string_lossy()).is_err());
        assert!(Settings::from_arg(r#"{ "nope": 1 }"#).is_err());
        assert!(Settings::from_arg(r#"{ "auto_start_patches": ["a"] }"#).is_err());
    }

    #[test]
    fn home_workspace_has_one_source() {
        let home = tempfile::tempdir().unwrap();
        let config_dir = home.path().join(CONFIG_DIR_NAME);
        let open = || {
            let options = OpenOptions {
                config_dir: Some(config_dir.clone()),
                overrides: None,
            };
            Workspace::open(home.path(), options).unwrap()
        };

        // Before the directory exists, and after.
        for _ in 0..2 {
            let mut ws = open();
            assert_eq!(ws.sources().collect::<Vec<_>>(), [SettingsSource::User]);
            assert_eq!(ws.own_source(), SettingsSource::User);
            assert!(ws.settings_mut(SettingsSource::Workspace).is_err());
            ws.auto_start_patches_mut().push("p".into());
            ws.save(SettingsSource::User).unwrap();
        }
        assert_eq!(open().auto_start_patches(), ["p", "p"]);
        assert!(config_dir.join(SETTINGS_FILE).is_file());
    }

    #[test]
    fn removing_a_key_falls_back_to_the_lower_source_then_the_default() {
        let (user_dir, ws_dir) = layered(
            r#"{ "modules": { "ws_def": { "other": "user" } } }"#,
            r#"{ "modules": { "ws_def": { "other": "workspace" } } }"#,
        );
        let mut ws = open(&user_dir, &ws_dir);
        let ma = ma_with_def();
        let other = |ws: &Workspace| {
            assert_eq!(ws.apply_global_configs_with(&ma, lookup), []);
            ma.get_global_configs("ws_def")
                .unwrap()
                .get_string("other")
                .unwrap()
        };
        assert_eq!(other(&ws), "workspace");

        ws.set_module_config(SettingsSource::Workspace, "ws_def", "other", None)
            .unwrap();
        assert_eq!(
            ws.settings(SettingsSource::Workspace)
                .unwrap()
                .modules
                .len(),
            0
        );
        assert_eq!(other(&ws), "user");

        ws.set_module_config(SettingsSource::User, "ws_def", "other", None)
            .unwrap();
        assert_eq!(other(&ws), "keep");
    }

    #[test]
    fn apply_global_configs_reports_skipped_entries() {
        // Parsed from text like settings.json: json! would sort the keys.
        let (user_dir, ws_dir) = layered(
            // Overridden below, so MISSING_TOO does not have to be set.
            r#"{
                "modules": {
                    "ws_def": { "token": "${MISSING_TOO}" },
                    "user_only_def": { "k": "v" }
                }
            }"#,
            r#"{
                "modules": {
                    "ws_def": { "token": "${TOKEN}", "other": "${MISSING}", "nope": 1 },
                    "no_such_def": { "k": "v" }
                }
            }"#,
        );
        let ws = open(&user_dir, &ws_dir);
        let ma = ma_with_def();

        let warnings = ws.apply_global_configs_with(&ma, lookup);

        let configs = ma.get_global_configs("ws_def").unwrap();
        assert_eq!(configs.get_string("token").unwrap(), "secret");
        assert_eq!(configs.get_string("other").unwrap(), "keep");
        let warning = |source, kind| WorkspaceWarning { source, kind };
        assert_eq!(
            warnings,
            vec![
                warning(
                    SettingsSource::Workspace,
                    WarningKind::UndefinedVariable {
                        def_name: "ws_def".into(),
                        key: "other".into(),
                        var: "MISSING".into(),
                    }
                ),
                warning(
                    SettingsSource::Workspace,
                    WarningKind::UnknownConfig {
                        def_name: "ws_def".into(),
                        key: "nope".into(),
                    }
                ),
                warning(
                    SettingsSource::User,
                    WarningKind::UnknownModule {
                        def_name: "user_only_def".into(),
                    }
                ),
                warning(
                    SettingsSource::Workspace,
                    WarningKind::UnknownModule {
                        def_name: "no_such_def".into(),
                    }
                ),
            ]
        );
        assert_eq!(
            warnings[0].to_string(),
            "workspace settings: ws_def.other: environment variable MISSING is not set"
        );
    }
}
