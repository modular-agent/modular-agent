// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// Tauri embeds the Windows Common Controls manifest in the binary target.
#[cfg(test)]
mod tests;

fn main() {
    modular_agent_desktop_lib::run()
}
