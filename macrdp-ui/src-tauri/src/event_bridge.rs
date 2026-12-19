//! Bridge between macrdp-core's ServerEventHandler callbacks and Tauri state/events.
//!
//! The ServerEventHandler callbacks are called from sync context (server/metrics thread).
//! Status transitions are applied synchronously so a queued "starting" update cannot
//! overwrite a completed start. Other state uses tokio::spawn for async locks.

use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager};

use macrdp_core::{
    ConnectionEvent, LogEntry, Metrics, ServerEventHandler, ServerStatus,
};

use crate::database::Database;
use crate::state::{AppState, Connection};

/// Maximum number of log entries to keep in memory.
const MAX_LOG_ENTRIES: usize = 5000;

/// Implements ServerEventHandler by forwarding events to Tauri state and emitting frontend events.
pub struct TauriEventBridge {
    app: AppHandle,
}

impl TauriEventBridge {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl ServerEventHandler for TauriEventBridge {
    fn on_recorded_key(&self, key: macrdp_core::RecordedKey) {
        let _ = self.app.emit_to("main", "recorded-key", key);
    }

    fn on_status_change(&self, status: ServerStatus) {
        if let Some(state) = self.app.try_state::<Arc<AppState>>() {
            let mut current = state.status.lock().unwrap();
            // The restart command publishes the final status after handoff.
            if current.state == "restarting" {
                return;
            }
            *current = status.clone();
        }
        let _ = self.app.emit("server-status", &status);
    }

    fn on_metrics(&self, metrics: Metrics) {
        let app = self.app.clone();
        tokio::spawn(async move {
            if let Some(state) = app.try_state::<Arc<AppState>>() {
                *state.metrics.lock().await = metrics.clone();
                // A static desktop can have zero bitrate while still connected.
                let connected = metrics.timestamp != 0 && !state.connections.lock().await.is_empty();
                let status = if connected { "connected" } else { "running" };
                crate::tray::update_tray_status(&app, status, &metrics);
            }
            let _ = app.emit("metrics", &metrics);
        });
    }

    fn on_connection(&self, event: ConnectionEvent) {
        let app = self.app.clone();
        let event_clone = event.clone();
        tokio::spawn(async move {
            if let Some(state) = app.try_state::<Arc<AppState>>() {
                match &event_clone {
                    ConnectionEvent::Connected(info) => {
                        let conn = Connection {
                            client_ip: info.client_ip.clone(),
                            client_name: info.client_name.clone(),
                            connected_at: info.connected_at.clone(),
                            bytes_total: 0,
                        };
                        let mut guard = state.connections.lock().await;
                        guard.push(conn);
                    }
                    ConnectionEvent::Disconnected(info) => {
                        {
                            let mut guard = state.connections.lock().await;
                            guard.retain(|c| c.client_ip != info.client_ip);
                        }
                        // Record to database
                        if let Some(db) = app.try_state::<Arc<Database>>() {
                            let _ = db.record_disconnection(
                                &info.client_ip,
                                Some(&info.client_name),
                                info.bytes_total,
                            );
                        }
                    }
                }
                let connections = state.connections.lock().await.clone();
                let _ = app.emit("connections", &connections);
            }
            let _ = app.emit("connection-event", &event_clone);
        });
    }

    fn on_log(&self, entry: LogEntry) {
        let app = self.app.clone();
        let entry_clone = entry.clone();
        tokio::spawn(async move {
            if let Some(state) = app.try_state::<Arc<AppState>>() {
                let mut guard = state.logs.lock().await;
                if guard.len() >= MAX_LOG_ENTRIES {
                    guard.pop_front();
                }
                guard.push_back(entry_clone.clone());
            }
            let _ = app.emit("log", &entry_clone);
        });
    }
}
