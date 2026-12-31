mod about;
mod commands;
mod database;
mod event_bridge;
mod permissions;
mod state;
mod tray;
mod ui_config;

use std::sync::Arc;

use tauri::Manager;
use tauri_plugin_autostart::MacosLauncher;

use database::Database;

pub fn run() {
    // Load UI config early to get log level
    let ui_config = ui_config::UiConfig::load().unwrap_or_default();
    let mut context = tauri::generate_context!();
    if ui_config.silent_start {
        // Set visibility before Tauri creates the window to avoid a startup flash.
        for window in &mut context.config_mut().app.windows {
            if window.label == "main" {
                window.visible = false;
                window.focus = false;
            }
        }
    }
    let log_level = ui_config.log_level.clone();
    let mut filter = format!("macrdp_ui={log_level},macrdp_core={log_level},{log_level}");
    if log_level == "warn" {
        filter.push_str(",clipboard_files=info,clipboard_images=info");
    }
    // A single diagnostic launch can enable media counters without turning
    // on per-packet traces or changing the user's saved log level.
    if std::env::var("MACRDP_PERF_LOG").as_deref() == Ok("debug") {
        filter.push_str(",macrdp_perf=debug");
    }

    // Initialize log file + tracing with log bridge layer
    let log_path = macrdp_core::init_log_file();
    eprintln!("Log file: {} (level: {})", log_path.display(), log_level);

    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(&filter))
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(macrdp_core::LogBridgeLayer::new())
        .init();

    tracing::info!("macrdp-ui starting...");

    let mut app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // Restore the main window when a second instance is launched.
            if let Err(error) = commands::show_main_window(app.clone()) {
                tracing::warn!(%error, "Failed to restore main window");
            }
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![]),
        ))
        .setup(move |app| {
            let handle = app.handle().clone();
            let start_server_on_launch = ui_config.start_server_on_launch;
            app.manage(Arc::new(state::AppState::new(ui_config)));

            // Database for logs and history
            let db_path = dirs::data_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join("macrdp")
                .join("macrdp.db");
            if let Some(parent) = db_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let database = Arc::new(Database::new(&db_path)?);
            app.manage(database);

            // Setup tray icon
            tray::setup_tray(&handle)?;

            // Intercept main window close — hide instead of quit
            if let Some(window) = app.get_webview_window("main") {
                let w = window.clone();
                window.on_window_event(move |event| {
                    if matches!(event, tauri::WindowEvent::Focused(false) | tauri::WindowEvent::CloseRequested { .. }) {
                        let state = w.state::<Arc<state::AppState>>().inner().clone();
                        tauri::async_runtime::spawn(async move {
                            if let Some(handle) = state.server_handle.lock().await.as_ref() {
                                handle.set_keyboard_recording(None);
                            }
                        });
                    }
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = w.hide();
                    }
                });
            }

            // Hide popover on blur
            if let Some(popover) = app.get_webview_window("popover") {
                let p = popover.clone();
                popover.on_window_event(move |event| {
                    if let tauri::WindowEvent::Focused(false) = event {
                        let _ = p.hide();
                    }
                });
            }

            if start_server_on_launch {
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = commands::start_server(handle).await {
                        tracing::error!(%error, "Failed to start RDP on launch");
                    }
                });
            } else {
                // Starting the server already requests these permissions.
                std::thread::spawn(|| {
                    let perms = macrdp_core::permissions::request_permissions();
                    tracing::info!(?perms, "Startup permission request completed");
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::start_server,
            commands::restart_server,
            commands::stop_server,
            commands::get_server_status,
            commands::get_metrics,
            commands::get_connections,
            commands::get_permissions,
            commands::get_language,
            commands::get_config,
            commands::get_display_state,
            commands::get_privacy_screen_state,
            commands::get_keyboard_keys,
            commands::set_keyboard_recording,
            commands::set_config,
            commands::get_logs,
            commands::get_connection_history,
            commands::get_traffic_stats,
            about::check_for_updates,
            about::open_about_link,
            commands::show_main_window,
            commands::open_system_preferences,
            permissions::reveal_current_app,
            commands::quit_app,
            commands::get_autostart,
            commands::set_autostart,
        ])
        .build(context)
        .expect("error while building macrdp-ui");

    // Set the runtime policy before launch so it does not override LSUIElement.
    #[cfg(target_os = "macos")]
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);

    app.run(|_, _| {});
}
