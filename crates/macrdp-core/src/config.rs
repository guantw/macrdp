//! Server configuration

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Action applied after an authenticated remote connection ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectAction {
    #[default]
    None,
    Restore,
    SleepDisplay,
    Lock,
    LockAndSleepDisplay,
}

/// Audio forwarding configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub enabled: bool,
    pub sample_rate: u32,
    pub channels: u16,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sample_rate: 48000,
            channels: 2,
        }
    }
}

/// Clipboard synchronization configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardConfig {
    pub enabled: bool,
    pub file_transfer: bool,
    pub max_file_size_mb: u32,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            file_transfer: true,
            max_file_size_mb: 100,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    #[default]
    Auto,
    Tcp,
    PreferUdp,
}

impl TransportMode {
    /// Accept the original udp_enabled boolean when loading an existing file.
    pub fn read<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Setting { Mode(TransportMode), Enabled(bool) }
        Ok(match Setting::deserialize(input)? {
            Setting::Mode(mode) => mode,
            Setting::Enabled(true) => Self::Auto,
            Setting::Enabled(false) => Self::Tcp,
        })
    }
}

/// Server configuration (loaded from TOML, shared between CLI and UI)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub port: u16,
    #[serde(alias = "udp_enabled", deserialize_with = "TransportMode::read")]
    pub transport: TransportMode,
    pub bind_address: String,
    pub frame_rate: u32,
    /// Resolution width (0 = auto-detect from display)
    pub width: u32,
    /// Resolution height (0 = auto-detect from display)
    pub height: u32,
    pub display_target: macrdp_capture::DisplayTarget,
    pub privacy_screen: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    pub cert_path: Option<PathBuf>,
    pub key_path: Option<PathBuf>,
    pub idle_timeout_secs: u64,
    pub disconnect_action: DisconnectAction,
    /// Log level: trace, debug, info, warn, error
    pub log_level: Option<String>,
    /// Video quality: low_latency, balanced, high_quality (default: high_quality)
    pub quality: Option<String>,
    /// H.264 encoder: software, hardware, auto (default: auto = VideoToolbox hardware, falls back to OpenH264)
    pub encoder: Option<String>,
    /// Chroma subsampling mode: "avc420" or "avc444" (default: "avc420")
    pub chroma_mode: Option<String>,
    /// Resolution: "auto", or "WxH" like "3840x2160" (default: "auto")
    #[serde(alias = "hidpi_scale")]
    pub resolution: Option<String>,
    /// Show cursor in capture (default: true)
    pub show_cursor: Option<bool>,
    /// How the cursor reaches the client (default: "pointer"):
    /// - "pointer": not composited into the captured frame; sent as RDP pointer PDUs and drawn
    ///   locally by the client (mouse motion no longer triggers a video frame, zero cursor lag)
    /// - "embedded": composited into the video frame by ScreenCaptureKit
    ///
    /// Ignored when `show_cursor = false`.
    pub cursor_mode: Option<String>,
    /// Target bitrate in Mbps (default: auto-calculated)
    pub bitrate_mbps: Option<u32>,
    /// Per-frame QP ceiling for the H.264 encoder (VideoToolbox `MaxAllowedFrameQP`, OpenH264
    /// `iMaxQp`), 1-51 (default: 36). Lower = sharper static text at a higher bitrate; on a LAN
    /// 30-32 is a good high-clarity setting.
    pub max_qp: Option<u8>,
    /// Audio forwarding configuration
    #[serde(default)]
    pub audio: AudioConfig,
    /// Clipboard synchronization configuration
    #[serde(default)]
    pub clipboard: ClipboardConfig,
    /// Custom RDP key/chord mappings. Empty keeps the default macrdp keymap.
    pub keyboard_mappings: macrdp_input::KeyboardMappings,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: 3389,
            transport: TransportMode::Auto,
            bind_address: "0.0.0.0".into(),
            frame_rate: 60,
            width: 0,
            height: 0,
            display_target: macrdp_capture::DisplayTarget::Primary,
            privacy_screen: false,
            username: None,
            password: None,
            cert_path: None,
            key_path: None,
            idle_timeout_secs: 1800,
            disconnect_action: DisconnectAction::None,
            log_level: None,
            quality: None,
            encoder: None,
            chroma_mode: None,
            resolution: None,
            show_cursor: None,
            cursor_mode: None,
            bitrate_mbps: None,
            max_qp: None,
            audio: AudioConfig::default(),
            clipboard: ClipboardConfig::default(),
            keyboard_mappings: macrdp_input::KeyboardMappings::default(),
        }
    }
}

impl ServerConfig {
    /// Load config from a TOML file path, or use defaults if None.
    pub fn load_from_file(path: Option<&std::path::Path>) -> anyhow::Result<Self> {
        if let Some(path) = path {
            tracing::info!(?path, "Loading config from CLI-specified path");
            let content = std::fs::read_to_string(path)?;
            Ok(toml::from_str(&content)?)
        } else {
            let default_path = config_dir().join("config.toml");
            if default_path.exists() {
                tracing::info!(path = %default_path.display(), "Loading config");
                let content = std::fs::read_to_string(&default_path)?;
                Ok(toml::from_str(&content)?)
            } else {
                tracing::info!(
                    search_paths = ?config_dir_candidates().iter().map(|p| p.join("config.toml")).collect::<Vec<_>>(),
                    "No config.toml found, using defaults"
                );
                Ok(ServerConfig::default())
            }
        }
    }
}

/// Returns the macrdp config directory.
/// Search order: ./ -> ~/.config/macrdp -> ~/Library/Application Support/macrdp
/// Without an existing config, use the user config directory for generated files.
pub fn config_dir() -> PathBuf {
    select_config_dir(config_dir_candidates())
}

fn select_config_dir(candidates: Vec<PathBuf>) -> PathBuf {
    for dir in &candidates {
        if dir.join("config.toml").exists() {
            return dir.clone();
        }
    }
    candidates
        .into_iter()
        .last()
        .unwrap_or_else(|| PathBuf::from("."))
}

fn config_dir_candidates() -> Vec<PathBuf> {
    let mut dirs_list = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        dirs_list.push(cwd);
    } else {
        dirs_list.push(PathBuf::from("."));
    }
    if let Some(home) = dirs::home_dir() {
        dirs_list.push(home.join(".config").join("macrdp"));
    }
    if let Some(native) = dirs::config_dir() {
        dirs_list.push(native.join("macrdp"));
    }
    dirs_list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_dir_defaults_to_user_storage_and_preserves_search_order() {
        let temp = tempfile::tempdir().unwrap();
        let working = temp.path().join("working");
        let legacy = temp.path().join("legacy-user-config");
        let native = temp.path().join("native-user-config");
        let candidates = vec![working.clone(), legacy.clone(), native.clone()];

        // A GUI launch can have an unwritable working directory. New files belong
        // in user storage even when no config file or directory exists yet.
        assert_eq!(select_config_dir(candidates.clone()), native);

        // Existing configs retain their documented precedence.
        for expected in [&native, &legacy, &working] {
            std::fs::create_dir_all(expected).unwrap();
            std::fs::write(expected.join("config.toml"), "port = 13389").unwrap();
            assert_eq!(select_config_dir(candidates.clone()), *expected);
        }
    }

    #[test]
    fn test_default_config() {
        let config = ServerConfig::default();
        assert_eq!(config.port, 3389);
        assert_eq!(config.frame_rate, 60);
        assert!(config.username.is_none());
        assert_eq!(config.disconnect_action, DisconnectAction::None);
    }

    #[test]
    fn test_parse_toml_config() {
        let toml_str = r#"
            port = 13389
            frame_rate = 120
            username = "admin"
            password = "secret"
        "#;
        let config: ServerConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.port, 13389);
        assert_eq!(config.frame_rate, 120);
        assert_eq!(config.username.as_deref(), Some("admin"));
        assert_eq!(config.password.as_deref(), Some("secret"));
        assert_eq!(config.disconnect_action, DisconnectAction::None);
        assert!(!config.privacy_screen);
        let enabled: ServerConfig = toml::from_str(&format!("{toml_str}\nprivacy_screen = true")).unwrap();
        assert!(enabled.privacy_screen);
        assert!(toml::from_str::<ServerConfig>(&toml::to_string(&enabled).unwrap()).unwrap().privacy_screen);
        let configured: ServerConfig = toml::from_str(&format!(
            "{toml_str}\ndisconnect_action = 'lock_and_sleep_display'"
        )).unwrap();
        assert_eq!(configured.disconnect_action, DisconnectAction::LockAndSleepDisplay);
    }
}
