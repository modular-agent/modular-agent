//! One running app per workspace. Starting the app on a workspace that is
//! already open brings that app's window to the front instead; a different
//! workspace starts its own process alongside.
//!
//! tauri-plugin-single-instance keys on the app identifier on Windows and
//! macOS, so it cannot tell workspaces apart.

use std::path::Path;

use anyhow::{Context as _, Result};
use tauri::AppHandle;

use crate::modular_agent_desktop::window;

/// Held by the first app on a workspace; later launches connect to it.
pub(crate) struct InstanceListener(platform::Listener);

/// Claims `workspace` for this process. `None` means another process already
/// has it open and has been asked to show its window.
pub(crate) async fn acquire(workspace: &Path) -> Result<Option<InstanceListener>> {
    let key = workspace_key(workspace)
        .with_context(|| format!("Failed to resolve workspace {}", workspace.display()))?;
    let listener = platform::acquire(key)
        .await
        .context("Failed to check for a running instance")?;
    Ok(listener.map(InstanceListener))
}

impl InstanceListener {
    /// Shows the main window each time another launch asks for this workspace.
    pub(crate) fn serve(self, app: AppHandle) {
        tauri::async_runtime::spawn(async move {
            let result = platform::serve(self.0, || {
                log::info!("show main window");
                window::show_main(&app).unwrap_or_else(|e| {
                    log::error!("Failed to show main window: {}", e);
                });
            })
            .await;
            if let Err(e) = result {
                log::error!("Instance listener stopped: {}", e);
            }
        });
    }
}

/// FNV-1a of the canonical path. Two builds of the app must agree on the key,
/// which std's `DefaultHasher` does not promise across Rust releases.
fn workspace_key(workspace: &Path) -> std::io::Result<u64> {
    let canonical = std::fs::canonicalize(workspace)?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(hash)
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

    const ERROR_PIPE_BUSY: i32 = 231;

    pub(super) struct Listener {
        name: String,
        server: NamedPipeServer,
    }

    pub(super) async fn acquire(key: u64) -> io::Result<Option<Listener>> {
        let name = format!(r"\\.\pipe\modular-agent-{key:016x}");
        // The first app can be between two pipe instances (busy) or exiting
        // (gone) at the moment we look, so try a few times before giving up.
        for _ in 0..40 {
            match ServerOptions::new().first_pipe_instance(true).create(&name) {
                Ok(server) => return Ok(Some(Listener { name, server })),
                // Windows reports an existing pipe of this name as access denied.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
                Err(e) => return Err(e),
            }

            // Only the foreground process may bring a window to the front.
            // That is us, so pass the right on before the first app is asked.
            // SAFETY: plain Win32 call, no pointers involved.
            unsafe { AllowSetForegroundWindow(ASFW_ANY) };
            match ClientOptions::new().open(&name) {
                Ok(_) => return Ok(None),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Err(io::Error::other(format!("{name} did not respond")))
    }

    pub(super) async fn serve(listener: Listener, mut on_launch: impl FnMut()) -> io::Result<()> {
        let Listener { name, mut server } = listener;
        loop {
            server.connect().await?;
            // Replacing `server` drops the connected instance, so the next one
            // has to exist first or the name would be free for a moment.
            server = ServerOptions::new().create(&name)?;
            on_launch();
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::io;

    use tokio::net::{UnixListener, UnixStream};

    pub(super) type Listener = UnixListener;

    pub(super) async fn acquire(key: u64) -> io::Result<Option<Listener>> {
        // The runtime directory is per user; /tmp is the fallback where there
        // is none (macOS, whose temporary directory is per user anyway).
        let path = dirs::runtime_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("modular-agent-{key:016x}.sock"));
        if UnixStream::connect(&path).await.is_ok() {
            return Ok(None);
        }
        // A socket nobody answers on was left behind by an app that did not
        // exit cleanly; bind fails while the file exists.
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        UnixListener::bind(&path).map(Some)
    }

    pub(super) async fn serve(listener: Listener, mut on_launch: impl FnMut()) -> io::Result<()> {
        loop {
            listener.accept().await?;
            on_launch();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_ignores_how_the_path_is_written() {
        let dir = std::env::temp_dir().join(format!("ma-instance-key-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();

        let key = workspace_key(&dir).unwrap();
        assert_eq!(key, workspace_key(&dir.join("sub").join("..")).unwrap());
        assert_ne!(key, workspace_key(&dir.join("sub")).unwrap());
        // Windows paths are case-insensitive; canonicalize returns the case on disk.
        #[cfg(windows)]
        assert_eq!(
            key,
            workspace_key(Path::new(&dir.to_string_lossy().to_uppercase())).unwrap()
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn second_acquire_on_a_workspace_notifies_the_first() {
        let dir = std::env::temp_dir().join(format!("ma-instance-acquire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let first = acquire(&dir).await.unwrap().expect("first claims it");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(platform::serve(first.0, move || {
            let _ = tx.send(());
        }));

        for _ in 0..2 {
            assert!(acquire(&dir).await.unwrap().is_none());
            rx.recv().await.expect("first is told about the launch");
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
