export interface ServerStatus {
  running: boolean;
  state: "stopped" | "running" | "starting" | "stopping" | "restarting" | "error";
  uptime_secs: number;
  port?: number | null;
  pid: number | null;
}

export interface Metrics {
  fps: number;
  bitrate_kbps: number;
  latency_ms: number;  // JSON field name (backend uses serde rename from rtt_ms)
  bytes_sent: number;
  timestamp: number;
  // New fields
  encode_ms: number;
  avg_encode_ms: number | null;
  udp_graphics: boolean;
  net_ms: number | null; // Smoothed RTT of the active graphics transport.
  bandwidth: {
    state: "assessing" | "healthy" | "tight" | "unstable" | "stalled" | "recovering";
    quality: "connected" | "good" | "variable" | "limited" | "poor";
    idle: boolean;
    reference: { bps: number; lower_bound: boolean; timestamp: number } | null;
    width: number;
    height: number;
    target_fps: number;
    ceiling_bps: number;
    demand_bps: number;
    available_bps: number | null;
    lower_bound: boolean;
  } | null;
  last_frame_bytes: number;
  network_quality: number;
  pending_acks: number;
}

export interface Connection {
  client_ip: string;
  client_name: string;
  connected_at: string;
  bytes_total: number;
}

export interface LogEntry {
  level: "trace" | "debug" | "info" | "warn" | "error";
  message: string;
  timestamp: string;
}

export interface PermissionStatus {
  screen_capture: boolean;
  accessibility: boolean;
}

export interface ConnectionHistory {
  id: number;
  client_ip: string;
  client_name: string;
  connected_at: string;
  disconnected_at: string;
  duration_secs: number;
  bytes_total: number;
}

export interface TrafficStats {
  date: string;
  bytes_sent: number;
  connection_count: number;
  duration_secs: number;
}

export type Locale = "en" | "zh";

export interface UiConfig {
  language: "system" | Locale;
  port: number;
  transport: "auto" | "tcp" | "prefer_udp";
  frame_rate: number;
  bitrate_mbps: number;
  encoder: string;
  chroma_mode: string;
  bind_address: string;
  max_connections: number;
  idle_timeout_secs: number;
  disconnect_action: "none" | "restore" | "sleep_display" | "lock" | "lock_and_sleep_display";
  username: string;
  password: string;
  resolution: string;
  display_target: DisplayTarget;
  privacy_screen: boolean;
  show_cursor: boolean;
  log_level: string;
  theme: string;
  silent_start: boolean;
  start_server_on_launch: boolean;
  tls_cert_path: string;
  tls_key_path: string;
  keyboard_mappings: KeyMapping[];
}

export type DisplayTarget = { mode: "primary" } | { mode: "all" } | { mode: "display"; uuid: string };

export interface DisplayInfo {
  id: number;
  uuid: string;
  primary: boolean;
  x: number;
  y: number;
  width: number;
  height: number;
  pixel_width: number;
  pixel_height: number;
}

export interface DisplayState {
  target: DisplayTarget;
  applied_target: DisplayTarget | null;
  displays: DisplayInfo[];
  error: string | null;
}

export type KeyModifier = "shift" | "control" | "alt" | "meta";

export interface KeyChord {
  key: string;
  modifiers: KeyModifier[];
}

export interface KeyMapping {
  from: KeyChord;
  to: KeyChord;
}

export interface KeyOption {
  id: string;
  windows: string;
  mac: string;
  group: string;
}

export interface RecordedKey {
  session: number;
  key: string | null;
  pressed: boolean;
}

/** @deprecated Use UiConfig instead */
export type ServerConfig = UiConfig;

export interface PrivacyScreenState {
  enabled: boolean;
  active: boolean;
  error: string | null;
}
