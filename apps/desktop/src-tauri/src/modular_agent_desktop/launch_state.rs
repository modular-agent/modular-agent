//! What the app remembers from one launch to the next: the workspaces it has
//! opened and the one the OS opens at login.
//!
//! Kept in `state.json` in the user's config directory, not in the Tauri
//! store: the workspace is decided before the Tauri app exists. It is state,
//! not a setting, so it stays out of `settings.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "state.json";
const MAX_RECENT: usize = 10;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct LaunchState {
    /// Most recent first. The first is what a launch without `--workspace`
    /// opens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) recent_workspaces: Vec<PathBuf>,

    /// The workspace the login entry opens, while autostart is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) autostart_workspace: Option<PathBuf>,
}

impl LaunchState {
    /// A missing or unreadable file is an empty state: the app then asks
    /// which workspace to open, and the next save replaces the file.
    pub(crate) fn load(config_dir: &Path) -> Self {
        std::fs::read_to_string(config_dir.join(STATE_FILE))
            .ok()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, config_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(config_dir)?;
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(config_dir.join(STATE_FILE), json)
    }

    pub(crate) fn last_workspace(&self) -> Option<&Path> {
        self.recent_workspaces.first().map(PathBuf::as_path)
    }

    /// Moves `workspace` to the front of the recent list.
    pub(crate) fn opened(&mut self, workspace: &Path) {
        self.recent_workspaces.retain(|dir| dir != workspace);
        self.recent_workspaces.insert(0, workspace.to_path_buf());
        self.recent_workspaces.truncate(MAX_RECENT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opened_moves_to_the_front_and_caps_the_list() {
        let mut state = LaunchState::default();
        assert_eq!(state.last_workspace(), None);

        for i in 0..12 {
            state.opened(Path::new(&format!("ws{i}")));
        }
        assert_eq!(state.recent_workspaces.len(), MAX_RECENT);
        assert_eq!(state.last_workspace(), Some(Path::new("ws11")));

        state.opened(Path::new("ws5"));
        assert_eq!(state.recent_workspaces.len(), MAX_RECENT);
        assert_eq!(state.last_workspace(), Some(Path::new("ws5")));
        assert_eq!(state.recent_workspaces[1], Path::new("ws11"));
    }

    #[test]
    fn saves_and_loads_and_survives_a_broken_file() {
        // Not created up front: the config directory need not exist yet.
        let config_dir =
            std::env::temp_dir().join(format!("ma-launch-state-{}", std::process::id()));
        assert_eq!(LaunchState::load(&config_dir), LaunchState::default());

        let mut state = LaunchState::default();
        state.opened(Path::new("a"));
        state.autostart_workspace = Some("a".into());
        state.save(&config_dir).unwrap();
        assert_eq!(LaunchState::load(&config_dir), state);

        std::fs::write(config_dir.join(STATE_FILE), "{").unwrap();
        assert_eq!(LaunchState::load(&config_dir), LaunchState::default());

        std::fs::remove_dir_all(&config_dir).unwrap();
    }
}
