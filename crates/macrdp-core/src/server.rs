//! RDP server lifecycle: start, stop, metrics, connections

/// Parse "WxH" resolution string, e.g. "3840x2160" → Some((3840, 2160))
fn parse_resolution(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Resolve resolution config value to (width, height).
///
/// Supports three formats:
/// - "auto": use the main display's backing pixel dimensions
/// - "WxH" (e.g. "3840x2160"): use directly
/// - legacy numeric scale (e.g. "2"): multiply logical resolution by scale factor
pub fn resolve_resolution(
    res_mode: &str,
    logical_w: u16,
    logical_h: u16,
) -> (u16, u16) {
    let pixel_size = if res_mode == "auto" {
        macrdp_capture::detect_display_pixel_size()
            .map(|(w, h)| (w as u16, h as u16))
            .unwrap_or((logical_w, logical_h))
    } else {
        (logical_w, logical_h)
    };
    resolve_resolution_with_pixels(res_mode, (logical_w, logical_h), pixel_size)
}

pub(crate) fn resolve_resolution_with_pixels(
    res_mode: &str,
    logical_size: (u16, u16),
    pixel_size: (u16, u16),
) -> (u16, u16) {
    let (logical_w, logical_h) = logical_size;
    if res_mode == "auto" {
        tracing::info!(width = pixel_size.0, height = pixel_size.1, "Resolution auto: display pixels");
        pixel_size
    } else if let Some((w, h)) = parse_resolution(res_mode) {
        tracing::info!(w, h, "Resolution: explicit WxH");
        (w as u16, h as u16)
    } else if let Ok(scale) = res_mode.parse::<u32>() {
        // Legacy hidpi_scale: 1, 2, 3, 4 → multiply logical resolution
        let scale = scale.max(1).min(4);
        let (w, h) = (logical_w as u32 * scale, logical_h as u32 * scale);
        tracing::info!(scale, w, h, logical_w, logical_h, "Resolution: legacy hidpi_scale → {}x{}", w, h);
        (w as u16, h as u16)
    } else {
        tracing::warn!(res_mode, "Resolution: unrecognized value, using logical resolution");
        (logical_w, logical_h)
    }
}

use std::net::{SocketAddr, TcpListener};
use std::os::fd::AsFd;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc, Mutex, OnceLock, RwLock, Weak,
};
use std::time::Instant;

use anyhow::{Context, Result};
use ironrdp_server::gfx::GfxState;
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinHandle;

use crate::callbacks::*;
use crate::config::ServerConfig;
use crate::perf_stats::SharedPerfStats;
use crate::permissions;
use crate::tls;

// Only the server thread owns the live socket. A stopped handle must not keep
// the port occupied, even when the UI retains it after system Stop Sharing.
type LiveListener = Arc<OnceLock<Weak<tokio::net::TcpListener>>>;

/// Handle to a running RDP server. Use to query state and stop the server.
pub struct ServerHandle {
    port: u16,
    listener: LiveListener,
    started_at: Instant,
    gfx_state: Arc<Mutex<GfxState>>,
    shutdown_notify: Arc<Notify>,
    /// Shared with the server thread, which sets it when it exits for any reason.
    stopped: Arc<AtomicBool>,
    /// The OS thread running the RDP server (RdpServer is !Send, needs dedicated thread)
    server_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    metrics_task: Mutex<Option<JoinHandle<()>>>,
    config_tx: tokio::sync::mpsc::UnboundedSender<ConfigUpdate>,
    keyboard_mappings: Arc<RwLock<macrdp_input::KeyboardMappings>>,
    keyboard_recording: Arc<Mutex<Option<u32>>>,
    display_target: tokio::sync::watch::Sender<macrdp_capture::DisplayTarget>,
    display_state: Arc<RwLock<DisplayState>>,
    privacy_screen: Arc<crate::privacy::PrivacyScreen>,
}

impl Metrics {
    fn from_gfx(gfx: &GfxState) -> Self {
        use ironrdp_server::gfx::{BandwidthReport, DeliveryQuality, DeliveryState::*};
        let wall_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Metrics {
            fps: gfx.output_fps,
            bitrate_kbps: gfx.output_bitrate_kbps,
            rtt_ms: gfx.rtt_ewma_ms,
            bytes_sent: gfx.total_bytes_sent,
            timestamp: wall_time.as_secs(),
            encode_ms: gfx.last_encode_ms,
            avg_encode_ms: gfx.avg_encode_ms,
            net_ms: gfx.network_rtt_ms(),
            udp_graphics: gfx.udp_graphics(),
            bandwidth: gfx.bandwidth.map(|report| {
                let stale = report.sampled_at.elapsed() >= BandwidthReport::FRESH;
                let available_bps = report.available_bps.filter(|_| !stale);
                let delivery = &gfx.delivery;
                let reference = delivery.reference
                    .filter(|&(bps, _, _)| delivery.idle || available_bps.is_none()
                        || (delivery.quality == DeliveryQuality::Poor && gfx.output_fps == 0)
                        || (report.lower_bound && available_bps < Some(bps)))
                    .map(|(bps, lower_bound, at)| BandwidthReference {
                        bps, lower_bound, timestamp: wall_time.saturating_sub(at.elapsed()).as_secs(),
                    });
                let state = match report.state {
                    Healthy | Tight if stale => Assessing,
                    Stalled | Unstable | Recovering if report.evaluated_at.elapsed().as_secs() >= 2 => Assessing,
                    state => state,
                };
                BandwidthMetrics {
                    width: gfx.width,
                    height: gfx.height,
                    target_fps: report.target_fps,
                    ceiling_bps: report.ceiling_bps,
                    demand_bps: report.demand_bps,
                    available_bps,
                    lower_bound: report.lower_bound && !stale,
                    quality: match delivery.quality {
                        DeliveryQuality::Connected => "connected",
                        DeliveryQuality::Good => "good",
                        DeliveryQuality::Variable => "variable",
                        DeliveryQuality::Limited => "limited",
                        DeliveryQuality::Poor => "poor",
                    },
                    idle: delivery.idle,
                    reference,
                    state: match state {
                        Assessing => "assessing",
                        Healthy => "healthy",
                        Tight => "tight",
                        Unstable => "unstable",
                        Stalled => "stalled",
                        Recovering => "recovering",
                    },
                }
            }),
            last_frame_bytes: gfx.last_frame_bytes,
            network_quality: gfx.network_quality,
            pending_acks: gfx.pending_acks,
        }
    }
}

impl ServerHandle {
    /// The TCP port the server is listening on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Current server status.
    pub fn status(&self) -> ServerStatus {
        if self.stopped.load(Ordering::Relaxed) {
            ServerStatus::default()
        } else {
            ServerStatus {
                running: true,
                state: "running".to_string(),
                uptime_secs: self.started_at.elapsed().as_secs(),
                port: Some(self.port),
            }
        }
    }

    /// Current performance metrics.
    pub fn metrics(&self) -> Metrics {
        let gfx = self.gfx_state.lock().unwrap();
        Metrics::from_gfx(&gfx)
    }

    /// Push a hot config update to the running server.
    pub fn update_config(&self, update: ConfigUpdate) {
        let _ = self.config_tx.send(update);
    }

    /// Apply mappings before returning; the active input handler reads this same list.
    pub fn update_keyboard_mappings(&self, mappings: macrdp_input::KeyboardMappings) {
        *self.keyboard_mappings.write().unwrap() = mappings;
    }

    pub fn set_keyboard_recording(&self, session: Option<u32>) {
        *self.keyboard_recording.lock().unwrap() = session;
    }

    pub fn privacy_screen_state(&self) -> crate::callbacks::PrivacyScreenState {
        self.privacy_screen.state()
    }

    pub fn display_state(&self) -> DisplayState {
        let mut state = self.display_state.read().unwrap().clone();
        state.target = self.display_target.borrow().clone();
        if state.applied_target.is_none() {
            if let Ok(displays) = macrdp_capture::list_displays() { state.displays = displays; }
        }
        state
    }

    /// Prepare a replacement before disconnecting the active client.
    pub async fn restart(
        &self,
        config: ServerConfig,
        handler: impl ServerEventHandler,
    ) -> Result<Arc<Self>> {
        start_server_inner(config, Arc::new(handler), None, Some(self)).await
    }

    /// Gracefully stop the server.
    pub async fn stop(&self) -> Result<()> {
        // `stopped` is also set by the server thread when it exits on its own, so do not
        // early-return on it: the join/abort below must still run (handles are `take()`n,
        // so a second call is a no-op).
        if !self.stopped.swap(true, Ordering::Relaxed) {
            // notify_one stores a permit, so the signal is not lost if the server
            // thread has not reached `notified().await` yet.
            self.shutdown_notify.notify_one();
        }

        // Extract thread handle from mutex *before* the await point so that
        // the MutexGuard is dropped and the future remains Send.
        let thread = self.server_thread.lock().unwrap().take();
        if let Some(thread) = thread {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = thread.join();
            })
            .await;
        }
        // Cancel metrics task
        let task = self.metrics_task.lock().unwrap().take();
        if let Some(task) = task {
            task.abort();
        }
        Ok(())
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if !self.stopped.load(Ordering::Relaxed) {
            self.shutdown_notify.notify_one();
        }
    }
}

/// Arguments that are Send-safe, passed to the server thread.
/// RdpServer itself is !Send, so we pass everything needed to construct it.
struct ServerThreadArgs {
    config: ServerConfig,
    bind_addr: SocketAddr,
    listener: TcpListener,
    live_listener: LiveListener,
    restart_ready: Option<oneshot::Sender<oneshot::Sender<()>>>,
    tls_acceptor: ironrdp_server::tokio_rustls::TlsAcceptor,
    public_key: Vec<u8>,
    width: u16,
    height: u16,
    quality: macrdp_encode::Quality,
    encoder_pref: macrdp_encode::EncoderPreference,
    mode_444: bool,
    coord_mapper: crate::handler::MouseCoordMapper,
    gfx_state: Arc<Mutex<GfxState>>,
    shutdown_notify: Arc<Notify>,
    handler: Arc<dyn ServerEventHandler>,
    config_rx: tokio::sync::mpsc::UnboundedReceiver<ConfigUpdate>,
    keyboard_mappings: Arc<RwLock<macrdp_input::KeyboardMappings>>,
    keyboard_recording: Arc<Mutex<Option<u32>>>,
    display_target: tokio::sync::watch::Sender<macrdp_capture::DisplayTarget>,
    display_state: Arc<RwLock<DisplayState>>,
    privacy_screen: Arc<crate::privacy::PrivacyScreen>,
    perf_stats: Option<SharedPerfStats>,
    /// Hot-updatable capture frame rate (read by MacDisplay on each new connection).
    hot_fps: Arc<AtomicU32>,
}

/// Keep the actual port, including a previous fallback or OS-assigned port.
/// Never search for a different port behind the remote user's back.
fn restart_listener(live: &LiveListener, address: &str) -> Result<TcpListener> {
    use std::net::ToSocketAddrs;

    let listener = live.get().and_then(Weak::upgrade).context("RDP listener is no longer active")?;
    let current = listener.local_addr()?;
    let addresses: Vec<_> = (address, current.port()).to_socket_addrs()?.collect();
    if addresses.contains(&current) {
        return Ok(listener.as_fd().try_clone_to_owned()?.into());
    }
    TcpListener::bind(addresses.as_slice())
        .with_context(|| format!("无法在 {address} 绑定端口 {}", current.port()))
}

/// Try to bind to the given address. If the port is in use, try the next 99 ports.
/// Returns the successfully bound TcpListener and the actual port.
fn find_available_port(addr: &str, preferred_port: u16) -> Result<(TcpListener, u16)> {
    for offset in 0..100u16 {
        let port = preferred_port.checked_add(offset)
            .context("Port number overflow")?;
        let bind_addr = format!("{addr}:{port}");
        match TcpListener::bind((addr, port)) {
            Ok(listener) => {
                if offset > 0 {
                    tracing::warn!(
                        preferred = preferred_port,
                        actual = port,
                        "Preferred port in use, using alternative"
                    );
                }
                let actual = listener.local_addr()?.port();
                return Ok((listener, actual));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                tracing::debug!(port, "Port in use, trying next");
                continue;
            }
            Err(e) => {
                return Err(e).context(format!("Failed to bind to {bind_addr}"));
            }
        }
    }
    anyhow::bail!(
        "No available port found in range {}-{}",
        preferred_port,
        preferred_port.saturating_add(99)
    )
}

/// Start the RDP server with the given configuration and event handler.
/// Returns a handle to control the running server.
pub async fn start_server(
    config: ServerConfig,
    handler: impl ServerEventHandler,
) -> Result<Arc<ServerHandle>> {
    start_server_with_perf(config, handler, None).await
}

/// Like [`start_server`], but with an optional frame-level performance statistics
/// collector (CLI `--perf`). The caller keeps the `Arc` and prints the summary on exit.
pub async fn start_server_with_perf(
    config: ServerConfig,
    handler: impl ServerEventHandler,
    perf_stats: Option<SharedPerfStats>,
) -> Result<Arc<ServerHandle>> {
    let handler: Arc<dyn ServerEventHandler> = Arc::new(handler);

    with_startup_status(
        handler.as_ref(),
        start_server_inner(config, Arc::clone(&handler), perf_stats, None),
    )
    .await
}

/// Always complete the starting state, including failures before a handle exists.
async fn with_startup_status<T>(
    handler: &dyn ServerEventHandler,
    startup: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    handler.on_status_change(ServerStatus {
        running: true,
        state: "starting".to_string(),
        uptime_secs: 0,
        port: None,
    });

    let result = startup.await;
    let (running, state) = match &result {
        Ok(_) => (true, "running"),
        Err(error) => {
            tracing::error!("Failed to start server: {error:#}");
            (false, "error")
        }
    };
    handler.on_status_change(ServerStatus {
        running,
        state: state.to_string(),
        uptime_secs: 0,
        port: None,
    });
    result
}

async fn start_server_inner(
    config: ServerConfig,
    handler: Arc<dyn ServerEventHandler>,
    perf_stats: Option<SharedPerfStats>,
    previous: Option<&ServerHandle>,
) -> Result<Arc<ServerHandle>> {
    if config.audio.enabled {
        let audio = &config.audio;
        anyhow::ensure!(audio.sample_rate > 0 && audio.channels > 0
            && audio.channels.checked_mul(2).is_some()
            && audio.sample_rate.checked_mul(u32::from(audio.channels) * 2).is_some(),
            "Invalid PCM sample rate or channel count");
    }
    // Check and request permissions
    let perms = permissions::request_permissions();
    tracing::info!(?perms, "Permission status");

    // TLS
    let (tls_acceptor, public_key) =
        tls::server_identity(config.cert_path.as_deref(), config.key_path.as_deref())?;

    let layout = macrdp_capture::DesktopLayout::new(
        macrdp_capture::list_connected_displays()?, &config.display_target, 0, 0,
    )?;
    let (cg_w, cg_h) = (layout.logical_size.0 as u16, layout.logical_size.1 as u16);
    let (width, height) = if config.width > 0 && config.height > 0 {
        (config.width as u16, config.height as u16)
    } else { (cg_w, cg_h) };

    // Quality / encoder / chroma
    let quality = match config.quality.as_deref() {
        Some("low_latency") => macrdp_encode::Quality::LowLatency,
        Some("balanced") => macrdp_encode::Quality::Balanced,
        _ => macrdp_encode::Quality::HighQuality,
    };
    let encoder_pref = macrdp_encode::EncoderPreference::from_str_opt(config.encoder.as_deref());
    let mode_444 = config.chroma_mode.as_deref() == Some("avc444");

    // Resolution
    let res_mode = config.resolution.as_deref().unwrap_or("auto");
    let pixel_size = (layout.native_size.0.min(u16::MAX as u32) as u16,
        layout.native_size.1.min(u16::MAX as u32) as u16);
    let (width, height) = if config.width > 0 && config.height > 0 && res_mode == "auto" {
        (width, height)
    } else {
        resolve_resolution_with_pixels(res_mode, (width, height), pixel_size)
    };

    // Mouse coordinate mapping: mac = rdp × cg_logical ÷ rdp_desktop
    let coord_mapper = crate::handler::MouseCoordMapper::new(cg_w, cg_h, width, height);

    // GFX state (shared between server thread and metrics task)
    let gfx_state = Arc::new(Mutex::new(GfxState::new(width, height, mode_444)));
    gfx_state.lock().unwrap().max_qp = config.max_qp;

    let address = config.bind_address.trim();
    let address = if address.is_empty() { "0.0.0.0" } else { address };
    let (listener, port) = if let Some(old) = previous {
        (restart_listener(&old.listener, address)?, old.port)
    } else {
        find_available_port(address, config.port)?
    };
    let bind_addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let live_listener = LiveListener::default();
    let (restart_ready, ready) = oneshot::channel();
    let shutdown_notify = Arc::new(Notify::new());
    let (config_tx, config_rx) = tokio::sync::mpsc::unbounded_channel::<ConfigUpdate>();
    let hot_fps = Arc::new(AtomicU32::new(config.frame_rate));
    let keyboard_mappings = Arc::new(RwLock::new(config.keyboard_mappings.clone()));
    let keyboard_recording = Arc::new(Mutex::new(None));
    let (display_target, _) = tokio::sync::watch::channel(config.display_target.clone());
    let display_state = Arc::new(RwLock::new(DisplayState {
        target: layout.target, applied_target: None, displays: layout.available, error: None,
    }));
    let privacy_screen = Arc::new(crate::privacy::PrivacyScreen::new(config.privacy_screen));
    let stopped = Arc::new(AtomicBool::new(false));

    // Pack everything the server thread needs
    let args = ServerThreadArgs {
        config: config.clone(),
        bind_addr,
        listener,
        live_listener: Arc::clone(&live_listener),
        restart_ready: previous.map(|_| restart_ready),
        tls_acceptor,
        public_key,
        width,
        height,
        quality,
        encoder_pref,
        mode_444,
        coord_mapper,
        gfx_state: Arc::clone(&gfx_state),
        shutdown_notify: Arc::clone(&shutdown_notify),
        handler: Arc::clone(&handler),
        config_rx,
        keyboard_mappings: Arc::clone(&keyboard_mappings),
        keyboard_recording: Arc::clone(&keyboard_recording),
        display_target: display_target.clone(),
        display_state: Arc::clone(&display_state),
        privacy_screen: Arc::clone(&privacy_screen),
        perf_stats,
        hot_fps: Arc::clone(&hot_fps),
    };

    // Spawn RDP server on a dedicated OS thread.
    // RdpServer is !Send (contains dyn SoundServerFactory, dyn CliprdrServerFactory),
    // so we construct and run it entirely within this thread.
    let thread_stopped = Arc::clone(&stopped);
    let handler_for_thread = Arc::clone(&handler);
    let server_thread = std::thread::Builder::new()
        .name("rdp-server".into())
        .spawn(move || {
            let shutdown_requested = run_server_thread(args);
            // Any exit (TLS error, server.run() error, shutdown) means we are no longer running.
            thread_stopped.store(true, Ordering::Relaxed);
            if shutdown_requested {
                handler_for_thread.on_status_change(ServerStatus::default());
            }
        })
        .context("Failed to spawn RDP server thread")?;

    if let Some(old) = previous {
        // The replacement has initialized TLS, RDP and its event loop, but
        // cannot accept until the old session has released input and display.
        let activate = ready.await.context("Replacement RDP server failed to initialize")?;
        old.stop().await?;
        activate.send(()).map_err(|_| anyhow::anyhow!("Replacement RDP server exited"))?;
    }

    // Spawn metrics ticker (1 second interval) — all types here are Send
    let metrics_gfx = Arc::clone(&gfx_state);
    let metrics_stopped = Arc::clone(&stopped);
    let handler_for_metrics = Arc::clone(&handler);
    let metrics_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        // Tokio's first tick is immediate; allow a full sampling interval first.
        interval.tick().await;
        loop {
            interval.tick().await;
            if metrics_stopped.load(Ordering::Relaxed) {
                handler_for_metrics.on_metrics(Metrics::default());
                break;
            }
            let metrics = {
                let mut gfx = metrics_gfx.lock().unwrap();
                gfx.sample_output_fps(Instant::now());
                gfx.sample_encode_ms();
                Metrics::from_gfx(&gfx)
            };
            if let Some(bw) = &metrics.bandwidth {
                tracing::debug!(target: "macrdp_perf", state = bw.state, available_bps = bw.available_bps,
                    lower_bound = bw.lower_bound, demand_bps = bw.demand_bps, ceiling_bps = bw.ceiling_bps,
                    udp = metrics.udp_graphics, quality = bw.quality, idle = bw.idle,
                    reference_bps = bw.reference.as_ref().map(|r| r.bps), "Video bandwidth");
            }
            handler_for_metrics.on_metrics(metrics);
        }
    });

    let handle = Arc::new(ServerHandle {
        port,
        listener: live_listener,
        started_at: Instant::now(),
        gfx_state,
        shutdown_notify,
        stopped,
        server_thread: Mutex::new(Some(server_thread)),
        metrics_task: Mutex::new(Some(metrics_task)),
        config_tx,
        keyboard_mappings,
        keyboard_recording,
        display_target,
        display_state,
        privacy_screen,
    });

    Ok(handle)
}

fn resolve_credentials(configured: Option<(String, String)>) -> ironrdp_server::Credentials {
    let (username, password) = configured.unwrap_or_else(|| {
        use rand::Rng;
        let mut rng = rand::rng();
        let alphabet = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let password: String = (0..8)
            .map(|_| alphabet[rng.random_range(0..alphabet.len())] as char)
            .collect();
        let user = "macrdp".to_string();
        tracing::warn!("No credentials in config, using generated credentials");
        println!("\n  ┌──────────────────────────────────┐");
        println!("  │  Username: {:<22}│", &user);
        println!("  │  Password: {:<22}│", &password);
        println!("  └──────────────────────────────────┘\n");
        (user, password)
    });
    ironrdp_server::Credentials { username, password, domain: None }
}

/// Runs the RDP server entirely on the current thread. Called from the dedicated
/// server thread. Constructs the !Send RdpServer here so it never crosses thread
/// boundaries. Returns whether it exited in response to a stop request.
fn run_server_thread(args: ServerThreadArgs) -> bool {
    use crate::display::MacDisplay;
    use crate::handler::MacInputHandler;
    use ironrdp_server::RdpServer;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Failed to create tokio runtime for RDP server");

    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let mut config_rx = args.config_rx;

        // Create input handler (clone coord_mapper — shared with display for resize sync)
        let input_handler = MacInputHandler::new(args.coord_mapper.clone())
            .with_display_target(args.display_target.clone())
            .with_keyboard_mappings(args.keyboard_mappings)
            .with_keyboard_recording(args.keyboard_recording, Arc::clone(&args.handler));

        // Audio setup — shared sender slot, recreated per connection by AudioFactory
        let shared_audio_tx = if args.config.audio.enabled {
            Some(macrdp_audio::new_shared_audio_tx())
        } else {
            None
        };

        // Create audio factory
        let sound_factory: Option<Box<dyn ironrdp_server::SoundServerFactory>> =
            if let Some(ref shared_tx) = shared_audio_tx {
                Some(Box::new(macrdp_audio::MacAudioFactory::new(
                    shared_tx.clone(),
                    args.config.audio.sample_rate,
                    args.config.audio.channels,
                )))
            } else {
                None
            };

        // Clipboard factory
        let cliprdr_factory: Option<Box<dyn ironrdp_server::CliprdrServerFactory>> =
            if args.config.clipboard.enabled {
                let temp_dir = dirs::cache_dir()
                    .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
                    .join("macrdp")
                    .join("clipboard");
                Some(Box::new(macrdp_clipboard::MacClipboardFactory::new(
                    temp_dir,
                    args.config.clipboard.max_file_size_mb,
                    args.config.clipboard.file_transfer,
                )))
            } else {
                None
            };

        // Create display
        let res_fixed = args.config.resolution.as_deref().unwrap_or("auto") != "auto";
        let fixed_resolution = (args.config.width > 0 && args.config.height > 0) || res_fixed;
        let bitrate_override = args.config.bitrate_mbps.map(|mbps| mbps * 1_000_000);
        let show_cursor = args.config.show_cursor.unwrap_or(true);
        let cursor_pdu = args.config.cursor_mode.as_deref() != Some("embedded");
        let disconnect_action = Arc::new(Mutex::new(args.config.disconnect_action));
        let mut display = MacDisplay::new(
            args.width,
            args.height,
            fixed_resolution,
            args.config.frame_rate,
            args.quality,
            args.encoder_pref,
            args.mode_444,
            show_cursor,
            cursor_pdu,
            bitrate_override,
            Arc::clone(&args.gfx_state),
            args.coord_mapper,
            shared_audio_tx,
            args.perf_stats,
            Arc::clone(&args.hot_fps),
            Arc::clone(&args.shutdown_notify),
            Arc::clone(&disconnect_action),
            args.display_target.subscribe(),
            Arc::clone(&args.display_state),
        );

        display.events = Some(Arc::clone(&args.handler));
        display.privacy_screen = Arc::clone(&args.privacy_screen);

        // Build RDP server (this is the !Send type)
        let mut server = RdpServer::builder()
            .with_addr(args.bind_addr)
            .with_hybrid(args.tls_acceptor, args.public_key)
            .with_input_handler(input_handler)
            .with_display_handler(display)
            .with_sound_factory(sound_factory)
            .with_cliprdr_factory(cliprdr_factory)
            .build();

        server.set_gfx_state(Arc::clone(&args.gfx_state));
        server.set_udp_enabled(args.config.transport != crate::TransportMode::Tcp);
        server.set_prefer_udp(args.config.transport == crate::TransportMode::PreferUdp);

        let credentials = resolve_credentials(args.config.username.zip(args.config.password));
        tracing::info!(username = %credentials.username, "Authentication configured");
        server.set_credentials(Some(credentials));

        let listener = match tokio::net::TcpListener::from_std(args.listener) {
            Ok(listener) => Arc::new(listener),
            Err(error) => {
                tracing::error!(%error, "Failed to register RDP listener");
                args.handler.on_status_change(ServerStatus {
                    state: "error".into(),
                    ..ServerStatus::default()
                });
                return false;
            }
        };
        let _ = args.live_listener.set(Arc::downgrade(&listener));
        if let Some(ready) = args.restart_ready {
            let (activate, wait) = oneshot::channel();
            if ready.send(activate).is_err() || wait.await.is_err() {
                return false;
            }
        }
        tracing::info!(%args.bind_addr, "RDP server listening");

        // Spawn config hot-update listener
        let gfx_for_config = Arc::clone(&args.gfx_state);
        let fps_for_config = Arc::clone(&args.hot_fps);
        let ev_sender = server.event_sender().clone();
        tokio::task::spawn_local(async move {
            while let Some(update) = config_rx.recv().await {
                match update {
                    ConfigUpdate::FrameRate(fps) => {
                        tracing::info!(fps, "Hot-update: frame_rate (next connection)");
                        fps_for_config.store(fps, Ordering::Relaxed);
                    }
                    ConfigUpdate::BitrateKbps(kbps) => {
                        let bps = kbps * 1000;
                        tracing::info!(bitrate_kbps = kbps, "Hot-update: bitrate");
                        gfx_for_config.lock().unwrap().target_bitrate = Some(bps);
                    }
                    ConfigUpdate::LogLevel(level) => {
                        tracing::info!(%level, "Hot-update: log_level");
                    }
                    ConfigUpdate::ShowCursor(show) => {
                        tracing::info!(show_cursor = show, "Hot-update: show_cursor (next connection)");
                        gfx_for_config.lock().unwrap().show_cursor = Some(show);
                    }
                    ConfigUpdate::Resolution(res) => {
                        tracing::info!(%res, "Hot-update: resolution (next connection)");
                        gfx_for_config.lock().unwrap().resolution = Some(res);
                    }
                    ConfigUpdate::Encoder(enc) => {
                        tracing::info!(%enc, "Hot-update: encoder (next connection)");
                        gfx_for_config.lock().unwrap().encoder_pref = Some(enc);
                    }
                    ConfigUpdate::ChromaMode(mode) => {
                        let avc444 = mode == "avc444";
                        tracing::info!(%mode, avc444, "Hot-update: chroma_mode (next connection)");
                        gfx_for_config.lock().unwrap().chroma_mode = Some(mode);
                    }
                    ConfigUpdate::DisconnectAction(action) => {
                        tracing::info!(?action, "Hot-update: disconnect_action (next connection)");
                        *disconnect_action.lock().unwrap() = action;
                    }
                    ConfigUpdate::PrivacyScreen(enabled) => {
                        args.privacy_screen.set_enabled(enabled);
                    }
                    ConfigUpdate::DisplayTarget(target) => {
                        args.display_target.send_replace(target);
                    }
                    ConfigUpdate::Credentials { username, password } => {
                        tracing::info!(%username, "Hot-update: credentials");
                        let _ = ev_sender.send(ironrdp_server::ServerEvent::SetCredentials(
                            resolve_credentials((!password.is_empty()).then_some((username, password)))
                        ));
                    }
                }
            }
        });

        let shutdown_requested = tokio::select! {
            biased;
            _ = args.shutdown_notify.notified() => {
                tracing::info!("Shutdown signal received, stopping server");
                true
            }
            result = server.run_with_listener(&listener) => {
                if let Err(e) = result {
                    tracing::error!("RDP server error: {e}");
                    args.handler.on_status_change(ServerStatus {
                        running: false,
                        state: "error".to_string(),
                        uptime_secs: 0,
                        port: None,
                    });
                }
                false
            }
        };
        server.finish_connection().await;
        shutdown_requested
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_stalls_survive_an_older_bandwidth_sample() {
        use crate::bitrate_controller::{BitrateController, NetworkQuality};
        use ironrdp_server::gfx::DeliveryState;
        use std::time::Duration;

        let mut gfx = GfxState::new(3840, 2160, false);
        let mut report = BitrateController::new(32_000_000, 60, NetworkQuality::from_ip(false)).bandwidth_report();
        report.available_bps = Some(5_000_000);
        report.lower_bound = true;
        report.sampled_at -= Duration::from_secs(3);
        report.state = DeliveryState::Unstable;
        gfx.bandwidth = Some(report);
        assert_eq!(Metrics::from_gfx(&gfx).bandwidth.unwrap().state, "unstable");
        report.evaluated_at = report.sampled_at;
        gfx.bandwidth = Some(report);
        assert_eq!(Metrics::from_gfx(&gfx).bandwidth.unwrap().state, "assessing");
    }

    #[test]
    fn network_status_distinguishes_idle_from_blocked_and_reconnected() {
        use crate::bitrate_controller::{BitrateController, NetworkQuality};
        use std::time::Duration;

        let mut gfx = GfxState::new(3840, 2160, false);
        let mut report = BitrateController::new(32_000_000, 60, NetworkQuality::from_ip(false)).bandwidth_report();
        report.available_bps = Some(9_000_000);
        report.sampled_at -= Duration::from_secs(5);
        gfx.bandwidth = Some(report);
        gfx.delivery.record_window(false, false);
        gfx.sample_output_fps(Instant::now());

        report.available_bps = Some(2_000_000);
        report.lower_bound = true;
        report.sampled_at = Instant::now();
        gfx.bandwidth = Some(report);
        gfx.delivery.record_window(false, false);
        gfx.sample_output_fps(Instant::now());
        let active = Metrics::from_gfx(&gfx);
        let reference = active.bandwidth.unwrap().reference.unwrap();
        assert_eq!(reference.bps, 9_000_000);
        assert!(!reference.lower_bound && reference.timestamp <= active.timestamp - 5);

        gfx.sample_output_fps(Instant::now());
        let idle = Metrics::from_gfx(&gfx).bandwidth.unwrap();
        assert!(idle.idle && idle.quality == "good");
        assert_eq!(idle.reference.unwrap().bps, 9_000_000);

        // A frozen stream can have the same zero output as a quiet desktop.
        gfx.pending_acks = 12;
        gfx.delivery.record_window(true, false);
        gfx.sample_output_fps(Instant::now());
        let blocked = Metrics::from_gfx(&gfx).bandwidth.unwrap();
        assert!(!blocked.idle && blocked.quality == "poor");
        gfx.sample_output_fps(Instant::now());
        assert_eq!(Metrics::from_gfx(&gfx).bandwidth.unwrap().quality, "poor");

        gfx.last_frame_bytes = 1024;
        gfx.record_frame_sent();
        gfx.reset_session();
        gfx.bandwidth = Some(report);
        gfx.sample_output_fps(Instant::now());
        let reconnect = Metrics::from_gfx(&gfx).bandwidth.unwrap();
        assert!(reconnect.reference.is_none() && reconnect.quality == "connected");
    }

    #[test]
    fn resolution_modes_distinguish_logical_points_from_backing_pixels() {
        let logical = (1920, 1080);
        let pixels = (3840, 2160);
        assert_eq!(resolve_resolution_with_pixels("auto", logical, pixels), pixels);
        assert_eq!(resolve_resolution("5120x2880", 1920, 1080), (5120, 2880));
        assert_eq!(resolve_resolution("2", 1920, 1080), pixels);
        assert_eq!(resolve_resolution("1", 1920, 1080), logical);
        assert_eq!(resolve_resolution_with_pixels("auto", (2560, 1440), pixels), pixels);
        assert_eq!(resolve_resolution_with_pixels("auto", logical, logical), logical);
    }

    #[tokio::test]
    async fn restart_keeps_the_port_and_queued_reconnects() {
        let old = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
        let addr = old.local_addr().unwrap();
        let live = LiveListener::default();
        live.set(Arc::downgrade(&old)).unwrap();
        assert!(restart_listener(&live, "invalid address!").is_err());
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let next = restart_listener(&live, "127.0.0.1").unwrap();
        drop(old);
        let next = tokio::net::TcpListener::from_std(next).unwrap();
        assert_eq!(next.local_addr().unwrap(), addr);
        let (_, peer) = tokio::time::timeout(std::time::Duration::from_secs(2), next.accept())
            .await.unwrap().unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
    }

    #[derive(Default)]
    struct StatusRecorder(Mutex<Vec<ServerStatus>>);

    impl ServerEventHandler for StatusRecorder {
        fn on_status_change(&self, status: ServerStatus) {
            self.0.lock().unwrap().push(status);
        }
    }

    #[tokio::test]
    async fn startup_reports_success_or_failure_instead_of_remaining_starting() {
        for succeeds in [true, false] {
            let handler = StatusRecorder::default();
            let result = with_startup_status(&handler, async {
                if succeeds {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("certificate directory is not writable"))
                }
            })
            .await;

            let statuses = handler.0.lock().unwrap();
            assert_eq!(statuses.len(), 2);
            assert_eq!(statuses[0].state, "starting");
            assert_eq!(statuses[1].running, succeeds);
            assert_eq!(statuses[1].state, if succeeds { "running" } else { "error" });
            if succeeds {
                result.unwrap();
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "certificate directory is not writable"
                );
            }
        }
    }
}
