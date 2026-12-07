//! Starting the app at login, on the workspace autostart was turned on in.
//!
//! The OS holds one login entry, written with `--workspace=<dir>`, so what
//! runs at login does not follow whichever workspace was opened last.
//! `autostart_workspace` in the launch state records that directory, because
//! the entry's arguments cannot be read back.

use std::path::Path;

use anyhow::Result;
use modular_agent_core::user_config_dir;
use serde::Serialize;
use tauri::AppHandle;
use tauri_plugin_autostart::ManagerExt;

use crate::modular_agent_desktop::app::workspace_dir;
use crate::modular_agent_desktop::launch_state::LaunchState;

pub fn init(app: &AppHandle) -> Result<()> {
    let dir = workspace_dir()?;
    app.plugin(
        // On macOS the builder registers a LaunchAgent, its default.
        tauri_plugin_autostart::Builder::new()
            .arg(workspace_arg(&dir))
            .build(),
    )?;

    // An entry written before the app could change workspaces names none.
    // Give it this one, or it would follow the last workspace from now on.
    if app.autolaunch().is_enabled()?
        && let Some(config_dir) = user_config_dir()
        && LaunchState::load(&config_dir).autostart_workspace.is_none()
    {
        tracing::info!("Autostart now opens {}", dir.display());
        set(app, true)?;
    }
    Ok(())
}

/// Turns autostart on for this workspace, moving it here if it was on for
/// another, or off.
fn set(app: &AppHandle, enabled: bool) -> Result<()> {
    let autolaunch = app.autolaunch();
    if enabled {
        // Also when already enabled: this rewrites the entry's arguments.
        autolaunch.enable()?;
    } else if autolaunch.is_enabled()? {
        autolaunch.disable()?;
    }

    if let Some(config_dir) = user_config_dir() {
        let mut state = LaunchState::load(&config_dir);
        state.autostart_workspace = enabled.then(workspace_dir).transpose()?;
        state.save(&config_dir)?;
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct AutostartInfo {
    /// The app starts at login and opens this workspace.
    enabled: bool,
    /// The workspace the app opens at login, when it is another one.
    other_workspace: Option<String>,
}

#[tauri::command]
pub fn get_autostart_cmd(app: AppHandle) -> Result<AutostartInfo, String> {
    let registered = app.autolaunch().is_enabled().map_err(|e| e.to_string())?;
    let target = user_config_dir()
        .and_then(|config_dir| LaunchState::load(&config_dir).autostart_workspace)
        .filter(|_| registered);
    let dir = workspace_dir().map_err(|e| e.to_string())?;
    Ok(AutostartInfo {
        enabled: target.as_deref() == Some(dir.as_path()),
        other_workspace: target
            .filter(|target| *target != dir)
            .map(|target| target.to_string_lossy().into_owned()),
    })
}

#[tauri::command]
pub fn set_autostart_cmd(app: AppHandle, enabled: bool) -> Result<(), String> {
    set(&app, enabled).map_err(|e| format!("Failed to apply autostart setting: {e}"))
}

/// `--workspace=<dir>` as the login entry of this OS has to spell it.
fn workspace_arg(dir: &Path) -> String {
    let dir = dir.to_string_lossy();
    #[cfg(windows)]
    return windows_arg(&dir);
    #[cfg(target_os = "macos")]
    return plist_arg(&dir);
    #[cfg(not(any(windows, target_os = "macos")))]
    return desktop_entry_arg(&dir);
}

/// For the registry's `Run` value, one command line. The directory is quoted
/// for its spaces; backslashes right before the closing quote are doubled,
/// or they would escape it.
#[cfg(any(windows, test))]
fn windows_arg(dir: &str) -> String {
    let trailing = dir.len() - dir.trim_end_matches('\\').len();
    format!("--workspace=\"{dir}{}\"", "\\".repeat(trailing))
}

/// For a LaunchAgent plist, where each argument is its own XML string.
#[cfg(any(target_os = "macos", test))]
fn plist_arg(dir: &str) -> String {
    let dir = dir
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!("--workspace={dir}")
}

/// For the `Exec` key of an XDG autostart entry: a quoted argument with the
/// characters the Desktop Entry spec reserves escaped, and `%` doubled since
/// it starts a field code.
#[cfg(any(not(any(windows, target_os = "macos")), test))]
fn desktop_entry_arg(dir: &str) -> String {
    let mut escaped = String::with_capacity(dir.len());
    for c in dir.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                escaped.push('\\');
                escaped.push(c);
            }
            '%' => escaped.push_str("%%"),
            _ => escaped.push(c),
        }
    }
    format!("\"--workspace={escaped}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_arg_quotes_the_directory() {
        assert_eq!(
            windows_arg(r"C:\Users\a b\ws"),
            r#"--workspace="C:\Users\a b\ws""#
        );
        // A trailing backslash would otherwise escape the closing quote.
        assert_eq!(windows_arg(r"C:\"), r#"--workspace="C:\\""#);
    }

    #[test]
    fn plist_arg_escapes_xml() {
        assert_eq!(plist_arg("/Users/a b/ws"), "--workspace=/Users/a b/ws");
        assert_eq!(plist_arg("/a&b/<c>"), "--workspace=/a&amp;b/&lt;c&gt;");
    }

    #[test]
    fn desktop_entry_arg_quotes_and_escapes() {
        assert_eq!(
            desktop_entry_arg("/home/a b/ws"),
            r#""--workspace=/home/a b/ws""#
        );
        assert_eq!(
            desktop_entry_arg(r#"/a$b/c"d/50%"#),
            r#""--workspace=/a\$b/c\"d/50%%""#
        );
    }
}
