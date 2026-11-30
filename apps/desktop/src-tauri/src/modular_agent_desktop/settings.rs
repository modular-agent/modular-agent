use anyhow::{Context as _, Result, anyhow, bail};
use modular_agent_core::indexmap::IndexMap;
use modular_agent_core::mcp_server::{McpServerConfig, McpServerHandle, mcp_router};
use modular_agent_core::workspace::{OpenOptions, Settings, SettingsSource, Workspace};
use modular_agent_core::{CancellationToken, expand_vars, user_config_dir};
use parking_lot::Mutex;
use rand::RngExt as _;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::{collections::HashMap, net::Ipv4Addr, ops::Not, sync::LazyLock};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_modular_agent::ModularAgentExt;
use tauri_plugin_store::StoreExt;

const SETTINGS_JSON: &str = "settings.json";

const DEFAULT_MCP_SERVER_PORT: u16 = 8765;

pub fn init(app: &AppHandle) -> Result<()> {
    init_core_settings(app)?;
    init_workspace(app)?;
    app.manage(McpServerState::default());
    Ok(())
}

/// Saves the UI settings to the Tauri store. Settings that both apps read
/// (global configs, the MCP server, auto-start) are in the settings.json
/// files the workspace is opened with; see [`save_workspace`].
pub fn save(app: &AppHandle) -> Result<()> {
    let store = app.store(SETTINGS_JSON)?;

    let core_settings = app.state::<Mutex<CoreSettings>>();
    let settings_json;
    {
        let core_settings = core_settings.lock();
        settings_json = serde_json::to_value(&*core_settings)?;
    }
    store.set("core", settings_json);

    Ok(())
}

pub fn quit(_app: &AppHandle) {
    // save(app);
}

// Core Settings

#[derive(Debug, Serialize, Deserialize)]
pub struct CoreSettings {
    #[serde(default, skip_serializing_if = "<&bool>::not")]
    pub autostart: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_mode: Option<String>,

    #[serde(default, skip_serializing_if = "<&bool>::not")]
    pub run_in_background: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut_keys: Option<HashMap<String, String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snap_enabled: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snap_grid_size: Option<u32>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_gap: Option<u32>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_history_length: Option<u32>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_opacity: Option<f64>,
}

impl Default for CoreSettings {
    fn default() -> Self {
        static SHORTCUT_KEYS: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
            let mut map = HashMap::new();
            map.insert("global_shortcut".into(), "".into());
            #[cfg(target_os = "macos")]
            {
                map.insert("fullscreen".into(), "".into()); // macOS has its own fullscreen shortcut (Cmd+Ctrl+F)
            }
            #[cfg(not(target_os = "macos"))]
            {
                map.insert("fullscreen".into(), "F11".into());
            }
            map
        });

        CoreSettings {
            autostart: false,
            color_mode: None,
            run_in_background: false,
            shortcut_keys: Some(SHORTCUT_KEYS.clone()),
            snap_enabled: None,
            snap_grid_size: None,
            grid_gap: None,
            max_history_length: None,
            connection_opacity: None,
        }
    }
}

fn init_core_settings(app: &AppHandle) -> Result<()> {
    let store = app.store(SETTINGS_JSON)?;

    let core_settings: CoreSettings;
    if let Some(store_value) = store.get("core") {
        let mut value = serde_json::to_value(CoreSettings::default())
            .context("Failed to serialize default core settings")?;
        json_merge(&mut value, store_value.clone());

        core_settings = serde_json::from_value(value).unwrap_or_else(|e| {
            log::error!("Failed to load core settings: {}", e);
            CoreSettings::default()
        });
    } else {
        core_settings = CoreSettings::default();
    }

    app.manage(Mutex::new(core_settings));

    Ok(())
}

// Workspace

/// Opens the workspace directory (`app::init_workspace_dir` has created it)
/// with the user's settings under it and `--settings` over it. A settings.json
/// that cannot be read is an error rather than a reset to defaults: the next
/// save would overwrite the hand-written file.
fn init_workspace(app: &AppHandle) -> Result<()> {
    let dir = crate::modular_agent_desktop::app::workspace_dir()?;
    // Relative paths in patches (e.g. data/...) resolve against the workspace,
    // as they do under `ma serve`, whatever directory the app was launched from.
    std::env::set_current_dir(&dir)
        .with_context(|| format!("Failed to enter workspace {}", dir.display()))?;
    let options = OpenOptions {
        config_dir: user_config_dir(),
        overrides: crate::modular_agent_desktop::app::launch_settings(),
    };
    let workspace = Workspace::open(&dir, options)
        .with_context(|| format!("Failed to open workspace {}", dir.display()))?;
    app.manage(Mutex::new(workspace));
    Ok(())
}

/// Writes the workspace's own settings.json (auto-start patches).
pub fn save_workspace(app: &AppHandle) {
    let workspace = app.state::<Mutex<Workspace>>();
    let workspace = workspace.lock();
    if let Err(e) = workspace.save(workspace.own_source()) {
        log::error!("Failed to save workspace settings: {}", e);
    }
}

/// Applies the global configs in effect. Entries that cannot be applied
/// (unknown module or key, unset variable) are logged and skipped: settings
/// written from the UI can keep stale keys after a module is renamed.
pub fn apply_workspace_global_configs(app: &AppHandle) {
    let workspace = app.state::<Mutex<Workspace>>();
    for warning in workspace.lock().apply_global_configs(app.ma()) {
        log::warn!("Settings: {}", warning);
    }
}

/// One setting as each source writes it, so the settings dialog can show
/// where the value in effect comes from and edit one source at a time.
/// Unexpanded: `${VAR}` references show instead of the secrets they stand for.
#[derive(Debug, Default, Serialize)]
pub(crate) struct LayeredValue {
    default: JsonValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command_line: Option<JsonValue>,
}

impl LayeredValue {
    fn new(default: JsonValue) -> Self {
        Self {
            default,
            ..Default::default()
        }
    }

    fn set(&mut self, source: SettingsSource, value: JsonValue) {
        *match source {
            SettingsSource::User => &mut self.user,
            SettingsSource::Workspace => &mut self.workspace,
            SettingsSource::CommandLine => &mut self.command_line,
        } = Some(value);
    }
}

/// `value` of every source that `get` finds one in, over `default`.
fn layered<T: Into<JsonValue>>(
    workspace: &Workspace,
    default: JsonValue,
    get: impl Fn(&Settings) -> Option<T>,
) -> LayeredValue {
    let mut layered = LayeredValue::new(default);
    for source in workspace.sources() {
        if let Some(value) = workspace.settings(source).and_then(&get) {
            layered.set(source, value.into());
        }
    }
    layered
}

#[derive(Debug, Serialize)]
pub(crate) struct SettingsSourceInfo {
    source: SettingsSource,
    /// The settings.json behind the source; none for the command line.
    path: Option<String>,
}

/// The sources in effect, lowest precedence first. The ones with a path can
/// be saved to. In the home directory there is one: the user's settings are
/// the workspace's.
#[tauri::command]
pub(crate) fn get_settings_sources_cmd(app: AppHandle) -> Vec<SettingsSourceInfo> {
    let workspace = app.state::<Mutex<Workspace>>();
    let workspace = workspace.lock();
    workspace
        .sources()
        .map(|source| SettingsSourceInfo {
            source,
            path: workspace
                .settings_path(source)
                .map(|path| path.to_string_lossy().into_owned()),
        })
        .collect()
}

// MCP Server

/// The running built-in MCP server, if any. The async Mutex is held across the
/// whole stop/start sequence so concurrent settings changes cannot interleave
/// and orphan a running server (neither part stops on drop).
#[derive(Default)]
pub struct McpServerState(tokio::sync::Mutex<Option<RunningMcpServer>>);

struct RunningMcpServer {
    handle: McpServerHandle,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl RunningMcpServer {
    async fn stop(self) {
        // End the MCP sessions first: an open SSE stream would otherwise keep
        // the graceful shutdown waiting.
        self.handle.stop().await;
        self.shutdown.cancel();
        match self.server.await {
            Ok(Err(e)) => log::error!("MCP server error: {}", e),
            Err(e) => log::warn!("MCP server task join error: {}", e),
            Ok(Ok(())) => {}
        }
    }
}

fn generate_token() -> String {
    let bytes: [u8; 32] = rand::rng().random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The token in effect with `${VAR}` expanded: what clients have to send.
fn expand_token(token: &str) -> Result<String> {
    expand_vars(token, &|var| std::env::var(var).ok())
        .map_err(|var| anyhow!("MCP server token: environment variable {var} is not set"))
}

/// Where a generated token is written: the file that sets the token now, so
/// the new one takes effect, otherwise the user's settings (one token for
/// every workspace). A token given with `--settings` cannot be replaced.
fn token_source(workspace: &Workspace) -> Result<SettingsSource> {
    let sources: Vec<_> = workspace.sources().collect();
    let has_token = |source: &&SettingsSource| {
        workspace
            .settings(**source)
            .is_some_and(|settings| settings.mcp_server.token.is_some())
    };
    match sources.iter().rev().find(has_token) {
        Some(SettingsSource::CommandLine) => bail!("The token is set with --settings"),
        Some(source) => Ok(*source),
        None if sources.contains(&SettingsSource::User) => Ok(SettingsSource::User),
        None => Ok(workspace.own_source()),
    }
}

/// Stores a fresh token and returns it.
fn store_new_token(app: &AppHandle) -> Result<String> {
    let token = generate_token();
    let workspace = app.state::<Mutex<Workspace>>();
    let mut workspace = workspace.lock();
    let source = token_source(&workspace)?;
    workspace.settings_mut(source)?.mcp_server.token = Some(token.clone());
    workspace.save(source)?;
    Ok(token)
}

/// Start the MCP server on app launch if enabled in settings.
pub async fn init_mcp_server(app: &AppHandle) {
    if let Err(e) = apply_mcp_server(app).await {
        log::error!("Failed to start MCP server: {}", e);
    }
}

/// Apply the current MCP server settings at runtime. Reads enabled/port/token
/// after stopping the old server so the last serialized caller always applies
/// the freshest settings, regardless of how concurrent calls interleaved.
/// Generates and persists a token when the server is enabled without one, so
/// the frontend only ever reads the token and never has to send it back.
pub async fn apply_mcp_server(app: &AppHandle) -> Result<()> {
    let state = app.state::<McpServerState>();
    let mut guard = state.0.lock().await;

    if let Some(server) = guard.take() {
        server.stop().await;
        log::info!("MCP server stopped");
    }

    let mcp = app.state::<Mutex<Workspace>>().lock().mcp_server();
    if !mcp.enabled.unwrap_or(false) {
        return Ok(());
    }
    let port = mcp.port.unwrap_or(DEFAULT_MCP_SERVER_PORT);
    let token = match mcp.token {
        Some(token) => expand_token(&token)?,
        None => store_new_token(app)?,
    };

    let patches_dir = crate::modular_agent_desktop::app::patches_dir().ok();
    let config = McpServerConfig {
        patches_dir,
        token: Some(token),
        ..Default::default()
    };
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("Failed to bind MCP server to port {port}"))?;
    let (router, handle) = mcp_router(app.ma().clone(), config);
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.clone().cancelled_owned())
            .into_future(),
    );
    *guard = Some(RunningMcpServer {
        handle,
        shutdown,
        server,
    });
    log::info!("MCP server started on http://127.0.0.1:{}/mcp", port);

    Ok(())
}

#[derive(Debug, Serialize)]
pub(crate) struct McpServerInfo {
    enabled: LayeredValue,
    port: LayeredValue,
    /// The token in effect, expanded. Read-only for the frontend: it changes
    /// only through backend generation.
    token: Option<String>,
}

#[tauri::command]
pub(crate) fn get_mcp_server_settings_cmd(app: AppHandle) -> McpServerInfo {
    let workspace = app.state::<Mutex<Workspace>>();
    let workspace = workspace.lock();
    McpServerInfo {
        enabled: layered(&workspace, false.into(), |s| s.mcp_server.enabled),
        port: layered(&workspace, DEFAULT_MCP_SERVER_PORT.into(), |s| {
            s.mcp_server.port
        }),
        token: workspace
            .mcp_server()
            .token
            .and_then(|token| expand_token(&token).ok()),
    }
}

/// Sets `enabled` or `port` in one source (`null` removes it from that
/// source), saves, and restarts the server with what is now in effect.
#[tauri::command]
pub(crate) async fn set_mcp_server_setting_cmd(
    app: AppHandle,
    source: SettingsSource,
    key: String,
    value: JsonValue,
) -> Result<(), String> {
    {
        let workspace = app.state::<Mutex<Workspace>>();
        let mut workspace = workspace.lock();
        let mcp = &mut workspace
            .settings_mut(source)
            .map_err(|e| e.to_string())?
            .mcp_server;
        let invalid = |e: serde_json::Error| format!("Invalid {key}: {e}");
        match key.as_str() {
            "enabled" => mcp.enabled = serde_json::from_value(value).map_err(invalid)?,
            "port" => mcp.port = serde_json::from_value(value).map_err(invalid)?,
            _ => return Err(format!("Unknown MCP server setting: {key}")),
        }
        workspace.save(source).map_err(|e| e.to_string())?;
    }
    // The setting itself is already saved at this point; make that clear so a
    // bind failure isn't reported as a failed save.
    apply_mcp_server(&app).await.map_err(|e| {
        format!(
            "Settings saved, but applying the MCP server setting failed: {}",
            e
        )
    })
}

/// Generate a fresh MCP server token, persist it, and restart the server with
/// it if enabled. Returns the new token; any previous token stops working
/// immediately.
#[tauri::command]
pub async fn regenerate_mcp_server_token_cmd(app: AppHandle) -> Result<String, String> {
    let token = store_new_token(&app).map_err(|e| e.to_string())?;

    apply_mcp_server(&app).await.map_err(|e| {
        format!(
            "Token saved, but applying the MCP server setting failed: {}",
            e
        )
    })?;

    Ok(token)
}

fn json_merge(a: &mut JsonValue, b: JsonValue) {
    if let JsonValue::Object(a) = a
        && let JsonValue::Object(b) = b
    {
        for (k, v) in b {
            if v.is_null() {
                a.remove(&k);
            } else {
                json_merge(a.entry(k).or_insert(JsonValue::Null), v);
            }
        }
        return;
    }
    *a = b;
}

#[tauri::command]
pub fn get_core_settings_cmd(settings: State<Mutex<CoreSettings>>) -> Result<JsonValue, String> {
    let settings = settings.lock();
    let json = serde_json::to_value(&*settings).map_err(|e| e.to_string())?;
    Ok(json)
}

#[tauri::command]
pub async fn set_core_settings_cmd(
    app: AppHandle,
    settings: State<'_, Mutex<CoreSettings>>,
    new_settings: JsonValue,
) -> Result<(), String> {
    if new_settings.is_null() {
        return Ok(());
    }

    // Capture old runtime-applied values before merge
    let old_autostart = settings.lock().autostart;

    // Merge new settings into existing settings
    if new_settings.is_object() {
        let mut settings = settings.lock();
        let mut value = serde_json::to_value(&*settings)
            .map_err(|e| format!("Failed to serialize current settings: {}", e))?;
        json_merge(&mut value, new_settings);
        *settings = serde_json::from_value(value)
            .map_err(|e| format!("Failed to deserialize new settings: {}", e))?;
    } else {
        return Err("Invalid settings format".to_string());
    }

    save(&app).map_err(|e| e.to_string())?;

    // Apply autostart changes at runtime (after lock is released)
    let new_autostart = settings.lock().autostart;
    if old_autostart != new_autostart {
        crate::modular_agent_desktop::autostart::apply(&app, new_autostart)
            .map_err(|e| format!("Failed to apply autostart setting: {}", e))?;
    }

    Ok(())
}

// Global Module Configs

/// Global configs as the settings dialog edits them: for every definition
/// that has any, each config's default and the value each source writes.
#[tauri::command]
pub(crate) fn get_global_configs_cmd(
    app: AppHandle,
) -> Result<IndexMap<String, IndexMap<String, LayeredValue>>, String> {
    let workspace = app.state::<Mutex<Workspace>>();
    let workspace = workspace.lock();
    let mut map = IndexMap::new();
    for (def_name, def) in app.ma().get_module_definitions() {
        let Some(specs) = def.global_configs else {
            continue;
        };
        let mut configs = IndexMap::new();
        for (key, spec) in specs {
            let default = serde_json::to_value(&spec.value).map_err(|e| e.to_string())?;
            let value = layered(&workspace, default, |settings| {
                settings.modules.get(&def_name)?.get(&key).cloned()
            });
            configs.insert(key, value);
        }
        map.insert(def_name, configs);
    }
    Ok(map)
}

/// Stores one config in one source as written (unexpanded; `null` removes it
/// from that source), saves, and re-applies the global configs.
#[tauri::command]
pub(crate) fn set_global_config_cmd(
    app: AppHandle,
    source: SettingsSource,
    def_name: String,
    key: String,
    value: Option<JsonValue>,
) -> Result<(), String> {
    {
        let workspace = app.state::<Mutex<Workspace>>();
        let mut workspace = workspace.lock();
        workspace
            .set_module_config(source, &def_name, &key, value)
            .map_err(|e| e.to_string())?;
        workspace.save(source).map_err(|e| e.to_string())?;
    }
    apply_workspace_global_configs(&app);
    Ok(())
}
