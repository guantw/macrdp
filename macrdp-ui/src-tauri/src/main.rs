#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    macrdp_core::run_microphone_helper();
    macrdp_ui::run();
}
