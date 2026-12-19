use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AboutLink {
    Repository,
    License,
}

#[tauri::command]
pub async fn open_about_link(link: AboutLink) -> Result<(), String> {
    let url = match link {
        AboutLink::Repository => "https://github.com/guantw/macrdp",
        AboutLink::License => "https://github.com/guantw/macrdp/blob/main/LICENSE",
    };
    let status = std::process::Command::new("/usr/bin/open")
        .arg(url)
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("Failed to open browser: {status}"));
    }
    Ok(())
}
