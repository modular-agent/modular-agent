#![recursion_limit = "256"]

use tauri::{AppHandle, Manager};
use tauri_plugin_log::{Target, TargetKind};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

mod modules;

mod modular_agent_desktop;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Before the builder: a launch on a workspace that is already open ends
    // here, without creating a window of its own.
    let workspace_dir = modular_agent_desktop::app::init_workspace_dir().unwrap_or_else(|e| {
        eprintln!("{e:#}");
        std::process::exit(1);
    });
    let instance =
        tauri::async_runtime::block_on(modular_agent_desktop::instance::acquire(&workspace_dir))
            .unwrap_or_else(|e| {
                eprintln!("{e:#}");
                std::process::exit(1);
            });
    let Some(instance) = instance else {
        return;
    };

    tauri::Builder::default()
        .plugin(
            tauri_plugin_log::Builder::new()
                .targets([
                    Target::new(TargetKind::Stdout),
                    Target::new(TargetKind::LogDir { file_name: None }),
                    Target::new(TargetKind::Webview),
                ])
                .level(log::LevelFilter::Info)
                .level_for(
                    "modular_agent_desktop_lib",
                    if cfg!(debug_assertions) {
                        log::LevelFilter::Debug
                    } else {
                        log::LevelFilter::Info
                    },
                )
                // Log node records (ModuleLog events), debug level included.
                .level_for("modular_agent::patch", log::LevelFilter::Debug)
                // Suppress known harmless tao warning on Windows:
                // "RedrawEventsCleared emitted without explicit MainEventsCleared"
                // See: https://github.com/tauri-apps/tao/issues/872
                .level_for(
                    "tao::platform_impl::platform::event_loop::runner",
                    log::LevelFilter::Error,
                )
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_modular_agent::init())
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .setup(move |app| {
            log::info!("Workspace: {}", workspace_dir.display());
            instance.serve(app.handle().clone());

            if let Some(window) = app.get_webview_window("main") {
                #[cfg(not(target_os = "macos"))]
                window.set_decorations(false).unwrap_or_else(|e| {
                    log::error!("Failed to set decorations: {}", e);
                });
                if let Ok(title) = window.title() {
                    let title = modular_agent_desktop::app::title_with_workspace(&title);
                    window.set_title(&title).unwrap_or_else(|e| {
                        log::error!("Failed to set window title: {}", e);
                    });
                }
            }

            let app_handle = app.handle().clone();
            tauri::async_runtime::block_on(async move {
                modular_agent_desktop::settings::init(&app_handle).unwrap_or_else(|e| {
                    panic!("Failed to initialize settings: {}", e);
                });
                modular_agent_desktop::tray::init(&app_handle).unwrap_or_else(|e| {
                    log::error!("Failed to initialize tray: {}", e);
                    app_handle.exit(1);
                });
                modular_agent_desktop::app::init(&app_handle).unwrap_or_else(|e| {
                    log::error!("Failed to initialize module: {}", e);
                    app_handle.exit(1);
                });
                modular_agent_desktop::settings::apply_workspace_global_configs(&app_handle);
                modular_agent_desktop::autostart::init(&app_handle).unwrap_or_else(|e| {
                    log::error!("Failed to initialize autostart: {}", e);
                });
                modular_agent_desktop::shortcut::init(&app_handle).unwrap_or_else(|e| {
                    log::error!("Failed to initialize shortcut: {}", e);
                });

                let app_handle2 = app_handle.clone();
                ctrlc::set_handler(move || {
                    app_handle2.exit(0);
                })
                .unwrap_or_else(|e| {
                    log::error!("Failed to set ctrl-c handler: {}", e);
                    app_handle.exit(1);
                });
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            exit_app_cmd,
            modular_agent_desktop::app::new_patch_with_name_cmd,
            modular_agent_desktop::app::move_patch_cmd,
            modular_agent_desktop::app::move_folder_cmd,
            modular_agent_desktop::app::rename_patch_cmd,
            modular_agent_desktop::app::rename_folder_cmd,
            modular_agent_desktop::app::delete_patch_cmd,
            modular_agent_desktop::app::delete_folder_cmd,
            modular_agent_desktop::app::close_patch_cmd,
            modular_agent_desktop::app::import_patch_cmd,
            modular_agent_desktop::app::save_patch_cmd,
            modular_agent_desktop::app::save_as_patch_cmd,
            modular_agent_desktop::app::start_patch_cmd,
            modular_agent_desktop::app::stop_patch_cmd,
            modular_agent_desktop::app::get_dir_entries_cmd,
            modular_agent_desktop::app::open_patch_cmd,
            modular_agent_desktop::app::get_workspace_cmd,
            modular_agent_desktop::app::get_auto_start_patches_cmd,
            modular_agent_desktop::app::set_patch_auto_start_cmd,
            modular_agent_desktop::settings::get_core_settings_cmd,
            modular_agent_desktop::settings::set_core_settings_cmd,
            modular_agent_desktop::settings::get_settings_sources_cmd,
            modular_agent_desktop::settings::get_mcp_server_settings_cmd,
            modular_agent_desktop::settings::set_mcp_server_setting_cmd,
            modular_agent_desktop::settings::regenerate_mcp_server_token_cmd,
            modular_agent_desktop::settings::get_global_configs_cmd,
            modular_agent_desktop::settings::set_global_config_cmd,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                #[cfg(not(target_os = "macos"))]
                {
                    window.hide().unwrap();
                }
                #[cfg(target_os = "macos")]
                {
                    tauri::AppHandle::hide(window.app_handle()).unwrap();
                }
                api.prevent_close();

                let run_in_background = {
                    let app = window.app_handle();
                    let core_settings = app
                        .state::<parking_lot::Mutex<modular_agent_desktop::settings::CoreSettings>>(
                        );
                    let guard = core_settings.lock();
                    guard.run_in_background
                };
                if !run_in_background {
                    log::info!("Exiting ModularAgent Desktop...");
                    window.app_handle().exit(0);
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            tauri::RunEvent::Ready => {
                tauri::async_runtime::block_on(async move {
                    modular_agent_desktop::app::ready(app)
                        .await
                        .unwrap_or_else(|e| {
                            log::error!("Failed to start modules: {}", e);
                        });
                    modular_agent_desktop::settings::init_mcp_server(app).await;
                    log::info!("Module Module Desktop is ready.");
                });
            }
            tauri::RunEvent::Exit => {
                log::info!("Exiting Module Module Desktop...");
                tauri::async_runtime::block_on(async move {
                    modular_agent_desktop::window::hide_main(app).unwrap_or_else(|e| {
                        log::error!("Failed to hide main window: {}", e);
                    });
                    app.save_window_state(StateFlags::all())
                        .unwrap_or_else(|e| {
                            log::error!("Failed to save window state: {}", e);
                        });
                    modular_agent_desktop::app::quit(app);
                    modular_agent_desktop::settings::quit(app);
                });
            }
            _ => {}
        });
}

#[tauri::command]
fn exit_app_cmd(app: AppHandle) -> Result<(), String> {
    // The application will not exit immediately;
    // the Exit event processing above will be executed.
    app.exit(0);
    Ok(())
}
