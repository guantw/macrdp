use std::time::Duration;

use reqwest::StatusCode;
use semver::Version;
use serde::{Deserialize, Serialize};

const RELEASES: &str = "https://api.github.com/repos/guantw/macrdp/releases";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    prerelease: bool,
    draft: bool,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateStatus {
    Unpublished,
    Current,
    Available { version: String },
}

async fn latest_release() -> anyhow::Result<Option<Version>> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("MacRDP/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()?;
    let response = client.get(format!("{RELEASES}/latest")).send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        // A missing repository also returns 404. Confirm that releases are readable.
        let releases = client
            .get(format!("{RELEASES}?per_page=1"))
            .send()
            .await?
            .error_for_status()?
            .json::<Vec<Release>>()
            .await?;
        anyhow::ensure!(
            releases.iter().all(|r| r.draft || r.prerelease),
            "Could not resolve the latest release"
        );
        return Ok(None);
    }

    let release = response.error_for_status()?.json::<Release>().await?;
    let tag = &release.tag_name;
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag))?;
    anyhow::ensure!(
        !release.draft && !release.prerelease && version.pre.is_empty(),
        "Expected a stable release"
    );
    Ok(Some(version))
}

#[tauri::command]
pub async fn check_for_updates(app: tauri::AppHandle) -> Result<UpdateStatus, String> {
    let Some(latest) = latest_release().await.map_err(|e| e.to_string())? else {
        return Ok(UpdateStatus::Unpublished);
    };
    if latest.cmp_precedence(&app.package_info().version).is_gt() {
        Ok(UpdateStatus::Available {
            version: latest.to_string(),
        })
    } else {
        Ok(UpdateStatus::Current)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AboutLink {
    Repository,
    License,
    Download,
}

#[tauri::command]
pub async fn open_about_link(link: AboutLink) -> Result<(), String> {
    let url = match link {
        AboutLink::Repository => "https://github.com/guantw/macrdp",
        AboutLink::License => "https://github.com/guantw/macrdp/blob/main/LICENSE",
        AboutLink::Download => "https://github.com/guantw/macrdp/releases/latest",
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
