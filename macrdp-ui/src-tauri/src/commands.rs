use std::sync::Arc;

use tauri::Emitter;
use tauri::Manager;
use tauri::State;
use tauri_plugin_autostart::ManagerExt;

use serde::Serialize;

use crate::database::Database;
use crate::event_bridge::TauriEventBridge;
use crate::state::{AppState, ServerStatus};

/// Response from `set_config` indicating whether the server must be restarted.
#[derive(Debug, Clone, Serialize)]
pub struct SetConfigResponse {
    pub restart_required: bool,
}

#[tauri::command]
pub async fn start_server(app: tauri::AppHandle) -> Result<ServerStatus, String> {
    let state = app.state::<Arc<AppState>>();

    // Serialize the full operation so two windows cannot start duplicate servers.
    let mut guard = state.server_handle.lock().await;
    if let Some(handle) = guard.as_ref() {
        if handle.status().running {
            tracing::info!("Server already running");
            return Ok(state.status.lock().unwrap().clone());
        }
        // System Stop Sharing ends the server without going through this command.
        // Reap its handle before allowing the user to start sharing again.
        handle.stop().await.map_err(|e| format!("Failed to stop server: {e}"))?;
        *guard = None;
    }

    // Load configuration from UI config
    let config = state.ui_config.lock().await.to_server_config();

    // Create the event bridge
    let bridge = TauriEventBridge::new(app.clone());

    // Start the server in-process
    let handle = macrdp_core::start_server(config, bridge)
        .await
        .map_err(|e| format!("Failed to start server: {e:#}"))?;

    let port = handle.port();
    tracing::info!(port, "Server started successfully");

    let status = handle.status();
    *state.status.lock().unwrap() = status.clone();
    *guard = Some(handle);

    let _ = app.emit("server-status", &status);

    Ok(status)
}

#[tauri::command]
pub async fn restart_server(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<ServerStatus, String> {
    // Keep the entire handoff inside one command. Losing the remote session
    // must never leave a second start command for the client to issue.
    let mut guard = state.server_handle.lock().await;
    let Some(old) = guard.as_ref().filter(|handle| handle.status().running) else {
        return Err(if state.ui_config.lock().await.language.resolved() == "zh" {
            "RDP 服务未运行"
        } else {
            "The RDP service is not running"
        }.into());
    };
    let config = state.ui_config.lock().await.to_server_config();
    let restarting = ServerStatus { state: "restarting".into(), ..old.status() };
    *state.status.lock().unwrap() = restarting.clone();
    let _ = app.emit("server-status", &restarting);

    let result = old.restart(config, TauriEventBridge::new(app.clone())).await;
    if let Ok(next) = &result {
        *guard = Some(Arc::clone(next));
        let metrics = macrdp_core::Metrics::default();
        *state.metrics.lock().unwrap() = metrics.clone();
        let _ = app.emit("metrics", &metrics);
        let _ = app.emit_to("main", "server-restarted", ());
    }
    // On preparation failure the original listener and client are still live.
    let status = guard.as_ref().unwrap().status();
    *state.status.lock().unwrap() = status.clone();
    let _ = app.emit("server-status", &status);
    result.map(|_| status).map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn stop_server(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<ServerStatus, String> {
    tracing::info!("stop_server called");

    let mut guard = state.server_handle.lock().await;
    if let Some(handle) = guard.as_ref() {
        let stopping = ServerStatus {
            running: true,
            state: "stopping".to_string(),
            uptime_secs: handle.status().uptime_secs,
            port: Some(handle.port()),
        };
        *state.status.lock().unwrap() = stopping.clone();
        let _ = app.emit("server-status", &stopping);
        handle
            .stop()
            .await
            .map_err(|e| format!("Failed to stop server: {}", e))?;
    }
    *guard = None;

    // Update status
    {
        let mut status = state.status.lock().unwrap();
        status.running = false;
        status.state = "stopped".to_string();
        status.uptime_secs = 0;
        status.port = None;
    }
    let _ = app.emit(
        "server-status",
        &*state.status.lock().unwrap(),
    );

    // Clear metrics and connections
    {
        let mut metrics = state.metrics.lock().unwrap();
        *metrics = macrdp_core::Metrics::default();
        let _ = app.emit("metrics", &*metrics);
    }
    {
        let mut connections = state.connections.lock().unwrap();
        connections.clear();
    }

    Ok(state.status.lock().unwrap().clone())
}

#[tauri::command]
pub async fn get_server_status(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    // Pending operations publish their own state; status queries must not wait for them.
    {
        if let Ok(guard) = state.server_handle.try_lock() {
            if let Some(ref handle) = *guard {
                let mut status = state.status.lock().unwrap();
                if status.state != "starting" && status.state != "stopping" {
                    *status = handle.status();
                }
            }
        }
    }
    let status = state.status.lock().unwrap().clone();
    serde_json::to_value(&status).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_metrics(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let metrics = state.metrics.lock().unwrap().clone();
    serde_json::to_value(&metrics).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_connections(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let connections = state.connections.lock().unwrap().clone();
    serde_json::to_value(&connections).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_permissions() -> Result<serde_json::Value, String> {
    let perms = macrdp_core::permissions::check_permissions();
    serde_json::to_value(&perms).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_language(state: State<'_, Arc<AppState>>) -> Result<&'static str, String> {
    Ok(state.ui_config.lock().await.language.resolved())
}

#[tauri::command]
pub async fn get_config(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let config = state.ui_config.lock().await.clone();
    serde_json::to_value(&config).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_privacy_screen_state(state: State<'_, Arc<AppState>>) -> Result<macrdp_core::PrivacyScreenState, String> {
    if let Some(handle) = state.server_handle.lock().await.as_ref() {
        if handle.status().running { return Ok(handle.privacy_screen_state()); }
    }
    Ok(macrdp_core::PrivacyScreenState {
        enabled: state.ui_config.lock().await.privacy_screen, active: false, error: None,
    })
}

#[tauri::command]
pub async fn get_display_state(state: State<'_, Arc<AppState>>) -> Result<macrdp_core::DisplayState, String> {
    if let Some(handle) = state.server_handle.lock().await.as_ref() {
        if handle.status().running { return Ok(handle.display_state()); }
    }
    let target = state.ui_config.lock().await.display_target.clone();
    Ok(macrdp_core::DisplayState {
        target, applied_target: None,
        displays: macrdp_core::list_displays().map_err(|e| e.to_string())?, error: None,
    })
}

#[tauri::command]
pub fn get_keyboard_keys() -> &'static [macrdp_core::KeyOption] {
    macrdp_core::KEY_OPTIONS
}

#[tauri::command]
pub async fn set_keyboard_recording(
    session: Option<u32>,
    window: tauri::WebviewWindow,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    if session.is_some() && !window.is_focused().map_err(|e| e.to_string())? {
        return Err("The mapping editor must be focused".into());
    }
    if let Some(handle) = state.server_handle.lock().await.as_ref() {
        handle.set_keyboard_recording(session);
    }
    Ok(())
}

#[tauri::command]
pub async fn set_config(
    app: tauri::AppHandle,
    key: String,
    value: serde_json::Value,
    state: State<'_, Arc<AppState>>,
) -> Result<SetConfigResponse, String> {
    tracing::info!(%key, "Updating configuration");

    let mut guard = state.server_handle.lock().await;
    let (restart_required, previous_port) = {
        let mut config = state.ui_config.lock().await;
        let mut updated = config.clone();
        let restart = updated.set_field(&key, &value)?;
        if (key == "port" && updated.port == config.port)
            || (matches!(key.as_str(), "username" | "password")
                && updated.username == config.username && updated.password == config.password)
        {
            return Ok(SetConfigResponse { restart_required: false });
        }
        let previous_port = config.port;
        updated.save()?;
        *config = updated;
        if key == "language" {
            let _ = app.emit("language-changed", config.language.resolved());
        }
        (restart, previous_port)
    };

    // Serialize configuration with start/stop and any port migration.
    {
        if let Some(handle) = guard.as_ref() {
            let config = state.ui_config.lock().await;
            match key.as_str() {
                "privacy_screen" => handle.update_config(macrdp_core::ConfigUpdate::PrivacyScreen(config.privacy_screen)),
                "display_target" => handle.update_config(macrdp_core::ConfigUpdate::DisplayTarget(config.display_target.clone())),
                "frame_rate" => handle.update_config(macrdp_core::ConfigUpdate::FrameRate(config.frame_rate)),
                "bitrate_mbps" => handle.update_config(macrdp_core::ConfigUpdate::BitrateKbps(config.bitrate_mbps * 1000)),
                "log_level" => handle.update_config(macrdp_core::ConfigUpdate::LogLevel(config.log_level.clone())),
                "show_cursor" => handle.update_config(macrdp_core::ConfigUpdate::ShowCursor(config.show_cursor)),
                "resolution" | "hidpi_scale" => handle.update_config(macrdp_core::ConfigUpdate::Resolution(config.resolution.clone())),
                "encoder" => handle.update_config(macrdp_core::ConfigUpdate::Encoder(config.encoder.clone())),
                "chroma_mode" => handle.update_config(macrdp_core::ConfigUpdate::ChromaMode(config.chroma_mode.clone())),
                "keyboard_mappings" => handle.update_keyboard_mappings(config.keyboard_mappings.clone()),
                "disconnect_action" => handle.update_config(macrdp_core::ConfigUpdate::DisconnectAction(config.disconnect_action)),
                "username" | "password" => handle.update_config(macrdp_core::ConfigUpdate::Credentials {
                    username: config.username.clone(),
                    password: config.password.clone(),
                }),
                // port: auto-restart needed (can't rebind TCP listener)
                "port" => { /* handled below */ }
                _ => {}
            }
        }
    }

    if key == "port" {
        if let Some(old) = guard.as_ref().filter(|handle| handle.status().running) {
            let config = state.ui_config.lock().await.to_server_config();
            if old.port() != config.port {
                let bridge = TauriEventBridge::new(app.clone());
                let result = macrdp_core::start_server(config, bridge).await;
                if let Ok(new_handle) = &result {
                    old.stop().await.map_err(|error| error.to_string())?;
                    *guard = Some(Arc::clone(new_handle));
                }
                // Both a failed start and the old server's shutdown emit status changes.
                let status = guard.as_ref().unwrap().status();
                *state.status.lock().unwrap() = status.clone();
                let _ = app.emit("server-status", &status);
                if let Err(error) = result {
                    let mut config = state.ui_config.lock().await;
                    config.port = previous_port;
                    config.save().map_err(|save| format!("Port change failed: {error:#}. Could not restore configuration: {save}"))?;
                    return Err(format!("Port change failed, previous listener retained: {error:#}"));
                }
            }
        }
    }

    Ok(SetConfigResponse { restart_required })
}

#[tauri::command]
pub async fn get_logs(
    limit: Option<usize>,
) -> Result<Vec<serde_json::Value>, String> {
    let limit = limit.unwrap_or(500);

    // Read from log file (lock-free read, writer holds its own lock)
    let Some(path) = macrdp_core::log_file_path() else {
        return Ok(Vec::new());
    };
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let entries: Vec<serde_json::Value> = content
        .lines()
        .rev()
        .take(limit)
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    Ok(entries)
}

#[tauri::command]
pub fn get_connection_history(
    limit: Option<u32>,
    offset: Option<u32>,
    db: State<'_, Arc<Database>>,
) -> Result<Vec<serde_json::Value>, String> {
    db.get_connection_history(limit.unwrap_or(50), offset.unwrap_or(0))
}

#[tauri::command]
pub fn get_traffic_stats(
    days: Option<u32>,
    db: State<'_, Arc<Database>>,
) -> Result<Vec<serde_json::Value>, String> {
    db.get_traffic_stats(days.unwrap_or(30))
}

#[tauri::command]
pub fn show_main_window(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        window.show().map_err(|e: tauri::Error| e.to_string())?;
        window
            .unminimize()
            .map_err(|e: tauri::Error| e.to_string())?;
        window
            .set_focus()
            .map_err(|e: tauri::Error| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn open_system_preferences(app: tauri::AppHandle, pane: String) -> Result<(), String> {
    let language = app.state::<Arc<AppState>>().ui_config.lock().await.language;
    crate::permissions::open_system_preferences(&app, &pane, language.resolved() == "zh")
}

#[tauri::command]
pub async fn quit_app(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    // Stop the server if running
    let handle = {
        let mut guard = state.server_handle.lock().await;
        guard.take()
    };

    if let Some(handle) = handle {
        if let Err(e) = handle.stop().await {
            tracing::warn!("Error stopping server during quit: {}", e);
        }
    }

    app.exit(0);
    Ok(())
}

#[tauri::command]
pub fn get_autostart(app: tauri::AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_autostart(
    enabled: bool,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let autolaunch = app.autolaunch();
    if enabled {
        autolaunch
            .enable()
            .map_err(|e| format!("Failed to enable autostart: {}", e))?;
    } else {
        autolaunch
            .disable()
            .map_err(|e| format!("Failed to disable autostart: {}", e))?;
    }
    Ok(())
}
