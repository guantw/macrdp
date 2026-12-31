import { invoke } from "@tauri-apps/api/core";
import type {
  ServerStatus,
  Metrics,
  Connection,
  LogEntry,
  PermissionStatus,
  ConnectionHistory,
  TrafficStats,
  UiConfig,
  Locale,
  KeyOption,
  DisplayState,
  PrivacyScreenState,
} from "./types";

export type UpdateResult =
  | { status: "unpublished" }
  | { status: "current" }
  | { status: "available"; version: string };

export type AboutLink = "repository" | "license" | "download";

export const api = {
  startServer: () => invoke<ServerStatus>("start_server"),
  restartServer: () => invoke<ServerStatus>("restart_server"),
  stopServer: () => invoke<ServerStatus>("stop_server"),
  getServerStatus: () => invoke<ServerStatus>("get_server_status"),
  getMetrics: () => invoke<Metrics>("get_metrics"),
  getConnections: () => invoke<Connection[]>("get_connections"),
  getPermissions: () => invoke<PermissionStatus>("get_permissions"),
  getLanguage: () => invoke<Locale>("get_language"),
  getConfig: () => invoke<UiConfig>("get_config"),
  getPrivacyScreenState: () => invoke<PrivacyScreenState>("get_privacy_screen_state"),
  getDisplayState: () => invoke<DisplayState>("get_display_state"),
  getKeyboardKeys: () => invoke<KeyOption[]>("get_keyboard_keys"),
  setKeyboardRecording: (session: number | null) => invoke<void>("set_keyboard_recording", { session }),
  setConfig: (key: string, value: unknown) =>
    invoke<{ restart_required: boolean }>("set_config", { key, value }),
  getLogs: (limit?: number) =>
    invoke<LogEntry[]>("get_logs", { limit: limit ?? 500 }),
  getConnectionHistory: (limit: number, offset: number) =>
    invoke<ConnectionHistory[]>("get_connection_history", { limit, offset }),
  getTrafficStats: (days: number) =>
    invoke<TrafficStats[]>("get_traffic_stats", { days }),
  checkForUpdates: () => invoke<UpdateResult>("check_for_updates"),
  openAboutLink: (link: AboutLink) => invoke<void>("open_about_link", { link }),
  showMainWindow: () => invoke<void>("show_main_window"),
  openSystemPreferences: (pane: keyof PermissionStatus) =>
    invoke<void>("open_system_preferences", { pane }),
  revealCurrentApp: () => invoke<void>("reveal_current_app"),
  quitApp: () => invoke<void>("quit_app"),
  getAutostart: () => invoke<boolean>("get_autostart"),
  setAutostart: (enabled: boolean) =>
    invoke<void>("set_autostart", { enabled }),
};
