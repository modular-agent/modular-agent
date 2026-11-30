//! Asks which folder to open as the workspace, when a launch has nothing to
//! go by: no `--workspace`, and no last workspace or one that is gone.
//!
//! The question is asked by a second process, this same executable started
//! with `--pick-workspace`. A native dialog needs a running event loop, and
//! the workspace has to be known before the app's own loop starts: the
//! process moves into it as its working directory. A separate process also
//! keeps the dialog's toolkit setup away from the app's.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};
use tauri_plugin_dialog::DialogExt;

const PICK_ARG: &str = "--pick-workspace";

/// Marks the line of the picker's stdout that carries the answer; a toolkit
/// may print lines of its own.
const RESULT_PREFIX: &str = "workspace=";

/// Shows the folder dialog and waits for the answer. `missing` is the last
/// workspace when that is the reason for asking. `None` means the dialog was
/// cancelled.
pub(crate) fn ask(missing: Option<&Path>) -> Result<Option<PathBuf>> {
    let exe = std::env::current_exe().context("Failed to locate the app's executable")?;
    let mut command = Command::new(exe);
    command.arg(PICK_ARG);
    if let Some(missing) = missing {
        command.arg(missing);
    }
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("Failed to ask for a workspace")?;
    Ok(parse_answer(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_answer(stdout: &str) -> Option<PathBuf> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(RESULT_PREFIX))
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// `Some` when this process was started to show the dialog; the inner value
/// is the missing workspace, if that is why it is asked.
pub(crate) fn requested(args: &[OsString]) -> Option<Option<PathBuf>> {
    let at = args.iter().position(|arg| arg.to_str() == Some(PICK_ARG))?;
    Some(args.get(at + 1).map(PathBuf::from))
}

/// The picker process: a Tauri app with no window that shows the dialog,
/// prints the chosen folder and exits.
pub(crate) fn run(mut context: tauri::Context, missing: Option<PathBuf>) {
    context.config_mut().app.windows.clear();
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            let app = app.handle().clone();
            // A blocking dialog must not be shown from the main thread, which
            // runs the event loop the dialog depends on.
            std::thread::spawn(move || {
                let title = match &missing {
                    Some(dir) => format!(
                        "Workspace not found: {}. Choose a workspace folder",
                        dir.display()
                    ),
                    None => "Choose a workspace folder for Modular Agent".to_string(),
                };
                let mut dialog = app.dialog().file().set_title(title);
                if let Some(home) = std::env::home_dir() {
                    dialog = dialog.set_directory(home);
                }
                let picked = dialog
                    .blocking_pick_folder()
                    .and_then(|folder| folder.into_path().ok());
                if let Some(dir) = picked {
                    println!("{RESULT_PREFIX}{}", dir.display());
                }
                app.exit(0);
            });
            Ok(())
        })
        .run(context);
    if let Err(e) = result {
        eprintln!("Failed to ask for a workspace: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answer_is_the_marked_line() {
        assert_eq!(
            parse_answer("noise\nworkspace=C:\\a b\\ws\r\nmore\n"),
            Some(PathBuf::from("C:\\a b\\ws"))
        );
        assert_eq!(parse_answer("noise\n"), None);
        assert_eq!(parse_answer("workspace=\n"), None);
        assert_eq!(parse_answer(""), None);
    }

    #[test]
    fn picker_mode_is_recognized() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(requested(&args(&["--workspace", "ws"])), None);
        assert_eq!(requested(&args(&[PICK_ARG])), Some(None));
        assert_eq!(
            requested(&args(&[PICK_ARG, "gone"])),
            Some(Some(PathBuf::from("gone")))
        );
    }
}
