use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context as _, Result, anyhow, bail};
use parking_lot::Mutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use modular_agent_core::mcp::register_tools_from_mcp_json;
use modular_agent_core::workspace::{Settings, Workspace, patch_file};
use modular_agent_core::{
    CONFIG_DIR_NAME, ModularAgent, PatchSpec, user_config_dir, validate_patch_name,
};

use tauri_plugin_modular_agent::ModularAgentExt;

use crate::modular_agent_desktop::{
    instance, launch_state::LaunchState, observer::start_modular_agent_observer, picker,
    settings::save_workspace,
};

static MODULAR_AGENT_PATCHES_PATH: &str = "patches";

const EMIT_PATCH_LIST_CHANGED: &str = "ma:patch_list_changed";

#[derive(Clone, Serialize)]
struct PatchListChangedPayload {
    path: String,
}

/// Extract parent directory path from a patch name.
/// e.g., "Category/MyPatch" -> "Category", "MyPatch" -> ""
pub(crate) fn parent_patch_path(name: &str) -> String {
    match name.rfind('/') {
        Some(i) => name[..i].to_string(),
        None => String::new(),
    }
}

pub struct ModularAgentApp {
    ma: ModularAgent,
}

impl ModularAgentApp {
    pub fn new(ma: &ModularAgent) -> Self {
        Self { ma: ma.clone() }
    }

    // Patch

    /// Create a new patch.
    pub fn new_patch_with_name(&self, name: String) -> Result<String> {
        validate_patch_name(&name)?;
        let id = self.ma.new_patch_with_name(name)?;
        Ok(id)
    }

    /// Create a new patch with the given spec content.
    pub fn add_patch_with_name(&self, spec: PatchSpec, name: String) -> Result<String> {
        validate_patch_name(&name)?;
        let id = self.ma.add_patch_with_name(spec, name)?;
        Ok(id)
    }

    pub async fn open_patch(&self, name: String) -> Result<String> {
        validate_patch_name(&name)?;

        // Return the live instance if the patch is already loaded in core
        // (regardless of who created it).
        if let Some(id) = self.ma.find_patch_id_by_name(&name) {
            return Ok(id);
        }

        // open the patch file
        let path = patch_path(&name)?;
        let id = self
            .ma
            .open_patch_from_file(path.to_string_lossy().as_ref(), Some(name))
            .await?;

        Ok(id)
    }

    /// Delete a patch by the given name, and delete its file.
    pub async fn delete_patch(&self, app: &AppHandle, name: &str) -> Result<()> {
        // If the patch is loaded in core, remove it first (core emits the
        // removal event so the UI can close any open tab).
        if let Some(patch_id) = self.ma.find_patch_id_by_name(name) {
            let infos = self.ma.get_patch_infos().await;
            if infos.iter().any(|p| p.id == patch_id && p.running) {
                bail!("Cannot delete patch: it is running. Stop it first.");
            }
            self.ma.remove_patch(&patch_id).await?;
        }

        // Delete the file from disk
        let patch_path = patch_path(name)?;
        if patch_path.exists() {
            std::fs::remove_file(patch_path).with_context(|| "Failed to remove patch file")?;
        }

        remove_auto_start_patches(app, |entry| entry == name);

        Ok(())
    }

    /// Rename a patch file (also used internally by move_patch).
    pub async fn rename_patch(&self, app: &AppHandle, name: &str, new_name: &str) -> Result<()> {
        validate_patch_name(name)?;
        validate_patch_name(new_name)?;

        if name == new_name {
            return Ok(());
        }

        // Block renaming running patches
        let live_id = self.ma.find_patch_id_by_name(name);
        if let Some(id) = &live_id {
            let infos = self.ma.get_patch_infos().await;
            if infos.iter().any(|p| &p.id == id && p.running) {
                bail!("Cannot rename a running patch. Stop it first.");
            }
        }

        let old_path = patch_path(name)?;
        let new_path = patch_path(new_name)?;

        if !old_path.exists() {
            bail!("Patch file not found: {}", name);
        }
        if new_path.exists() {
            bail!("A patch with this name already exists: {}", new_name);
        }

        // Rename in core first: on a name conflict this fails before any
        // file has been touched. Core emits the rename event for the UI.
        if let Some(id) = &live_id {
            self.ma.rename_patch(id, new_name.to_string()).await?;
        }

        // Move the file. If this fails, roll back the core rename so the live
        // patch does not diverge from its backing file (a diverged name would
        // let open/delete by the old name spawn a duplicate or orphan the live
        // instance).
        let fs_result = (|| -> Result<()> {
            if let Some(parent) = new_path.parent()
                && !parent.exists()
            {
                std::fs::create_dir_all(parent)?;
            }
            // Source and target are always under ~/.modular_agent/patches/
            std::fs::rename(&old_path, &new_path)
                .with_context(|| format!("Failed to rename patch: {} -> {}", name, new_name))
        })();
        if let Err(e) = fs_result {
            if let Some(id) = &live_id
                && let Err(re) = self.ma.rename_patch(id, name.to_string()).await
            {
                tracing::error!(
                    "Failed to roll back core rename of patch {}: {}",
                    new_name,
                    re
                );
            }
            return Err(e);
        }

        // Core moves the saved values of a patch it has loaded. One that is
        // not loaded is renamed here alone, so its values are moved here too.
        if live_id.is_none()
            && let Err(e) = self.ma.rename_saved(name, new_name)
        {
            tracing::warn!(
                "Failed to move saved values: {} -> {}: {}",
                name,
                new_name,
                e
            );
        }

        // Update auto_start_patches
        update_auto_start_patches(app, name, new_name);

        // Emit list changed for both old and new parent directories
        let old_parent = parent_patch_path(name);
        let new_parent = parent_patch_path(new_name);
        let _ = app.emit(
            EMIT_PATCH_LIST_CHANGED,
            PatchListChangedPayload {
                path: old_parent.clone(),
            },
        );
        if new_parent != old_parent {
            let _ = app.emit(
                EMIT_PATCH_LIST_CHANGED,
                PatchListChangedPayload { path: new_parent },
            );
        }

        // Clean up empty ancestor directories
        if let Some(parent) = old_path.parent()
            && let Ok(root) = patches_dir()
        {
            cleanup_empty_ancestors(app, parent, &root);
        }

        Ok(())
    }

    /// Move a patch file to a different directory.
    pub async fn move_patch(&self, app: &AppHandle, name: &str, target_dir: &str) -> Result<()> {
        let basename = name.rsplit('/').next().unwrap_or(name);
        let new_name = if target_dir.is_empty() {
            basename.to_string()
        } else {
            format!("{}/{}", target_dir, basename)
        };
        self.rename_patch(app, name, &new_name).await
    }

    /// Rename a folder (and all its contents). Also used internally by move_folder.
    pub async fn rename_folder(
        &self,
        app: &AppHandle,
        path: &str,
        new_path_str: &str,
    ) -> Result<()> {
        // Validate paths to prevent path traversal
        if !path.is_empty() && (path.contains("..") || path.contains('\\') || path.starts_with('/'))
        {
            bail!("Invalid folder path");
        }
        if !new_path_str.is_empty()
            && (new_path_str.contains("..")
                || new_path_str.contains('\\')
                || new_path_str.starts_with('/'))
        {
            bail!("Invalid folder path: {}", new_path_str);
        }

        if path == new_path_str {
            return Ok(());
        }

        // Prevent renaming into self
        let self_prefix = format!("{}/", path);
        if new_path_str.starts_with(&self_prefix) {
            bail!("Cannot rename a folder into itself");
        }

        let patches_root = patches_dir()?;
        let old_dir = patches_root.join(path);
        let new_dir = patches_root.join(new_path_str);

        if !old_dir.exists() || !old_dir.is_dir() {
            bail!("Folder not found: {}", path);
        }
        if new_dir.exists() {
            bail!("A folder with this name already exists: {}", new_path_str);
        }

        // Collect live patches inside the folder; block the rename while any
        // of them is running.
        let mut affected: Vec<(String, String)> = Vec::new();
        for info in self.ma.get_patch_infos().await {
            let Some(patch_name) = info.name.as_deref() else {
                continue;
            };
            if !patch_name.starts_with(&self_prefix) {
                continue;
            }
            if info.running {
                bail!("Cannot rename folder: a patch inside it is running. Stop it first.");
            }
            affected.push((patch_name.to_string(), info.id));
        }

        // Ensure target parent directory exists
        if let Some(parent) = new_dir.parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)?;
        }

        // Rename directory
        std::fs::rename(&old_dir, &new_dir)
            .with_context(|| format!("Failed to rename folder: {} -> {}", path, new_path_str))?;

        // Rename all live patches that were inside the renamed folder.
        // Core emits the rename events for the UI.
        let old_prefix = self_prefix;
        let new_prefix = format!("{}/", new_path_str);
        for (old_name, id) in &affected {
            let new_name = format!("{}{}", new_prefix, &old_name[old_prefix.len()..]);
            if let Err(e) = self.ma.rename_patch(id, new_name).await {
                tracing::warn!("rename_folder: rename_patch({}) failed: {}", id, e);
            }
        }

        // The patches of the folder that are not loaded: core has moved the
        // saved values of the loaded ones along with their names.
        for rest in patch_names_under(&new_dir) {
            let old_name = format!("{old_prefix}{rest}");
            if affected.iter().any(|(name, _)| *name == old_name) {
                continue;
            }
            let new_name = format!("{new_prefix}{rest}");
            if let Err(e) = self.ma.rename_saved(&old_name, &new_name) {
                tracing::warn!(
                    "Failed to move saved values: {} -> {}: {}",
                    old_name,
                    new_name,
                    e
                );
            }
        }

        // Update auto_start_patches for all affected entries
        update_auto_start_patches_prefix(app, &old_prefix, &new_prefix);

        // Emit list changed for both old and new parent directories
        let old_parent = parent_patch_path(path);
        let new_parent = parent_patch_path(new_path_str);
        let _ = app.emit(
            EMIT_PATCH_LIST_CHANGED,
            PatchListChangedPayload {
                path: old_parent.clone(),
            },
        );
        if new_parent != old_parent {
            let _ = app.emit(
                EMIT_PATCH_LIST_CHANGED,
                PatchListChangedPayload { path: new_parent },
            );
        }

        // Clean up empty ancestor directories
        if let Some(parent) = old_dir.parent() {
            cleanup_empty_ancestors(app, parent, &patches_root);
        }

        Ok(())
    }

    /// Delete an empty folder. Refuses to delete a folder that still has
    /// anything in it — a right-click can easily land on the wrong row, and
    /// wiping a whole subtree is not recoverable.
    pub fn delete_folder(&self, app: &AppHandle, path: &str) -> Result<()> {
        // Validate the path to prevent path traversal. An empty path would
        // resolve to the patches root itself.
        if path.is_empty() || path.contains("..") || path.contains('\\') || path.starts_with('/') {
            bail!("Invalid folder path");
        }

        let patches_root = patches_dir()?;
        let dir = patches_root.join(path);
        if !dir.exists() || !dir.is_dir() {
            bail!("Folder not found: {}", path);
        }

        let is_empty = dir
            .read_dir()
            .with_context(|| format!("Failed to read directory: {:?}", dir))?
            .next()
            .is_none();
        if !is_empty {
            bail!("Cannot delete folder: it is not empty. Delete its contents first.");
        }

        std::fs::remove_dir(&dir).with_context(|| format!("Failed to remove folder: {}", path))?;

        let _ = app.emit(
            EMIT_PATCH_LIST_CHANGED,
            PatchListChangedPayload {
                path: parent_patch_path(path),
            },
        );

        Ok(())
    }

    /// Move a folder (and all its contents) to a different directory.
    pub async fn move_folder(&self, app: &AppHandle, path: &str, target_dir: &str) -> Result<()> {
        let basename = path.rsplit('/').next().unwrap_or(path);
        let new_path_str = if target_dir.is_empty() {
            basename.to_string()
        } else {
            format!("{}/{}", target_dir, basename)
        };
        self.rename_folder(app, path, &new_path_str).await
    }

    pub fn save_patch(&self, name: String, spec: PatchSpec) -> Result<()> {
        let patch_path = patch_path(&name)?;

        // Ensure the parent directory exists
        let parent_path = patch_path.parent().context("no parent path")?;
        if !parent_path.exists() {
            std::fs::create_dir_all(parent_path)?;
        }

        let json = spec.to_json()?;
        std::fs::write(patch_path, json).with_context(|| "Failed to write patch file")?;
        Ok(())
    }

    pub async fn import_patch(&self, path: String, target_dir: String) -> Result<String> {
        let path_buf = PathBuf::from(&path);
        let file_stem = path_buf
            .file_stem()
            .context("Failed to get file stem")?
            .to_string_lossy()
            .to_string();

        let base_name = if target_dir.is_empty() {
            file_stem
        } else {
            format!("{}/{}", target_dir, file_stem)
        };

        // Validate before any file I/O (prevents path traversal via target_dir)
        validate_patch_name(&base_name)?;

        let name = unique_patch_name(&base_name);

        // Read and validate the imported file
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read file: {}", path))?;
        let spec =
            PatchSpec::from_json(&content).map_err(|e| anyhow!("Failed to parse patch: {}", e))?;

        // Save to local patches directory
        self.save_patch(name.clone(), spec)?;

        // Open the patch; clean up orphaned file on failure
        match self.open_patch(name.clone()).await {
            Ok(id) => Ok(id),
            Err(e) => {
                if let Ok(p) = patch_path(&name) {
                    let _ = std::fs::remove_file(p);
                }
                Err(e)
            }
        }
    }

    pub async fn start_patch(&self, patch_id: &str) -> Result<()> {
        self.ma.start_patch(patch_id).await?;
        Ok(())
    }

    pub async fn stop_patch(&self, patch_id: &str) -> Result<()> {
        self.ma.stop_patch(patch_id).await?;
        Ok(())
    }

    /// Close a patch by ID (unload from memory, does NOT delete file).
    /// Only unloads if the patch is not running.
    /// Returns Ok(true) if unloaded, Ok(false) if still running.
    pub async fn close_patch(&self, patch_id: &str) -> Result<bool> {
        // Check if running — if so, keep it loaded
        let infos = self.ma.get_patch_infos().await;
        if infos.iter().any(|p| p.id == patch_id && p.running) {
            return Ok(false);
        }

        // Remove from core (stops modules, removes from core's patches map).
        // Ignore "not found" errors — patch may have already been removed.
        if let Err(e) = self.ma.remove_patch(patch_id).await {
            tracing::warn!("close_patch: remove_patch({}) failed: {}", patch_id, e);
        }

        Ok(true)
    }
}

pub fn init(app: &AppHandle) -> Result<()> {
    let ma = app.ma();
    let asapp = ModularAgentApp::new(ma);
    app.manage(asapp);
    Ok(())
}

pub async fn ready(app: &AppHandle) -> Result<()> {
    let asapp = app.state::<ModularAgentApp>();
    let ma = &asapp.ma;
    start_modular_agent_observer(ma, app.clone());

    start_mcp_services(app).await?;

    run_auto_start_patches(app).await;

    Ok(())
}

async fn start_mcp_services(app: &AppHandle) -> Result<()> {
    let mcp_path = app.state::<Mutex<Workspace>>().lock().mcp_json_path();
    if !mcp_path.exists() {
        return Ok(());
    }

    let tools = register_tools_from_mcp_json(app.ma(), mcp_path).await?;
    tracing::info!("Registered {} tools:", tools.len());
    for tool in tools {
        tracing::info!("  - {}", tool);
    }

    Ok(())
}

async fn run_auto_start_patches(app: &AppHandle) {
    // Cloned out of the lock: the guard cannot be held across awaits.
    let workspace = app.state::<Mutex<Workspace>>().lock().clone();
    for (name, e) in workspace.auto_start(app.ma()).await {
        tracing::error!("Failed to auto-start patch {}: {}", name, e);
    }
}

pub fn quit(_app: &AppHandle) {}

struct WorkspaceDir {
    dir: PathBuf,
    /// The home directory, where the workspace is the user's own
    /// `.modular_agent`.
    home: bool,
    /// The value of `--settings`.
    overrides: Option<Settings>,
}

static WORKSPACE_DIR: OnceLock<WorkspaceDir> = OnceLock::new();

/// Decides this process's workspace and records it as the last one opened.
/// Called once at startup, before anything reads the workspace. `None` means
/// the user was asked for a folder and gave none: there is nothing to open.
pub(crate) fn init_workspace_dir(args: &[OsString]) -> Result<Option<PathBuf>> {
    let overrides = match option_value(args, "--settings")? {
        Some(value) => {
            let value = value.to_str().context("--settings is not valid UTF-8")?;
            Some(Settings::from_arg(value)?)
        }
        None => None,
    };

    let config_dir = user_config_dir();
    let mut state = config_dir
        .as_deref()
        .map(LaunchState::load)
        .unwrap_or_default();
    let choice = choose_workspace(option_value(args, "--workspace")?, state.last_workspace())?;
    let dir = match choice {
        WorkspaceChoice::Open(dir) => dir,
        WorkspaceChoice::Ask { missing } => match picker::ask(missing.as_deref())? {
            Some(dir) => dir,
            None => return Ok(None),
        },
    };

    state.opened(&dir);
    if let Some(config_dir) = &config_dir
        && let Err(e) = state.save(config_dir)
    {
        // Not worth refusing to start over: the next launch asks again.
        eprintln!("Failed to record the workspace: {e}");
    }

    let home = std::env::home_dir().is_some_and(|home| same_dir(&home, &dir));
    WORKSPACE_DIR
        .set(WorkspaceDir {
            dir: dir.clone(),
            home,
            overrides,
        })
        .map_err(|_| anyhow!("The workspace directory is already set"))?;
    Ok(Some(dir))
}

#[derive(Debug, PartialEq)]
enum WorkspaceChoice {
    Open(PathBuf),
    /// Nothing says which workspace to open. `missing` is the last workspace
    /// when it is the reason: its directory is gone.
    Ask {
        missing: Option<PathBuf>,
    },
}

/// `--workspace <dir>` if given, otherwise the workspace opened last. With
/// neither, the user is asked rather than taken to the home directory: a
/// workspace starts its auto-start patches as soon as it is opened.
fn choose_workspace(arg: Option<PathBuf>, last: Option<&Path>) -> Result<WorkspaceChoice> {
    if let Some(dir) = arg {
        // Made absolute now: the app changes its working directory to the
        // workspace later, and a relative path means relative to where the
        // app was launched.
        let dir = std::path::absolute(&dir)
            .with_context(|| format!("Invalid --workspace {}", dir.display()))?;
        // Not created: the login entry passes --workspace too, and a
        // workspace that was deleted must not come back empty at every login.
        if !dir.is_dir() {
            bail!("--workspace {} is not a directory", dir.display());
        }
        return Ok(WorkspaceChoice::Open(dir));
    }
    Ok(match last {
        Some(dir) if dir.is_dir() => WorkspaceChoice::Open(dir.to_path_buf()),
        other => WorkspaceChoice::Ask {
            missing: other.map(Path::to_path_buf),
        },
    })
}

/// Whether two existing directories are the same one, however they are written.
fn same_dir(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// The value of `<name> <value>` or `<name>=<value>`. Other arguments are not
/// ours to judge (the OS and Tauri add their own), so they are skipped.
fn option_value(args: &[OsString], name: &str) -> Result<Option<PathBuf>> {
    let prefix = format!("{name}=");
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = if arg.to_str() == Some(name) {
            args.next().cloned()
        } else if let Some(value) = arg.to_str().and_then(|a| a.strip_prefix(&prefix)) {
            Some(value.into())
        } else {
            continue;
        };
        return match value {
            Some(value) if !value.is_empty() => Ok(Some(value.into())),
            _ => bail!("{name} needs a value"),
        };
    }
    Ok(None)
}

/// The settings given as `--settings`, which override every settings.json.
pub(crate) fn launch_settings() -> Option<Settings> {
    WORKSPACE_DIR.get()?.overrides.clone()
}

pub(crate) fn workspace_dir() -> Result<PathBuf> {
    let workspace = WORKSPACE_DIR
        .get()
        .with_context(|| "The workspace directory is not set")?;
    Ok(workspace.dir.clone())
}

/// `name`, followed by the workspace unless it is the home directory.
pub(crate) fn title_with_workspace(name: &str) -> String {
    match WORKSPACE_DIR.get() {
        Some(workspace) if !workspace.home => format!("{} - {}", name, workspace.dir.display()),
        _ => name.to_string(),
    }
}

#[derive(Debug, Serialize)]
pub struct WorkspaceInfo {
    dir: String,
    /// The workspace is the home directory.
    home: bool,
    home_dir: Option<String>,
    /// Other workspaces opened before, most recent first.
    recent: Vec<String>,
}

/// The open workspace and the ones the title bar offers to switch to.
#[tauri::command]
pub fn get_workspace_cmd() -> Result<WorkspaceInfo, String> {
    let workspace = WORKSPACE_DIR
        .get()
        .ok_or("The workspace directory is not set")?;
    let recent = user_config_dir()
        .map(|config_dir| LaunchState::load(&config_dir).recent_workspaces)
        .unwrap_or_default();
    let display = |dir: &Path| dir.to_string_lossy().into_owned();
    Ok(WorkspaceInfo {
        dir: display(&workspace.dir),
        home: workspace.home,
        home_dir: std::env::home_dir().as_deref().map(display),
        recent: recent
            .iter()
            .filter(|dir| **dir != workspace.dir && dir.is_dir())
            .map(|dir| display(dir))
            .collect(),
    })
}

/// The workspace to reopen on once this process has shut down.
static SWITCH_TO: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Closes the app and starts it again on `dir`. One process serves one
/// workspace (it is the working directory, and the global configs are the
/// process's), so switching is a restart.
#[tauri::command]
pub fn switch_workspace_cmd(app: AppHandle, dir: String) -> Result<(), String> {
    let dir = PathBuf::from(dir);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    *SWITCH_TO.lock() = Some(dir);
    app.exit(0);
    Ok(())
}

/// The last step of the exit: starts the app on the workspace asked for with
/// [`switch_workspace_cmd`], if any. After everything else has shut down, so
/// the new process does not find the MCP server port still taken.
pub(crate) async fn reopen_on_switch() {
    let Some(dir) = SWITCH_TO.lock().take() else {
        return;
    };
    // Or the new process would take this one for the running app and exit.
    instance::release().await;
    let started = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe)
            .arg("--workspace")
            .arg(&dir)
            .spawn()
    });
    if let Err(e) = started {
        tracing::error!("Failed to reopen on {}: {}", dir.display(), e);
    }
}

pub(crate) fn patches_dir() -> Result<PathBuf> {
    Ok(workspace_dir()?
        .join(CONFIG_DIR_NAME)
        .join(MODULAR_AGENT_PATCHES_PATH))
}

// Get the file path for an patch based on its name.
// '/' in the name indicates subdirectories.
fn patch_path(patch_name: &str) -> Result<PathBuf> {
    Ok(patch_file(&patches_dir()?, patch_name)?)
}

fn patch_path_exists(name: &str) -> bool {
    patch_path(name).map(|p| p.exists()).unwrap_or(false)
}

fn unique_patch_name(base_name: &str) -> String {
    if !patch_path_exists(base_name) {
        return base_name.to_string();
    }
    let copy_name = format!("{} copy", base_name);
    if !patch_path_exists(&copy_name) {
        return copy_name;
    }
    for i in 2.. {
        let name = format!("{} copy {}", base_name, i);
        if !patch_path_exists(&name) {
            return name;
        }
    }
    unreachable!()
}

fn get_dir_entries(path: &str) -> Result<Vec<String>> {
    if path.starts_with("/") || path.contains("..") {
        bail!("Invalid path: {}", path);
    }
    let mut entries = Vec::new();
    let patch_dir = patches_dir()?;
    let dir = patch_dir.join(path);
    if !dir.exists() || !dir.is_dir() {
        return Ok(entries);
    }

    let dir_entries =
        std::fs::read_dir(&dir).with_context(|| format!("Failed to read directory: {:?}", dir))?;

    for entry in dir_entries {
        let path = entry?.path();
        if path.is_dir() {
            let dir_name = path
                .file_name()
                .context("Failed to get directory name")?
                .to_string_lossy();
            entries.push(format!("{}/", dir_name));
        } else if path.is_file() && path.extension().unwrap_or_default() == "json" {
            // Get the base name from the file name
            let base_name = path
                .file_stem()
                .context("Failed to get file stem")?
                .to_string_lossy()
                .trim()
                .to_string();
            entries.push(base_name);
        }
    }

    Ok(entries)
}

/// Names of the patch files under `dir` at any depth, relative to it.
fn patch_names_under(dir: &std::path::Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut pending = vec![(dir.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.is_dir() {
                if let Some(folder) = path.file_name() {
                    let prefix = format!("{prefix}{}/", folder.to_string_lossy());
                    pending.push((path, prefix));
                }
            } else if path.extension().unwrap_or_default() == "json"
                && let Some(stem) = path.file_stem()
            {
                names.push(format!("{prefix}{}", stem.to_string_lossy()));
            }
        }
    }
    names
}

/// Remove empty directories walking up from `start_dir` toward `patches_root`.
fn cleanup_empty_ancestors(
    app: &AppHandle,
    start_dir: &std::path::Path,
    patches_root: &std::path::Path,
) {
    let mut dir = start_dir.to_path_buf();
    while dir != *patches_root && dir.starts_with(patches_root) {
        let is_empty = dir
            .read_dir()
            .map(|mut d| d.next().is_none())
            .unwrap_or(false);
        if !is_empty {
            break;
        }
        if let Err(e) = std::fs::remove_dir(&dir) {
            tracing::warn!("Failed to remove empty directory {:?}: {}", dir, e);
            break;
        }
        // Emit list changed for the parent of the deleted directory
        if let Ok(rel) = dir.strip_prefix(patches_root) {
            let parent_path = rel
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let _ = app.emit(
                EMIT_PATCH_LIST_CHANGED,
                PatchListChangedPayload { path: parent_path },
            );
        }
        dir = match dir.parent() {
            Some(p) => p.to_path_buf(),
            None => break,
        };
    }
}

/// Update auto_start_patches: replace exact match of old_name with new_name.
fn update_auto_start_patches(app: &AppHandle, old_name: &str, new_name: &str) {
    let workspace = app.state::<Mutex<Workspace>>();
    let mut workspace = workspace.lock();
    let mut changed = false;
    for entry in workspace.auto_start_patches_mut().iter_mut() {
        if entry == old_name {
            *entry = new_name.to_string();
            changed = true;
        }
    }
    drop(workspace);
    if changed {
        save_workspace(app);
    }
}

/// Update auto_start_patches: replace old prefix with new prefix for folder moves.
fn update_auto_start_patches_prefix(app: &AppHandle, old_prefix: &str, new_prefix: &str) {
    let workspace = app.state::<Mutex<Workspace>>();
    let mut workspace = workspace.lock();
    let mut changed = false;
    for entry in workspace.auto_start_patches_mut().iter_mut() {
        if entry.starts_with(old_prefix) {
            *entry = format!("{}{}", new_prefix, &entry[old_prefix.len()..]);
            changed = true;
        }
    }
    drop(workspace);
    if changed {
        save_workspace(app);
    }
}

/// Drop auto_start_patches entries matching `is_removed`.
fn remove_auto_start_patches(app: &AppHandle, is_removed: impl Fn(&str) -> bool) {
    let workspace = app.state::<Mutex<Workspace>>();
    let mut workspace = workspace.lock();
    let entries = workspace.auto_start_patches_mut();
    let before = entries.len();
    entries.retain(|e| !is_removed(e));
    let changed = entries.len() != before;
    drop(workspace);
    if changed {
        save_workspace(app);
    }
}

#[tauri::command]
pub fn new_patch_with_name_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    name: String,
) -> Result<String, String> {
    let parent_dir = parent_patch_path(&name);
    let parent_existed = parent_dir.is_empty()
        || patches_dir()
            .map(|d| d.join(&parent_dir).exists())
            .unwrap_or(true);
    let id = asapp
        .new_patch_with_name(name.clone())
        .map_err(|e| e.to_string())?;
    // Save empty patch to disk immediately so it appears in the sidebar
    asapp
        .save_patch(name.clone(), PatchSpec::default())
        .map_err(|e| e.to_string())?;
    let _ = app.emit(
        EMIT_PATCH_LIST_CHANGED,
        PatchListChangedPayload {
            path: parent_dir.clone(),
        },
    );
    if !parent_existed {
        let _ = app.emit(
            EMIT_PATCH_LIST_CHANGED,
            PatchListChangedPayload {
                path: parent_patch_path(&parent_dir),
            },
        );
    }
    Ok(id)
}

#[tauri::command]
pub async fn move_patch_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    name: String,
    target_dir: String,
) -> Result<(), String> {
    asapp
        .move_patch(&app, &name, &target_dir)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn move_folder_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    path: String,
    target_dir: String,
) -> Result<(), String> {
    asapp
        .move_folder(&app, &path, &target_dir)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rename_patch_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    name: String,
    new_name: String,
) -> Result<(), String> {
    asapp
        .rename_patch(&app, &name, &new_name)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rename_folder_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    path: String,
    new_path: String,
) -> Result<(), String> {
    asapp
        .rename_folder(&app, &path, &new_path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_patch_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    name: String,
) -> Result<(), String> {
    asapp
        .delete_patch(&app, &name)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit(
        EMIT_PATCH_LIST_CHANGED,
        PatchListChangedPayload {
            path: parent_patch_path(&name),
        },
    );
    Ok(())
}

#[tauri::command]
pub fn delete_folder_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    path: String,
) -> Result<(), String> {
    asapp.delete_folder(&app, &path).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_patch_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    name: String,
    spec: PatchSpec,
) -> Result<(), String> {
    let is_new = !patch_path_exists(&name);
    let parent_dir = parent_patch_path(&name);
    let parent_existed = parent_dir.is_empty()
        || patches_dir()
            .map(|d| d.join(&parent_dir).exists())
            .unwrap_or(true);
    asapp
        .save_patch(name.clone(), spec)
        .map_err(|e| e.to_string())?;
    if is_new {
        let _ = app.emit(
            EMIT_PATCH_LIST_CHANGED,
            PatchListChangedPayload {
                path: parent_dir.clone(),
            },
        );
        if !parent_existed {
            let _ = app.emit(
                EMIT_PATCH_LIST_CHANGED,
                PatchListChangedPayload {
                    path: parent_patch_path(&parent_dir),
                },
            );
        }
    }
    Ok(())
}

#[tauri::command]
pub fn save_as_patch_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    name: String,
    spec: PatchSpec,
) -> Result<String, String> {
    let parent_dir = parent_patch_path(&name);
    let parent_existed = parent_dir.is_empty()
        || patches_dir()
            .map(|d| d.join(&parent_dir).exists())
            .unwrap_or(true);

    // Add to core engine with spec content
    let id = asapp
        .add_patch_with_name(spec.clone(), name.clone())
        .map_err(|e| e.to_string())?;

    // Save spec to disk
    asapp
        .save_patch(name.clone(), spec)
        .map_err(|e| e.to_string())?;

    // Emit sidebar refresh event
    let _ = app.emit(
        EMIT_PATCH_LIST_CHANGED,
        PatchListChangedPayload {
            path: parent_dir.clone(),
        },
    );
    if !parent_existed {
        let _ = app.emit(
            EMIT_PATCH_LIST_CHANGED,
            PatchListChangedPayload {
                path: parent_patch_path(&parent_dir),
            },
        );
    }

    Ok(id)
}

#[tauri::command]
pub async fn import_patch_cmd(
    app: AppHandle,
    asapp: State<'_, ModularAgentApp>,
    path: String,
    target_dir: String,
) -> Result<String, String> {
    let id = asapp
        .import_patch(path, target_dir.clone())
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit(
        EMIT_PATCH_LIST_CHANGED,
        PatchListChangedPayload { path: target_dir },
    );
    Ok(id)
}

#[tauri::command]
pub async fn start_patch_cmd(asapp: State<'_, ModularAgentApp>, id: String) -> Result<(), String> {
    asapp.start_patch(&id).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn stop_patch_cmd(asapp: State<'_, ModularAgentApp>, id: String) -> Result<(), String> {
    asapp.stop_patch(&id).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn close_patch_cmd(
    asapp: State<'_, ModularAgentApp>,
    id: String,
) -> Result<bool, String> {
    asapp.close_patch(&id).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_dir_entries_cmd(path: String) -> Result<Vec<String>, String> {
    get_dir_entries(&path).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn open_patch_cmd(
    asapp: State<'_, ModularAgentApp>,
    name: String,
) -> Result<String, String> {
    asapp.open_patch(name).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_auto_start_patches_cmd(app: AppHandle) -> Vec<String> {
    let workspace = app.state::<Mutex<Workspace>>();
    workspace.lock().auto_start_patches().to_vec()
}

#[tauri::command]
pub fn set_patch_auto_start_cmd(app: AppHandle, name: String, enabled: bool) -> Result<(), String> {
    let workspace = app.state::<Mutex<Workspace>>();
    let mut workspace = workspace.lock();
    let entries = workspace.auto_start_patches_mut();
    let listed = entries.contains(&name);
    if enabled && !listed {
        entries.push(name);
    } else if !enabled && listed {
        entries.retain(|entry| entry != &name);
    } else {
        return Ok(());
    }
    workspace
        .save(workspace.own_source())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn option_value_takes_both_spellings() {
        let dir = Some(PathBuf::from("ws"));
        let value = |list: &[&str]| option_value(&args(list), "--workspace").unwrap();
        assert_eq!(value(&["--workspace", "ws"]), dir);
        assert_eq!(value(&["--workspace=ws"]), dir);
        assert_eq!(value(&["--other", "--workspace", "ws", "x"]), dir);
    }

    #[test]
    fn option_value_is_optional() {
        let value = |list: &[&str]| option_value(&args(list), "--workspace").unwrap();
        assert_eq!(value(&[]), None);
        assert_eq!(value(&["--other", "ws"]), None);
        assert_eq!(value(&["--workspaces", "ws"]), None);
    }

    #[test]
    fn option_value_needs_a_value() {
        assert!(option_value(&args(&["--workspace"]), "--workspace").is_err());
        assert!(option_value(&args(&["--workspace="]), "--workspace").is_err());
    }

    #[test]
    fn workspace_option_wins_and_is_made_absolute() {
        let last = std::env::temp_dir();
        assert_eq!(
            choose_workspace(Some("src".into()), Some(&last)).unwrap(),
            WorkspaceChoice::Open(std::env::current_dir().unwrap().join("src"))
        );
    }

    #[test]
    fn missing_workspace_option_is_an_error_and_is_not_created() {
        let gone = std::env::temp_dir().join(format!("ma-no-such-option-{}", std::process::id()));
        assert!(choose_workspace(Some(gone.clone()), None).is_err());
        assert!(!gone.exists());
    }

    #[test]
    fn last_workspace_opens_while_it_exists() {
        let dir = std::env::temp_dir();
        assert_eq!(
            choose_workspace(None, Some(&dir)).unwrap(),
            WorkspaceChoice::Open(dir.clone())
        );

        let gone = dir.join(format!("ma-no-such-workspace-{}", std::process::id()));
        assert_eq!(
            choose_workspace(None, Some(&gone)).unwrap(),
            WorkspaceChoice::Ask {
                missing: Some(gone)
            }
        );
    }

    #[test]
    fn first_launch_asks() {
        assert_eq!(
            choose_workspace(None, None).unwrap(),
            WorkspaceChoice::Ask { missing: None }
        );
    }
}
