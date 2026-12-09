#![recursion_limit = "256"]

use modular_agent_core::ModularAgent;
use std::time::Duration;
use tauri::{
    Manager, RunEvent, Runtime,
    plugin::{Builder, TauriPlugin},
};

mod commands;
mod error;

pub use error::{Error, Result};

/// Extensions to [`tauri::App`], [`tauri::AppHandle`] and [`tauri::Window`] to access the ma APIs.
pub trait ModularAgentExt<R: Runtime> {
    fn ma(&self) -> &ModularAgent;
}

impl<R: Runtime, T: Manager<R>> crate::ModularAgentExt<R> for T {
    fn ma(&self) -> &ModularAgent {
        self.state::<ModularAgent>().inner()
    }
}

/// Initializes the plugin.
pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("modular-agent")
        .invoke_handler(tauri::generate_handler![
            // Patch management
            commands::new_patch,
            commands::add_patch,
            commands::add_patch_with_name,
            commands::remove_patch,
            commands::start_patch,
            commands::stop_patch,
            commands::open_patch_from_file,
            commands::save_patch,
            commands::get_patch_spec,
            commands::update_patch_spec,
            commands::get_patch_info,
            commands::get_patch_infos,
            // Instances
            commands::get_patch_instances,
            commands::get_instance_spec,
            // Frames
            commands::add_frame,
            commands::update_frame_spec,
            commands::remove_frame,
            commands::set_module_frame,
            // Module management
            commands::get_module_definition,
            commands::get_module_definitions,
            commands::get_module_spec,
            commands::update_module_spec,
            commands::new_module_spec,
            commands::add_module,
            commands::remove_module,
            commands::add_connection,
            commands::remove_connection,
            commands::add_modules_and_connections,
            commands::start_module,
            commands::stop_module,
            commands::get_module_statuses,
            commands::set_module_configs,
            commands::get_global_configs,
            commands::get_global_configs_map,
            commands::set_global_configs,
            commands::set_global_configs_map,
            commands::write_channel,
        ])
        .setup(|app, _api| {
            let ma = ModularAgent::init()?.with_origin("desktop");
            app.manage(ma);
            Ok(())
        })
        .on_event(|app, event| match event {
            RunEvent::Ready => {
                tauri::async_runtime::block_on(async move {
                    let ma = app.state::<ModularAgent>();
                    ma.ready().await.unwrap();
                });
            }
            RunEvent::Exit => {
                let ma = app.state::<ModularAgent>();
                // Stop running patches and reap MCP child processes before the process ends.
                if let Err(e) = tauri::async_runtime::block_on(ma.shutdown(Duration::from_secs(5)))
                {
                    eprintln!("Shutdown error: {}", e);
                }
            }
            _ => {}
        })
        .build()
}
