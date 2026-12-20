//! Event callback types and ServerEventHandler trait

use serde::Serialize;

/// Server running status
#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub running: bool,
    pub state: String,
    pub uptime_secs: u64,
    pub port: Option<u16>,
}

impl Default for ServerStatus {
    fn default() -> Self {
        Self {
            running: false,
            state: "stopped".to_string(),
            uptime_secs: 0,
            port: None,
        }
    }
}

/// Real-time performance metrics
#[derive(Debug, Clone, Serialize, Default)]
pub struct Metrics {
    /// Server display frames successfully written per second, not the configured target.
    pub fps: u32,
    pub bitrate_kbps: u64,
    /// RDP frame acknowledgement round-trip time in milliseconds.
    #[serde(rename = "latency_ms")]
    pub rtt_ms: f64,
    pub bytes_sent: u64,
    pub timestamp: u64,
    /// Time spent encoding the last frame (milliseconds)
    pub encode_ms: f64,
    /// Mean duration of successful frame encodes in the last reporting interval (milliseconds).
    pub avg_encode_ms: Option<f64>,
    /// Smoothed graphics transport round-trip time in milliseconds, if the connection has a sample.
    pub net_ms: Option<f64>,
    pub udp_graphics: bool,
    pub bandwidth: Option<BandwidthMetrics>,
    /// Byte size of the last encoded frame
    pub last_frame_bytes: u32,
    /// Smoothed network quality score in [0.0, 1.0]
    pub network_quality: f32,
    /// Number of GFX frames awaiting ACK from the client
    pub pending_acks: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct BandwidthMetrics {
    pub width: u16,
    pub height: u16,
    pub target_fps: u32,
    pub ceiling_bps: u32,
    pub demand_bps: u32,
    pub available_bps: Option<u32>,
    pub lower_bound: bool,
    pub state: &'static str,
    /// Displayed independently from the bandwidth estimator's internal state.
    pub quality: &'static str,
    pub idle: bool,
    pub reference: Option<BandwidthReference>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BandwidthReference {
    pub bps: u32,
    pub lower_bound: bool,
    pub timestamp: u64,
}

/// Connection event
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event")]
pub enum ConnectionEvent {
    #[serde(rename = "connected")]
    Connected(ConnectionInfo),
    #[serde(rename = "disconnected")]
    Disconnected(DisconnectionInfo),
}

/// Active client connection info
#[derive(Debug, Clone, Serialize)]
pub struct ConnectionInfo {
    pub client_ip: String,
    pub client_name: String,
    pub connected_at: String,
}

/// Disconnection info
#[derive(Debug, Clone, Serialize)]
pub struct DisconnectionInfo {
    pub connected_at: String,
    pub client_ip: String,
    pub client_name: String,
    pub duration_secs: u64,
    pub bytes_total: u64,
}

/// A single log entry
#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub level: String,
    pub message: String,
    pub timestamp: String,
}

/// macOS permission status
#[derive(Debug, Clone, Serialize, Default)]
pub struct PermissionStatus {
    pub screen_capture: bool,
    pub accessibility: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisplayState {
    pub target: macrdp_capture::DisplayTarget,
    pub applied_target: Option<macrdp_capture::DisplayTarget>,
    pub displays: Vec<macrdp_capture::DisplayInfo>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrivacyScreenState {
    pub enabled: bool,
    pub active: bool,
    pub error: Option<String>,
}

/// Hot-updatable configuration
#[derive(Debug, Clone)]
pub enum ConfigUpdate {
    FrameRate(u32),
    BitrateKbps(u32),
    LogLevel(String),
    ShowCursor(bool),
    Resolution(String),
    Encoder(String),
    ChromaMode(String),
    DisconnectAction(crate::config::DisconnectAction),
    DisplayTarget(macrdp_capture::DisplayTarget),
    PrivacyScreen(bool),
    Credentials { username: String, password: String },
}

/// Original remote input, emitted only while the mapping editor is recording.
#[derive(Debug, Clone, Serialize)]
pub struct RecordedKey {
    pub session: u32,
    pub key: Option<&'static str>,
    pub pressed: bool,
}

/// Callback trait for receiving server events.
/// All methods have default empty implementations so callers can override only what they need.
pub trait ServerEventHandler: Send + Sync + 'static {
    fn on_status_change(&self, _status: ServerStatus) {}
    fn on_metrics(&self, _metrics: Metrics) {}
    fn on_connection(&self, _event: ConnectionEvent) {}
    fn on_log(&self, _entry: LogEntry) {}
    fn on_recorded_key(&self, _key: RecordedKey) {}
}
