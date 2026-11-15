use std::{
    os::unix::fs::PermissionsExt,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{watch, Mutex, Notify},
    task::JoinHandle,
};

use crate::callbacks::PrivacyScreenState;

const HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/macrdp-privacy-helper"));

#[derive(Clone, Debug, Deserialize)]
struct OverlayWindows {
    window_ids: Vec<u32>,
    display_ids: Vec<u32>,
}

impl OverlayWindows {
    fn parse(line: &str) -> Result<Self> {
        let windows: Self = serde_json::from_str(line).context("Read privacy window state")?;
        anyhow::ensure!(
            !windows.window_ids.is_empty() && windows.window_ids.len() == windows.display_ids.len(),
            "Privacy screen has no complete display coverage"
        );
        Ok(windows)
    }
}

struct PrivacyOverlay {
    child: Child,
    input: Option<ChildStdin>,
    windows: watch::Receiver<Result<OverlayWindows, String>>,
    reader: JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl PrivacyOverlay {
    async fn start(changed: Arc<Notify>) -> Result<Self> {
        // Embedding keeps both the CLI and app self-contained. The executable
        // lives only in this connection's private temporary directory.
        let directory = tempfile::Builder::new()
            .prefix("macrdp-privacy-")
            .tempdir()?;
        let path = directory.path().join("macrdp-privacy-helper");
        std::fs::write(&path, HELPER)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let mut child = Command::new(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Start privacy-screen helper")?;
        let input = child.stdin.take();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .context("Privacy-screen helper did not become ready")??
            .context("Privacy-screen helper exited before creating its windows")?;
        let (sender, windows) = watch::channel(Ok(OverlayWindows::parse(&first)?));
        let reader = tokio::spawn(async move {
            loop {
                let next = match lines.next_line().await {
                    Ok(Some(line)) => {
                        OverlayWindows::parse(&line).map_err(|error| error.to_string())
                    }
                    Ok(None) => Err("Privacy-screen helper exited".into()),
                    Err(error) => Err(format!("Read privacy-screen helper: {error}")),
                };
                let ended = next.is_err();
                let _ = sender.send_replace(next);
                changed.notify_one();
                if ended {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            windows,
            reader,
            _directory: directory,
        })
    }

    async fn stop(mut self) {
        self.reader.abort();
        // EOF is the normal stop command; killing is only the bounded cleanup
        // path if AppKit cannot finish its event loop.
        drop(self.input.take());
        if tokio::time::timeout(Duration::from_secs(1), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}

impl Drop for PrivacyOverlay {
    fn drop(&mut self) {
        self.reader.abort();
        // Child::kill_on_drop and closing stdin also cover cancelled futures.
    }
}

pub(crate) struct PrivacyScreen {
    state: RwLock<PrivacyScreenState>,
    connected: AtomicBool,
    overlay: Mutex<Option<PrivacyOverlay>>,
    pub(crate) changed: Arc<Notify>,
}

impl PrivacyScreen {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            state: RwLock::new(PrivacyScreenState {
                enabled,
                active: false,
                error: None,
            }),
            connected: AtomicBool::new(false),
            overlay: Mutex::new(None),
            changed: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn state(&self) -> PrivacyScreenState {
        self.state.read().unwrap().clone()
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        let mut state = self.state.write().unwrap();
        state.enabled = enabled;
        state.error = None;
        self.changed.notify_one();
    }

    pub(crate) fn begin(&self) {
        self.state.write().unwrap().error = None;
        self.connected.store(true, Ordering::Relaxed);
    }

    pub(crate) fn failed(&self, error: &anyhow::Error) {
        self.state.write().unwrap().error = Some(format!("Privacy screen: {error:#}"));
    }

    /// Called before capture creation and while the connection sends updates.
    /// A helper failure is a connection error; it must not silently disable privacy.
    pub(crate) async fn refresh(&self) -> Result<Vec<u32>> {
        let enabled = self.state.read().unwrap().enabled;
        let mut overlay = self.overlay.lock().await;
        if !enabled || !self.connected.load(Ordering::Relaxed) {
            if let Some(previous) = overlay.take() {
                previous.stop().await;
            }
            self.state.write().unwrap().active = false;
            return Ok(Vec::new());
        }
        if overlay.is_none() {
            match PrivacyOverlay::start(Arc::clone(&self.changed)).await {
                Ok(created) => *overlay = Some(created),
                Err(error) => {
                    self.failed(&error);
                    return Err(error);
                }
            }
        }
        let windows = overlay.as_ref().unwrap().windows.borrow().clone();
        match windows {
            Ok(windows) => {
                self.state.write().unwrap().active = true;
                Ok(windows.window_ids)
            }
            Err(message) => {
                let error = anyhow::anyhow!(message);
                self.failed(&error);
                Err(error)
            }
        }
    }

    pub(crate) async fn close(&self) {
        self.connected.store(false, Ordering::Relaxed);
        if let Some(overlay) = self.overlay.lock().await.take() {
            overlay.stop().await;
        }
        self.state.write().unwrap().active = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "briefly covers all local screens; run only during an approved native test"]
    async fn helper_obeys_lifetime_pipe_and_reports_unexpected_exit() {
        let mut overlay = PrivacyOverlay::start(Arc::new(Notify::new()))
            .await
            .unwrap();
        drop(overlay.input.take());
        let status = tokio::time::timeout(Duration::from_secs(2), overlay.child.wait())
            .await
            .expect("helper must exit after the lifetime pipe closes")
            .unwrap();
        assert!(status.success());
        drop(overlay);

        let privacy = PrivacyScreen::new(true);
        privacy.begin();
        assert!(!privacy.refresh().await.unwrap().is_empty());
        privacy
            .overlay
            .lock()
            .await
            .as_mut()
            .unwrap()
            .child
            .kill()
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), privacy.changed.notified())
            .await
            .unwrap();
        assert!(
            privacy.refresh().await.is_err(),
            "a crashed helper must not silently restart"
        );
        assert!(privacy.state().error.is_some());
        privacy.close().await;
        assert!(!privacy.state().active);
        eprintln!(
            "helper: lifetime EOF exits normally; unexpected exit is reported and cleaned up"
        );
    }
}
