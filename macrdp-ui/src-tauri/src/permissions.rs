/// Open the macOS System Preferences to a specific privacy pane.
///
/// Supported pane names:
/// - `"screen_recording"` / `"screen_capture"` — Privacy > Screen Recording
/// - `"accessibility"` — Privacy > Accessibility
pub fn open_system_preferences(pane: &str) -> Result<(), String> {
    let url = match pane {
        "screen_recording" | "screen_capture" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
        "accessibility" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        }
        _ => return Err(format!("Unknown preferences pane: {pane}")),
    };

    let status = std::process::Command::new("/usr/bin/open")
        .arg(url)
        .status()
        .map_err(|e| format!("Failed to open System Preferences: {e}"))?;
    if !status.success() {
        return Err(format!("Failed to open System Preferences: {status}"));
    }

    Ok(())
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
