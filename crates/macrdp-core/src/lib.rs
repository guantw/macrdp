//! macrdp-core: unified RDP server library

pub mod bitrate_controller;
pub mod callbacks;
pub mod config;
pub mod cursor;
pub mod display;
mod display_power;
mod desktop_mirror;
pub mod handler;
pub mod log_bridge;
pub mod permissions;
mod privacy;
pub mod perf_stats;
pub mod server;
pub mod tls;

pub use callbacks::*;
pub use macrdp_audio::run_microphone_helper;
pub use config::{config_dir, AudioConfig, ClipboardConfig, DisconnectAction, ServerConfig, TransportMode};
pub use macrdp_input::{KeyChord, KeyMapping, KeyOption, KeyboardMappings, Modifier, KEY_OPTIONS};
pub use log_bridge::{LogBridgeLayer, init_log_file, log_file_path};
pub use perf_stats::{new_shared as new_shared_perf_stats, SharedPerfStats};
pub use server::{start_server, start_server_with_perf, resolve_resolution, ServerHandle};
pub use macrdp_capture::{DisplayInfo, DisplayTarget, list_displays};
