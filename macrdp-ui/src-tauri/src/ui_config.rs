//! Independent UI configuration with persistent storage at ~/.macrdp/config-ui.toml

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    System,
    En,
    Zh,
}

impl Language {
    pub fn resolved(self) -> &'static str {
        extern "C" {
            fn macrdp_prefers_chinese() -> bool;
        }
        match self {
            Self::Zh => "zh",
            Self::System if unsafe { macrdp_prefers_chinese() } => "zh",
            _ => "en",
        }
    }
}

/// UI-specific configuration. All fields have sensible defaults so
/// `UiConfig::default()` is always usable.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    // ── Server ──────────────────────────────────────────────
    pub port: u16,
    #[serde(alias = "udp_enabled", deserialize_with = "macrdp_core::TransportMode::read")]
    pub transport: macrdp_core::TransportMode,
    pub frame_rate: u32,
    pub bitrate_mbps: u32,
    pub encoder: String,
    pub chroma_mode: String,
    pub bind_address: String,
    pub max_connections: u32,
    pub idle_timeout_secs: u64,
    pub disconnect_action: macrdp_core::DisconnectAction,

    // ── Auth ────────────────────────────────────────────────
    pub username: String,
    pub password: String,

    // ── Display ─────────────────────────────────────────────
    #[serde(alias = "hidpi_scale")]
    pub resolution: String,
    pub display_target: macrdp_core::DisplayTarget,
    pub privacy_screen: bool,
    pub show_cursor: bool,

    // ── Application ─────────────────────────────────────────
    pub log_level: String,
    pub theme: String,
    pub language: Language,
    pub silent_start: bool,
    pub start_server_on_launch: bool,
    pub keyboard_mappings: macrdp_core::KeyboardMappings,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            port: 3389,
            transport: macrdp_core::TransportMode::Auto,
            frame_rate: 60,
            bitrate_mbps: 50,
            encoder: "auto".to_string(),
            chroma_mode: "avc420".to_string(),
            bind_address: "0.0.0.0".to_string(),
            max_connections: 3,
            idle_timeout_secs: 1800,
            disconnect_action: macrdp_core::DisconnectAction::None,
            username: "macrdp".to_string(),
            password: String::new(),
            resolution: "auto".to_string(),
            display_target: macrdp_core::DisplayTarget::Primary,
            privacy_screen: false,
            show_cursor: false,
            log_level: "warn".to_string(),
            theme: "system".to_string(),
            language: Language::System,
            silent_start: false,
            start_server_on_launch: false,
            keyboard_mappings: macrdp_core::KeyboardMappings::default(),
        }
    }
}

/// Returns the config file path: `~/.macrdp/config-ui.toml`
pub fn config_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".macrdp")
        .join("config-ui.toml")
}

impl UiConfig {
    /// Load from `~/.macrdp/config-ui.toml`, creating defaults if the file is absent.
    pub fn load() -> Result<Self, String> {
        Self::load_from(&config_path())
    }

    fn load_from(path: &std::path::Path) -> Result<Self, String> {
        if !path.exists() {
            let cfg = Self::default();
            // Try to persist the defaults so the user has a file to edit.
            let _ = cfg.save_to(path);
            return Ok(cfg);
        }
        let content =
            std::fs::read_to_string(&path).map_err(|e| format!("read config: {e}"))?;
        toml::from_str(&content).map_err(|e| format!("parse config: {e}"))
    }

    /// Serialize to TOML and write to `~/.macrdp/config-ui.toml`.
    pub fn save(&self) -> Result<(), String> {
        self.save_to(&config_path())
    }

    fn save_to(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create config dir: {e}"))?;
        }
        let content =
            toml::to_string_pretty(self).map_err(|e| format!("serialize config: {e}"))?;
        std::fs::write(&path, content).map_err(|e| format!("write config: {e}"))
    }

    /// Update a single field by key name from a JSON value.
    /// Returns whether the user needs to restart the running server.
    pub fn set_field(
        &mut self,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<bool, String> {
        match key {
            "privacy_screen" => {
                self.privacy_screen = value.as_bool().ok_or("privacy_screen must be a boolean")?;
            }
            "display_target" => {
                self.display_target = serde_json::from_value(value.clone())
                    .map_err(|error| format!("Invalid display target: {error}"))?;
            }
            "disconnect_action" => {
                self.disconnect_action = serde_json::from_value(value.clone())
                    .map_err(|error| format!("Invalid disconnect action: {error}"))?;
            }
            "keyboard_mappings" => {
                self.keyboard_mappings = serde_json::from_value(value.clone())
                    .map_err(|error| format!("Invalid keyboard mappings: {error}"))?;
            }
            "port" => {
                self.port = value.as_u64().and_then(|port| u16::try_from(port).ok())
                    .ok_or("port must be between 0 and 65535")?;
            }
            "frame_rate" => {
                self.frame_rate = value
                    .as_u64()
                    .ok_or("frame_rate must be a number")?
                    as u32;
            }
            "bitrate_mbps" => {
                self.bitrate_mbps = value
                    .as_u64()
                    .ok_or("bitrate_mbps must be a number")?
                    as u32;
            }
            "encoder" => {
                self.encoder = value
                    .as_str()
                    .ok_or("encoder must be a string")?
                    .to_string();
            }
            "chroma_mode" => {
                self.chroma_mode = value
                    .as_str()
                    .ok_or("chroma_mode must be a string")?
                    .to_string();
            }
            "transport" | "udp_enabled" => {
                let mode = macrdp_core::TransportMode::read(value).map_err(|e| e.to_string())?;
                let changed = self.transport != mode;
                self.transport = mode;
                return Ok(changed);
            }
            "bind_address" => {
                let address = value.as_str().ok_or("bind_address must be a string")?.trim();
                let address = if address.is_empty() { "0.0.0.0" } else { address };
                if address != self.bind_address {
                    self.bind_address = address.to_string();
                    return Ok(true);
                }
            }
            "max_connections" => {
                self.max_connections = value
                    .as_u64()
                    .ok_or("max_connections must be a number")?
                    as u32;
            }
            "idle_timeout_secs" => {
                self.idle_timeout_secs = value
                    .as_u64()
                    .ok_or("idle_timeout_secs must be a number")?;
            }
            "username" => {
                self.username = value
                    .as_str()
                    .ok_or("username must be a string")?
                    .to_string();
            }
            "password" => {
                self.password = value
                    .as_str()
                    .ok_or("password must be a string")?
                    .to_string();
            }
            "resolution" | "hidpi_scale" => {
                self.resolution = value
                    .as_str()
                    .or_else(|| value.as_u64().map(|_| ""))
                    .ok_or("resolution must be a string")?
                    .to_string();
                if self.resolution.is_empty() {
                    self.resolution = value.as_u64().unwrap().to_string();
                }
            }
            "show_cursor" => {
                self.show_cursor = value
                    .as_bool()
                    .ok_or("show_cursor must be a boolean")?;
            }
            "log_level" => {
                self.log_level = value
                    .as_str()
                    .ok_or("log_level must be a string")?
                    .to_string();
            }
            "language" => {
                self.language = Language::deserialize(value).map_err(|e| e.to_string())?;
            }
            "theme" => {
                self.theme = value
                    .as_str()
                    .ok_or("theme must be a string")?
                    .to_string();
            }
            "silent_start" => {
                self.silent_start = value.as_bool().ok_or("silent_start must be a boolean")?;
            }
            "start_server_on_launch" => {
                self.start_server_on_launch = value
                    .as_bool()
                    .ok_or("start_server_on_launch must be a boolean")?;
            }
            _ => return Err(format!("unknown config key: {key}")),
        }

        Ok(false)
    }

    /// Convert to the core library's `ServerConfig` used to start the server.
    pub fn to_server_config(&self) -> macrdp_core::ServerConfig {
        macrdp_core::ServerConfig {
            port: self.port,
            transport: self.transport,
            bind_address: self.bind_address.clone(),
            frame_rate: self.frame_rate,
            width: 0,  // auto-detect
            height: 0, // auto-detect
            display_target: self.display_target.clone(),
            privacy_screen: self.privacy_screen,
            username: Some(self.username.clone()),
            password: if self.password.is_empty() {
                None
            } else {
                Some(self.password.clone())
            },
            cert_path: None,
            key_path: None,
            idle_timeout_secs: self.idle_timeout_secs,
            disconnect_action: self.disconnect_action,
            log_level: Some(self.log_level.clone()),
            quality: None,
            encoder: Some(self.encoder.clone()),
            chroma_mode: Some(self.chroma_mode.clone()),
            resolution: Some(self.resolution.clone()),
            show_cursor: Some(self.show_cursor),
            cursor_mode: None,
            bitrate_mbps: Some(self.bitrate_mbps),
            max_qp: None,
            audio: macrdp_core::AudioConfig::default(),
            clipboard: macrdp_core::ClipboardConfig::default(),
            keyboard_mappings: self.keyboard_mappings.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_tcp_only_survives_until_the_user_changes_transport() {
        use macrdp_core::TransportMode;
        let mut config: UiConfig = toml::from_str("udp_enabled = false").unwrap();
        assert_eq!(config.to_server_config().transport, TransportMode::Tcp);
        assert!(config.set_field("transport", &json!("prefer_udp")).unwrap());
        let restored: UiConfig = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
        assert_eq!(restored.to_server_config().transport, TransportMode::PreferUdp);
    }

    #[test]
    fn existing_configs_follow_the_system_until_a_language_is_saved() {
        let mut config: UiConfig = toml::from_str("port = 13389").unwrap();
        assert_eq!(config.language, Language::System);
        for language in ["zh", "en", "system"] {
            assert!(!config.set_field("language", &json!(language)).unwrap());
            config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(serde_json::to_value(config.language).unwrap(), language);
        }
    }

    #[test]
    fn starting_rdp_on_launch_is_opt_in_and_survives_relaunch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config-ui.toml");
        // Older installations could already be set to open macrdp at login.
        std::fs::write(&path, "autostart = true\nport = 13389\n").unwrap();
        let mut config = UiConfig::load_from(&path).unwrap();
        assert!(!config.start_server_on_launch);
        assert!(!config.silent_start);

        for enabled in [true, false] {
            assert!(!config.set_field("silent_start", &json!(!enabled)).unwrap());
            assert!(!config.set_field("start_server_on_launch", &json!(enabled)).unwrap());
            config.save_to(&path).unwrap();
            config = UiConfig::load_from(&path).unwrap();
            assert_eq!(config.start_server_on_launch, enabled);
            assert_eq!(config.silent_start, !enabled);
            assert_eq!(config.port, 13389);
        }
    }

    #[test]
    fn display_selection_defaults_and_round_trips_through_ui_and_server_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config-ui.toml");
        std::fs::write(&path, "port = 13389\n").unwrap();
        let mut config = UiConfig::load_from(&path).unwrap();
        assert_eq!(config.display_target, macrdp_core::DisplayTarget::Primary);
        assert!(!config.privacy_screen);
        assert!(!config.set_field("privacy_screen", &json!(true)).unwrap());
        for value in [json!({"mode": "all"}), json!({"mode": "display", "uuid": "selected-display"})] {
            assert!(!config.set_field("display_target", &value).unwrap());
            config.save_to(&path).unwrap();
            let restored = UiConfig::load_from(&path).unwrap();
            assert!(restored.privacy_screen);
            assert!(restored.to_server_config().privacy_screen);
            assert_eq!(restored.display_target, config.display_target);
            assert_eq!(restored.to_server_config().display_target, config.display_target);
        }
        let previous = config.display_target.clone();
        assert!(config.set_field("display_target", &json!({"mode": "display"})).is_err());
        assert_eq!(config.display_target, previous);
    }

    #[test]
    fn disconnect_action_defaults_and_survives_save_reload() {
        use macrdp_core::DisconnectAction;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config-ui.toml");
        std::fs::write(&path, "port = 13389\n").unwrap();
        let mut config = UiConfig::load_from(&path).unwrap();
        assert_eq!(config.disconnect_action, DisconnectAction::None);
        for (value, action) in [
            ("restore", DisconnectAction::Restore),
            ("sleep_display", DisconnectAction::SleepDisplay),
            ("lock", DisconnectAction::Lock),
            ("lock_and_sleep_display", DisconnectAction::LockAndSleepDisplay),
            ("none", DisconnectAction::None),
        ] {
            assert!(!config.set_field("disconnect_action", &json!(value)).unwrap());
            config.save_to(&path).unwrap();
            config = UiConfig::load_from(&path).unwrap();
            assert_eq!(config.disconnect_action, action);
            assert_eq!(config.to_server_config().disconnect_action, action);
            assert_eq!(serde_json::to_value(&config).unwrap()["disconnect_action"], value);
        }
        assert!(config.set_field("disconnect_action", &json!("invalid")).is_err());
        assert_eq!(config.disconnect_action, DisconnectAction::None);
        assert_eq!(config.port, 13389);
    }

    #[test]
    fn keyboard_mappings_survive_save_reload_edit_and_delete() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config-ui.toml");
        // Upgrade from a config with no keyboard settings keeps the old defaults.
        std::fs::write(&path, "port = 13389\ntheme = 'dark'\n").unwrap();
        let mut config = UiConfig::load_from(&path).unwrap();
        assert_eq!(serde_json::to_value(&config.keyboard_mappings).unwrap(), json!([]));
        let mut rules = json!([
            {"from": {"key": "left_control", "modifiers": []}, "to": {"key": "left_meta", "modifiers": []}},
            {"from": {"key": "insert", "modifiers": ["shift"]}, "to": {"key": "v", "modifiers": ["meta"]}}
        ]);
        assert!(!config.set_field("keyboard_mappings", &rules).unwrap());
        config.save_to(&path).unwrap();
        let mut loaded = UiConfig::load_from(&path).unwrap();
        assert_eq!(serde_json::to_value(&loaded.keyboard_mappings).unwrap(), rules);
        assert_eq!(serde_json::to_value(loaded.to_server_config().keyboard_mappings).unwrap(), rules);
        assert_eq!(loaded.port, 13389);
        assert_eq!(loaded.theme, "dark");

        rules[0]["to"]["key"] = json!("left_alt");
        loaded.set_field("keyboard_mappings", &rules).unwrap();
        loaded.save_to(&path).unwrap();
        let mut edited = UiConfig::load_from(&path).unwrap();
        assert_eq!(serde_json::to_value(&edited.keyboard_mappings).unwrap(), rules);
        let invalid = json!([rules[0].clone(), rules[0].clone()]);
        assert!(edited.set_field("keyboard_mappings", &invalid).is_err());
        assert_eq!(serde_json::to_value(&edited.keyboard_mappings).unwrap(), rules);

        edited.set_field("keyboard_mappings", &json!([])).unwrap();
        edited.save_to(&path).unwrap();
        let cleared = UiConfig::load_from(&path).unwrap();
        assert_eq!(serde_json::to_value(&cleared.keyboard_mappings).unwrap(), json!([]));
        assert_eq!(cleared.port, 13389);
    }
}
