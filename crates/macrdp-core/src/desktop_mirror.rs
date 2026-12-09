//! One native helper owns the temporary display configuration for one connection.

use std::{os::unix::fs::PermissionsExt, process::Stdio, time::Duration};

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::{io::{AsyncBufReadExt, BufReader}, process::{Child, ChildStdin, Command}, task::JoinHandle};

const HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/macrdp-privacy-helper"));

pub(crate) struct DesktopMirror {
    child: Child,
    input: Option<ChildStdin>,
    reader: JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl DesktopMirror {
    pub(crate) async fn start() -> Result<Self> {
        // Capture lists contain only drawable displays. During wake-up they can
        // omit a connected monitor, so the native helper checks the online list.
        let directory = tempfile::Builder::new().prefix("macrdp-mirror-").tempdir()?;
        let path = directory.path().join("macrdp-display-helper");
        std::fs::write(&path, HELPER)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let mut child = Command::new(&path)
            .arg("--mirror-desktop")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Start display-mirroring helper")?;
        let input = child.stdin.take();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await.context("Display mirroring did not become ready")??
            .context("Display-mirroring helper exited before reporting its result")?;
        #[derive(Deserialize)]
        struct Reply {
            error: Option<String>,
            changed: bool,
        }
        let reply: Reply = serde_json::from_str(&first).context("Read display-mirroring result")?;
        if let Some(error) = reply.error { anyhow::bail!(error); }
        if reply.changed {
            tracing::info!("Mirrored local displays for a single-monitor RDP session");
        } else {
            tracing::info!("Local displays already form one desktop");
        }
        // A waking monitor can briefly leave the online list. Keep the helper
        // alive even when only one display is online, and drain later results.
        let reader = tokio::spawn(async move {
            loop {
                let next = match lines.next_line().await {
                    Ok(Some(line)) => serde_json::from_str::<Reply>(&line)
                        .context("Read display-mirroring result"),
                    Ok(None) => {
                        tracing::warn!("Display-mirroring helper exited during the connection");
                        break;
                    }
                    Err(error) => Err(error.into()),
                };
                match next {
                    Ok(Reply { error: Some(error), .. }) => tracing::warn!(%error,
                        "Could not mirror reconnected displays"),
                    Ok(Reply { changed: true, .. }) => tracing::info!(
                        "Restored the single-monitor desktop after display reconnection"),
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "Could not read display-mirroring status");
                        break;
                    }
                }
            }
        });
        Ok(Self { child, input, reader, _directory: directory })
    }

    pub(crate) async fn stop(mut self) {
        self.reader.abort();
        drop(self.input.take());
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await.is_err() {
            let _ = self.child.kill().await;
        }
        tracing::info!("Released the temporary mirrored desktop");
    }
}

impl Drop for DesktopMirror {
    fn drop(&mut self) { self.reader.abort(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "sleeps, wakes and mirrors real displays; requires approved testing with two extended displays"]
    async fn mirror_lifetime_restores_the_extended_desktop() {
        use core_graphics::display::CGDisplay;
        use crate::{config::DisconnectAction, display_power::DisplaySession};

        let original = macrdp_capture::list_connected_displays().unwrap();
        assert!(original.len() >= 2, "this test requires an extended desktop");
        for kill_helper in [false, true] {
            assert!(Command::new("/usr/bin/pmset").arg("displaysleepnow")
                .status().await.unwrap().success());
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while original.iter().any(|display| !CGDisplay::new(display.id).is_asleep()) {
                assert!(tokio::time::Instant::now() < deadline, "displays did not sleep");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let mut session = DisplaySession::begin(DisconnectAction::None);
            let mut mirror = DesktopMirror::start().await.unwrap();
            // External displays can disconnect/reconnect seconds after waking;
            // checking only the initial success misses the lost mirror layout.
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert!(original.iter().all(|display| CGDisplay::new(display.id).is_online()),
                "an original display has not reconnected after wake");
            assert_eq!(macrdp_capture::list_displays().unwrap().len(), 1);
            if kill_helper {
                mirror.child.kill().await.unwrap();
            } else {
                mirror.stop().await;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                if macrdp_capture::list_displays().unwrap() == original { break; }
                assert!(tokio::time::Instant::now() < deadline,
                    "original display modes and positions were not restored (killed={kill_helper})");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            session.finish().await;
        }
    }
}
