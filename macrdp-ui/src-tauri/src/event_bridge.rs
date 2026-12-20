//! Bridge between macrdp-core's ServerEventHandler callbacks and Tauri state/events.
//!
//! The ServerEventHandler callbacks are called from sync context (server/metrics thread).
//! Status transitions are applied synchronously so a queued "starting" update cannot
//! overwrite a completed start. Disconnects must be recorded before the server runtime exits.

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
        let Some(state) = self.app.try_state::<Arc<AppState>>() else { return };
        *state.metrics.lock().unwrap() = metrics.clone();
        let connected = {
            let mut connections = state.connections.lock().unwrap();
            if let Some(current) = connections.last_mut() {
                current.bytes_total = metrics.bytes_sent;
                true
            } else {
                false
            }
        };
        crate::tray::update_tray_status(&self.app, connected.then_some(&metrics));
        let _ = self.app.emit("metrics", &metrics);
    }

    fn on_connection(&self, event: ConnectionEvent) {
        let Some(state) = self.app.try_state::<Arc<AppState>>() else { return };
        let connections = {
            let mut active = state.connections.lock().unwrap();
            match &event {
                ConnectionEvent::Connected(info) => active.push(Connection {
                    client_ip: info.client_ip.clone(),
                    client_name: info.client_name.clone(),
                    connected_at: info.connected_at.clone(),
                    bytes_total: 0,
                }),
                ConnectionEvent::Disconnected(info) => {
                    active.retain(|c| c.connected_at != info.connected_at || c.client_ip != info.client_ip);
                }
            }
            active.clone()
        };
        // The next metrics tick may be a second away. A reconnect must not
        // display the previous client's assessment during that interval.
        if connections.is_empty() || matches!(event, ConnectionEvent::Connected(_)) {
            let metrics = Metrics::default();
            *state.metrics.lock().unwrap() = metrics.clone();
            let _ = self.app.emit("metrics", &metrics);
        }
        let _ = self.app.emit("connections", &connections);
        if let ConnectionEvent::Disconnected(info) = &event {
            if connections.is_empty() {
                crate::tray::update_tray_status(&self.app, None);
            }
            if let Some(db) = self.app.try_state::<Arc<Database>>() {
                if let Err(error) = db.record_disconnection_full(
                    &info.client_ip,
                    &info.client_name,
                    &info.connected_at,
                    &chrono::Utc::now().to_rfc3339(),
                    info.duration_secs,
                    info.bytes_total,
                ) {
                    tracing::error!(%error, "Failed to save connection history");
                }
            }
        }
        let _ = self.app.emit("connection-event", &event);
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
