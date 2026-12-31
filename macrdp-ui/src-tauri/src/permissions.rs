extern "C" {
    fn macrdp_show_permission_panel(screen_capture: bool, chinese: bool);
}

pub fn open_system_preferences(app: &tauri::AppHandle, pane: &str, chinese: bool) -> Result<(), String> {
    let (url, screen_capture) = match pane {
        "screen_recording" | "screen_capture" => (
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
            true,
        ),
        "accessibility" => (
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            false,
        ),
        _ => return Err(format!("Unknown preferences pane: {pane}")),
    };
    let status = std::process::Command::new("/usr/bin/open")
        .arg(url)
        .status()
        .map_err(|e| format!("Failed to open System Preferences: {e}"))?;
    if !status.success() {
        return Err(format!("Failed to open System Preferences: {status}"));
    }

    // AppKit owns the floating drag source. Opening Settings never grants access.
    app.run_on_main_thread(move || unsafe { macrdp_show_permission_panel(screen_capture, chinese) })
        .map_err(|e| e.to_string())
}

/// Select the running bundle, even when another copy has the same bundle ID.
#[tauri::command]
pub async fn reveal_current_app() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let bundle = exe
        .ancestors()
        .nth(3)
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
        .ok_or("The running executable is not in an app bundle")?;

    let status = std::process::Command::new("/usr/bin/open")
        .arg("-R")
        .arg(bundle)
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("Failed to reveal the current app: {status}"));
    }
    Ok(())
}
