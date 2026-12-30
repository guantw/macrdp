use anyhow::Result;
use bytes::Bytes;
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayUpdate, GfxFrameUpdate, GfxUncompressedUpdate,
    PixelFormat as RdpPixelFormat, RdpServerDisplay, RdpServerDisplayUpdates,
    UncompressedRect, gfx::GfxState,
};
use macrdp_audio::SharedAudioTx;
use macrdp_capture::{CaptureConfig, CapturePixelFormat, CapturedFrame, DesktopCapturer, DisplayTarget, FrameData, SafePixelBuffer};
use macrdp_encode::{self, EncoderConfig, Quality, VideoEncoder};
use std::collections::VecDeque;
use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::bitrate_controller::{BitrateController, FrameStats, NetworkQuality, is_private_ip};
use crate::callbacks::{ConnectionEvent, ConnectionInfo, DisconnectionInfo, ServerEventHandler};
use crate::cursor::CursorWatcher;
use crate::config::DisconnectAction;
use crate::display_power::DisplaySession;
use crate::handler::MouseCoordMapper;
use crate::perf_stats::SharedPerfStats;

/// Maximum total dirty area (in pixels) for the uncompressed GFX path.
/// Below this threshold, raw pixels are sent instead of H.264 encoding.
/// 65536 pixels ≈ 256×256 rect ≈ 256 KB of raw BGRA data.
const UNCOMPRESSED_MAX_PIXELS: u32 = 65536;

/// Display adapter that bridges ScreenCapturer to ironrdp-server
pub struct MacDisplay {
    width: u16,
    height: u16,
    /// Main display backing pixels, when available, used by Auto.
    native_size: Option<(u16, u16)>,
    /// Client resize limits retain the existing fallback when display queries fail.
    max_width: u16,
    max_height: u16,
    /// Whether resolution is fixed by config (true) or follows client (false)
    fixed_resolution: bool,
    frame_rate: u32,
    quality: Quality,
    encoder_pref: macrdp_encode::EncoderPreference,
    /// Whether AVC444 mode is requested by config
    mode_444: bool,
    show_cursor: bool,
    /// Send the cursor as RDP pointer PDUs (client-side rendering) instead of compositing it
    /// into the captured frame.
    cursor_pdu: bool,
    /// Explicit bitrate (config or hot-update). When set it wins over the fps/size-derived value.
    bitrate_override: Option<u32>,
    base_bitrate: u32,
    gfx_state: Arc<Mutex<GfxState>>,
    coord_mapper: MouseCoordMapper,
    /// Shared audio sender slot — updated per connection by AudioFactory
    shared_audio_tx: Option<SharedAudioTx>,
    /// Shared performance statistics collector (None = disabled)
    perf_stats: Option<SharedPerfStats>,
    /// Hot-updatable frame rate (written by the config task, read per connection)
    hot_fps: Arc<AtomicU32>,
    /// Stop the service when sharing is cancelled from the macOS menu bar.
    stop_requested: Arc<tokio::sync::Notify>,
    disconnect_action: Arc<Mutex<DisconnectAction>>,
    session: Option<DisplaySession>,
    pub(crate) events: Option<Arc<dyn ServerEventHandler>>,
    connection: Option<(ConnectionInfo, Instant)>,
    desktop_mirror: Option<crate::desktop_mirror::DesktopMirror>,
    display_target: tokio::sync::watch::Receiver<DisplayTarget>,
    refresh_rect: tokio::sync::watch::Sender<()>,
    display_state: Arc<RwLock<crate::callbacks::DisplayState>>,
    pub(crate) privacy_screen: Arc<crate::privacy::PrivacyScreen>,
}

impl MacDisplay {
    pub fn new(
        width: u16, height: u16,
        fixed_resolution: bool,
        frame_rate: u32, quality: Quality,
        encoder_pref: macrdp_encode::EncoderPreference,
        mode_444: bool,
        show_cursor: bool,
        cursor_pdu: bool,
        bitrate_override: Option<u32>,
        gfx_state: Arc<Mutex<GfxState>>,
        coord_mapper: MouseCoordMapper,
        shared_audio_tx: Option<SharedAudioTx>,
        perf_stats: Option<SharedPerfStats>,
        hot_fps: Arc<AtomicU32>,
        stop_requested: Arc<tokio::sync::Notify>,
        disconnect_action: Arc<Mutex<DisconnectAction>>,
        display_target: tokio::sync::watch::Receiver<DisplayTarget>,
        display_state: Arc<RwLock<crate::callbacks::DisplayState>>,
    ) -> Self {
        let base_bitrate = bitrate_override
            .unwrap_or_else(|| macrdp_encode::screen_bitrate(width as u32, height as u32, frame_rate as f32, quality));
        tracing::info!(base_bitrate_mbps = base_bitrate as f64 / 1_000_000.0, "Base bitrate");
        let native_size = macrdp_capture::list_connected_displays().ok().and_then(|displays|
            macrdp_capture::DesktopLayout::new(displays, &display_target.borrow(), 0, 0).ok()
        ).map(|layout| (layout.native_size.0.min(u16::MAX as u32) as u16,
            layout.native_size.1.min(u16::MAX as u32) as u16));
        let (max_width, max_height) = native_size
            .map(|(w, h)| (width.max(w), height.max(h)))
            .unwrap_or((width.max(3840), height.max(2160)));
        Self {
            width, height,
            native_size, max_width, max_height,
            fixed_resolution,
            frame_rate, quality, encoder_pref, mode_444, show_cursor, cursor_pdu, bitrate_override, base_bitrate, gfx_state,
            coord_mapper,
            shared_audio_tx,
            perf_stats,
            hot_fps,
            stop_requested,
            disconnect_action,
            session: None,
            events: None,
            connection: None,
            desktop_mirror: None,
            display_target,
            refresh_rect: tokio::sync::watch::Sender::new(()),
            display_state,
            privacy_screen: Arc::new(crate::privacy::PrivacyScreen::new(false)),
        }
    }
}

impl MacDisplay {
    /// `bitrate_override` wins; otherwise derive from current size / fps / quality.
    fn recompute_bitrate(&mut self) {
        self.base_bitrate = self.bitrate_override.unwrap_or_else(|| macrdp_encode::screen_bitrate(
            self.width as u32, self.height as u32, self.frame_rate as f32, self.quality,
        ));
    }

    fn apply_resize(&mut self, width: u16, height: u16, source: &str) {
        let (w, h) = (width, height);
        if w > 0 && h > 0 && (w != self.width || h != self.height) {
            tracing::info!(
                old_w = self.width, old_h = self.height,
                new_w = w, new_h = h,
                source,
                "Applying resolution change"
            );
            self.width = w;
            self.height = h;
            self.recompute_bitrate();
            self.coord_mapper.update_rdp_size(w, h);
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for MacDisplay {
    fn refresh_rect_signal(&self) -> Option<&tokio::sync::watch::Sender<()>> {
        Some(&self.refresh_rect)
    }

    fn prepare_connection(&mut self) {
        let target = self.display_target.borrow().clone();
        match macrdp_capture::list_connected_displays().and_then(|displays|
            macrdp_capture::DesktopLayout::new(displays, &target, 0, 0)
        ) {
            Ok(layout) => {
                let native = (layout.native_size.0.min(u16::MAX as u32) as u16,
                    layout.native_size.1.min(u16::MAX as u32) as u16);
                self.native_size = Some(native);
                self.max_width = if self.fixed_resolution { native.0.max(self.width) } else { native.0 };
                self.max_height = if self.fixed_resolution { native.1.max(self.height) } else { native.1 };
                if !self.fixed_resolution { self.apply_resize(native.0, native.1, "selected-displays"); }
            }
            Err(error) => tracing::warn!(%error, "Keeping the previous desktop size until displays are available"),
        }
    }

    async fn connection_started(&mut self) {
        self.session = Some(DisplaySession::begin(*self.disconnect_action.lock().unwrap()));
        self.privacy_screen.begin();
        if let Some(events) = &self.events {
            let info = {
                let gfx = self.gfx_state.lock().unwrap();
                ConnectionInfo {
                    client_ip: gfx.peer_addr.map(|ip| ip.to_string()).unwrap_or_default(),
                    client_name: gfx.client_name.clone(),
                    connected_at: chrono::Utc::now().to_rfc3339(),
                }
            };
            self.connection = Some((info.clone(), Instant::now()));
            events.on_connection(ConnectionEvent::Connected(info));
        }
    }

    async fn set_client_monitor_count(&mut self, count: usize) -> Result<()> {
        tracing::info!(count, "Client session monitor count");
        if count == 1 {
            self.desktop_mirror = Some(crate::desktop_mirror::DesktopMirror::start().await
                .map_err(|error| {
                    self.display_state.write().unwrap().error =
                        Some(format!("Single-screen desktop: {error:#}"));
                    error
                })?);
        }
        Ok(())
    }

    async fn connection_closed(&mut self) {
        // Cleanup may be re-entered if stopping the service cancels an in-flight close.
        if let (Some(events), Some((info, start))) = (&self.events, self.connection.take()) {
            let bytes_total = self.gfx_state.lock().unwrap().total_bytes_sent;
            events.on_connection(ConnectionEvent::Disconnected(DisconnectionInfo {
                client_ip: info.client_ip,
                client_name: info.client_name,
                connected_at: info.connected_at,
                duration_secs: start.elapsed().as_secs(),
                bytes_total,
            }));
        }
        self.privacy_screen.close().await;
        if let Some(mirror) = self.desktop_mirror.take() {
            mirror.stop().await;
        }
        if let Some(session) = self.session.as_mut() {
            session.finish().await;
        }
        self.session = None;
        self.display_state.write().unwrap().applied_target = None;
    }

    async fn size(&mut self) -> DesktopSize {
        DesktopSize { width: self.width, height: self.height }
    }

    fn request_resize(&mut self, width: u16, height: u16) {
        if self.fixed_resolution {
            tracing::debug!("Ignoring resize request — resolution is fixed by config");
            return;
        }
        self.apply_resize(width.min(self.max_width), height.min(self.max_height), "client-requested");
    }

    fn set_size(&mut self, width: u16, height: u16) {
        self.apply_resize(width, height, "server-config");
        self.fixed_resolution = true;
    }

    fn set_resolution(&mut self, resolution: &str) {
        let logical_size = self.coord_mapper.logical_size();
        let (width, height) = crate::server::resolve_resolution_with_pixels(
            resolution, logical_size, self.native_size.unwrap_or(logical_size),
        );
        self.apply_resize(width, height, "server-config");
        self.fixed_resolution = resolution != "auto";
    }

    async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
        // Apply hot-updated settings (written by the config task into GfxState / hot_fps).
        // fps first: an explicit target_bitrate must win over the fps-derived default.
        let hot_fps = self.hot_fps.load(Ordering::Relaxed);
        if hot_fps > 0 && hot_fps != self.frame_rate {
            self.frame_rate = hot_fps;
        }
        let max_qp;
        {
            let mut gs = self.gfx_state.lock().unwrap();
            max_qp = gs.max_qp;
            if let Some(bps) = gs.target_bitrate {
                self.bitrate_override = Some(bps);
            }
            if let Some(show) = gs.show_cursor {
                self.show_cursor = show;
            }
            if let Some(pref) = gs.encoder_pref.as_deref() {
                self.encoder_pref = macrdp_encode::EncoderPreference::from_str_opt(Some(pref));
            }
            if let Some(mode) = gs.chroma_mode.as_deref() {
                self.mode_444 = mode == "avc444";
                gs.avc444_enabled = self.mode_444;
            }
        }
        self.recompute_bitrate();

        // Create the H.264 encoder first: the capture pixel format depends on what the encoder
        // that was *actually* built accepts (VT→OpenH264 fallback must never be fed NV12).
        let enc_params = EncoderConfig {
            width: self.width as u32,
            height: self.height as u32,
            fps: self.frame_rate as f32,
            quality: self.quality,
            pref: self.encoder_pref,
            mode_444: self.mode_444,
            bitrate: self.base_bitrate,
            max_qp: max_qp.unwrap_or(macrdp_encode::DEFAULT_MAX_QP),
        };
        let mut encoder = build_encoder(enc_params, max_qp.is_none());
        if encoder.is_some() {
            tracing::info!("H.264 encoder available — will use GFX path when client supports it");
        }
        let zero_copy = encoder.as_ref().is_some_and(|e| e.supports_pixel_buffer()) && !self.mode_444;

        let mut capture_config = CaptureConfig {
            width: self.width as u32,
            height: self.height as u32,
            frame_rate: self.frame_rate,
            pixel_format: if zero_copy {
                CapturePixelFormat::nv12(macrdp_encode::LIMITED_RANGE)
            } else {
                CapturePixelFormat::Bgra
            },
            show_cursor: self.show_cursor && !self.cursor_pdu,
        };
        // Read the current audio sender from the shared slot (set by AudioFactory per connection)
        let audio_tx = self.shared_audio_tx.as_ref()
            .and_then(|shared| shared.lock().unwrap().clone());
        let target = self.display_target.borrow_and_update().clone();
        let capturer = DesktopCapturer::with_window_source(
            capture_config.clone(), &target, audio_tx, Arc::clone(&self.stop_requested), true,
            || self.privacy_screen.refresh(),
        ).await.map_err(|error| {
            if self.privacy_screen.state().active { self.privacy_screen.failed(&error); }
            error
        })?;
        capture_config.pixel_format = capturer.pixel_format();
        *self.display_state.write().unwrap() = crate::callbacks::DisplayState {
            target: capturer.layout.target.clone(), applied_target: Some(capturer.layout.target.clone()),
            displays: capturer.layout.available.clone(), error: None,
        };

        let (peer_addr, tcp_rtt_ms, max_pointer, suppress_notify) = {
            let gfx = self.gfx_state.lock().unwrap();
            (
                gfx.peer_addr,
                gfx.tcp_rtt_ms(),
                gfx.max_pointer_size as usize,
                Arc::clone(&gfx.suppress_notify),
            )
        };
        let network = NetworkQuality::from_connection(
            peer_addr.is_some_and(is_private_ip),
            tcp_rtt_ms,
        );
        let initial_fps = capture_config.frame_rate;
        let mut bitrate_ctrl = BitrateController::new(self.base_bitrate, initial_fps, network);
        bitrate_ctrl.set_video_format(enc_params.width, enc_params.height, enc_params.quality);
        bitrate_ctrl.start_conservative();
        let start_bitrate = bitrate_ctrl.current_bitrate();
        if start_bitrate != self.base_bitrate {
            if let Some(enc) = &mut encoder {
                enc.set_bitrate(start_bitrate);
            }
            tracing::info!(
                start_mbps = start_bitrate as f64 / 1_000_000.0,
                ceiling_mbps = self.base_bitrate as f64 / 1_000_000.0,
                tcp_rtt_ms = network.rtt_ms,
                "Conservative cold-start bitrate applied"
            );
        }
        {
            let mut gfx = self.gfx_state.lock().unwrap();
            gfx.set_video_rate(start_bitrate, initial_fps);
            gfx.bandwidth = Some(bitrate_ctrl.bandwidth_report());
        }

        let cursor = (self.show_cursor && self.cursor_pdu)
            .then(|| CursorWatcher::spawn(self.coord_mapper.scale(), max_pointer));

        Ok(Box::new(MacDisplayUpdates {
            capturer,
            coord_mapper: self.coord_mapper.clone(),
            cursor,
            capture_config,
            encoder,
            enc_params,
            gfx_state: Arc::clone(&self.gfx_state),
            mode_444: self.mode_444,
            pending: VecDeque::with_capacity(2),
            last_completed: None,
            deferred_capture: None,
            display_frame_count: 0,
            idle_frame_count: 0,
            last_idr_time: Instant::now(),
            last_frame_cache: None,
            bitrate_ctrl,
            last_applied_fps: initial_fps,
            perf_stats: self.perf_stats.clone(),
            session_start: Instant::now(),
            bitmap_fallback: false,
            keyframe_requested: true,
            ack_skip_streak: 0,
            last_full_uncompressed: None,
            last_sck_retry: None,
            shared_audio_tx: self.shared_audio_tx.clone(),
            stop_requested: Arc::clone(&self.stop_requested),
            suppressed: false,
            suppress_notify,
            cache_unsent: false,
            encode_fail_streak: 0,
            last_set_bitrate: start_bitrate,
            capture_format_dirty: false,
            flush_fail_streak: 0,
            next_flush_at: Instant::now(),
            display_target: self.display_target.clone(),
            refresh_rect: self.refresh_rect.subscribe(),
            display_state: Arc::clone(&self.display_state),
            last_topology_check: Instant::now(),
            requested_target: target,
            privacy_screen: Arc::clone(&self.privacy_screen),
        }))
    }
}

/// `create_encoder` with the failure logged — a missing encoder means the bitmap/uncompressed path.
fn build_encoder(cfg: EncoderConfig, adaptive_qp: bool) -> Option<Box<dyn VideoEncoder>> {
    let mut encoder = macrdp_encode::create_encoder(cfg)
        .map_err(|e| tracing::error!("H.264 encoder creation failed: {e}"))
        .ok()?;
    if adaptive_qp {
        encoder.enable_adaptive_qp();
    }
    Some(encoder)
}

/// `set_frame_rate_async` bounded by `SET_FPS_TIMEOUT`: on a stopped SCStream (CG fallback)
/// `update_configuration` may never call back; the blocking-pool thread stays stuck, the
/// display loop must not. The capturer bounds the SCK call itself as well — this outer
/// timeout is a belt-and-braces guard that also covers the blocking-pool hop.
async fn set_fps_with_timeout(capturer: &mut DesktopCapturer, fps: u32) -> Result<()> {
    match tokio::time::timeout(SET_FPS_TIMEOUT, capturer.set_frame_rate_async(fps)).await {
        Ok(r) => r,
        Err(_) => anyhow::bail!("SCStream frame rate update timed out after {:?}", SET_FPS_TIMEOUT),
    }
}

/// Cached frame data for idle IDR re-encoding (also the owned encoder input for the blocking pool).
enum CachedFrame {
    Bgra { data: Bytes, width: u32, height: u32, stride: usize },
    PixelBuffer(SafePixelBuffer, u32, u32), // buffer, width, height
}

impl CachedFrame {
    fn from_frame(frame: &CapturedFrame) -> Self {
        match &frame.data {
            FrameData::PixelBuffer(buf) => CachedFrame::PixelBuffer(buf.clone_ref(), frame.width, frame.height),
            FrameData::Raw(bgra) => CachedFrame::Bgra {
                data: bgra.clone(), width: frame.width, height: frame.height, stride: frame.stride,
            },
        }
    }

    /// Cheap owned copy: Bytes is refcounted, PixelBuffer gets its own retain.
    fn clone_ref(&self) -> Self {
        match self {
            CachedFrame::Bgra { data, width, height, stride } => {
                CachedFrame::Bgra { data: data.clone(), width: *width, height: *height, stride: *stride }
            }
            CachedFrame::PixelBuffer(buf, w, h) => CachedFrame::PixelBuffer(buf.clone_ref(), *w, *h),
        }
    }

    /// AVC420 encode of this frame (synchronous; zero-copy for PixelBuffer).
    fn encode(&self, enc: &mut dyn VideoEncoder, force_keyframe: bool) -> Result<macrdp_encode::EncodedFrame> {
        if force_keyframe {
            enc.force_keyframe();
        }
        match self {
            CachedFrame::Bgra { data, width, height, stride } => enc.encode_bgra(data, *width, *height, *stride),
            CachedFrame::PixelBuffer(buf, ..) => enc.encode_pixel_buffer(buf.as_ptr(), false),
        }
    }
}

/// IDR keepalive interval during idle scenes. GFX frame ACKs already guarantee delivery;
/// this is only a rare recovery backstop after a long static period.
const IDLE_IDR_INTERVAL: Duration = Duration::from_secs(120);
/// Upper cap for exponential backoff on failed unsent-cache flushes.
const FLUSH_BACKOFF_CAP: Duration = Duration::from_secs(10);
/// Minimum interval between SCStream rebuild attempts while on the CoreGraphics fallback
/// (each attempt runs SCShareableContent::get, which is expensive and fails for the whole
/// lock-screen period).
const SCK_RETRY_INTERVAL: Duration = Duration::from_secs(1);

struct PendingFrame {
    capture_ms: u64,
    started: Instant,
    output: tokio::sync::oneshot::Receiver<(macrdp_encode::EncodedFrame, Instant)>,
    forced: bool,
    width: u16,
    height: u16,
}

struct MacDisplayUpdates {
    // NV12 only. The oldest callback is always consumed first, even when the
    // second frame finishes while the previous write is backpressured.
    pending: VecDeque<PendingFrame>,
    last_completed: Option<Instant>,
    // An idle event or end-of-stream observed while draining the last NV12 frame.
    deferred_capture: Option<Option<macrdp_capture::CaptureEvent>>,
    capturer: DesktopCapturer,
    coord_mapper: MouseCoordMapper,
    /// Client-side cursor: pointer PDU on shape change (None = cursor is in the video frame).
    cursor: Option<CursorWatcher>,
    capture_config: CaptureConfig,
    encoder: Option<Box<dyn VideoEncoder>>,
    /// Parameters the encoder was built with — used to rebuild it after a panic/cancel.
    enc_params: EncoderConfig,
    gfx_state: Arc<Mutex<GfxState>>,
    mode_444: bool,
    display_frame_count: u64,
    /// Consecutive idle events from SCK (desktop unchanged).
    idle_frame_count: u32,
    /// When the last IDR keyframe was sent (natural or keepalive).
    last_idr_time: Instant,
    /// Cached last frame for idle IDR re-encoding.
    last_frame_cache: Option<CachedFrame>,
    /// Adaptive bitrate/fps controller.
    bitrate_ctrl: BitrateController,
    /// Last fps value applied to the capturer (to avoid redundant updates).
    last_applied_fps: u32,
    /// Shared performance statistics collector (None = disabled)
    perf_stats: Option<SharedPerfStats>,
    /// When this update stream was created (GFX negotiation grace period).
    session_start: Instant,
    /// Latched once GFX failed to negotiate within GFX_NEGOTIATE_TIMEOUT — legacy bitmap
    /// updates for the rest of this stream (never mix bitmap and GFX in one session).
    bitmap_fallback: bool,
    /// Next encoded frame must be a keyframe (first frame / idle recovery) — never skipped.
    keyframe_requested: bool,
    refresh_rect: tokio::sync::watch::Receiver<()>,
    /// Consecutive frames skipped because of ACK backlog.
    ack_skip_streak: u32,
    /// When the last whole-frame uncompressed update was sent (no-AVC420 client throttle).
    last_full_uncompressed: Option<Instant>,
    /// When SCStream was last (unsuccessfully) rebuilt on the CoreGraphics fallback path.
    last_sck_retry: Option<Instant>,
    /// Audio sender slot, re-read on every capturer rebuild so audio survives SCStream restarts.
    shared_audio_tx: Option<SharedAudioTx>,
    stop_requested: Arc<tokio::sync::Notify>,
    /// Mirror of `GfxState::output_suppressed` as last seen by this stream (edge detection).
    suppressed: bool,
    /// `GfxState::suppress_notify`: wakes the suppressed wait as soon as the client allows
    /// output again (a static desktop may not produce any capture event to piggyback on).
    suppress_notify: Arc<tokio::sync::Notify>,
    /// `last_frame_cache` holds a frame the client never received (ACK backlog / throttle /
    /// GFX still negotiating). Flushed by `flush_unsent_cache` once the
    /// desktop is idle or the wait times out — SCK never resends an unchanged frame.
    cache_unsent: bool,
    /// Consecutive `Err` results from the encoder; `ENCODE_FAIL_REBUILD` of them rebuild it.
    encode_fail_streak: u32,
    /// Bitrate last applied to the encoder, so identical values do not hit `set_bitrate`.
    last_set_bitrate: u32,
    /// The capture pixel format may no longer match the consumer (late GFX switch: bitmap
    /// fallback forced BGRA, the encoder may take NV12 again). Reconciled by `encode_and_send`.
    capture_format_dirty: bool,
    /// Consecutive `flush_unsent_cache` replays that were dropped/skipped again (VT rate limit
    /// refusing a 4K IDR): the next flush waits `flush_backoff(streak)` instead of 100 ms.
    flush_fail_streak: u32,
    /// Earliest time for the next flush replay (see `flush_fail_streak`).
    next_flush_at: Instant,
    display_target: tokio::sync::watch::Receiver<DisplayTarget>,
    display_state: Arc<RwLock<crate::callbacks::DisplayState>>,
    last_topology_check: Instant,
    requested_target: DisplayTarget,
    privacy_screen: Arc<crate::privacy::PrivacyScreen>,
}

/// How long to wait for the client to open and negotiate the GFX channel before falling
/// back to legacy bitmap updates (clients without GFX support would otherwise see black).
const GFX_NEGOTIATE_TIMEOUT: Duration = Duration::from_secs(3);
/// Skip encoding when more than this many GFX frames await client ACK. RTT-adaptive: with a
/// fixed 3 the frame rate is capped at 3/RTT (≈ 30 fps at 100 ms), so allow about one RTT
/// worth of frames plus bounded repair time, using baseline RTT. Unknown RTT → 3.
fn max_pending_acks(rtt_ms: f64, fps: u32) -> u32 {
    if rtt_ms <= 0.0 {
        return 3;
    }
    let frame_interval_ms = 1000.0 / fps.max(1) as f64;
    ((rtt_ms / frame_interval_ms).ceil() as u32 + 1).clamp(3, 8)
}
/// Upper bound on consecutive ACK-backlog skips, so a client that suspends frame
/// acknowledgements (SUSPEND_FRAME_ACKNOWLEDGEMENT) cannot stall the stream.
const MAX_ACK_SKIP_STREAK: u32 = 10;
/// Retry interval for flushing an unsent cached frame while SCK delivers no event
/// (GFX negotiating, uncompressed throttle).
const CACHE_FLUSH_RETRY: Duration = Duration::from_millis(100);
/// Flush retry delay after `streak` failed replays: `CACHE_FLUSH_RETRY · 2^streak`, capped at
/// `FLUSH_BACKOFF_CAP` (a flush that keeps being dropped must not re-encode 4K every 100 ms).
fn flush_backoff(streak: u32) -> Duration {
    CACHE_FLUSH_RETRY.saturating_mul(1u32 << streak.min(16)).min(FLUSH_BACKOFF_CAP)
}
/// Consecutive encoder `Err`s after which the encoder is rebuilt.
const ENCODE_FAIL_REBUILD: u32 = 3;
/// Upper bound for one `SCStream::update_configuration` call (unbounded condvar wait inside
/// SCK; a stopped stream may never invoke the completion handler).
const SET_FPS_TIMEOUT: Duration = Duration::from_secs(2);
/// Minimum interval between whole-frame uncompressed updates (clients without AVC420).
/// ponytail: hard 10 fps cap — a 1080p raw frame is ~8 MB, so this bounds the no-AVC path at
/// ~80 MB/s. Upgrade path: RemoteFX / Planar codec instead of raw BGRA.
const FULL_UNCOMPRESSED_MIN_INTERVAL: Duration = Duration::from_millis(100);

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for MacDisplayUpdates {
    async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
        // Drain stale frames — always use the latest available frame.
        // If SCK capturer stops (e.g. screen locked), fall back to CGDisplayCreateImage
        // which works at the display level (including lock screen).
        // Never returns `Ok(None)` — the server treats that as disconnect; a skipped frame
        // (`encode_and_send` → `None`) just loops for the next one.
        loop {
            let excluded = self.privacy_screen.refresh().await?;
            if excluded != self.capturer.excluded_window_ids() {
                let capturer = self.new_capturer(self.capturer.layout.target.clone()).await?;
                self.replace_capturer(capturer);
            }
            self.refresh_displays().await;
            // A frame reached the client (live / idle IDR / flush) — the encoder is passing
            // frames again, so the flush backoff starts over for the next unsent frame.
            if self.flush_fail_streak > 0 && !self.cache_unsent && self.pending.is_empty() {
                self.flush_fail_streak = 0;
                self.next_flush_at = Instant::now();
            }
            // Suppress Output edge detection (SCK delivers Idle events even when the desktop is
            // static, so this runs at least once per capture interval — ≤ 1 s while suppressed).
            self.sync_suppressed().await;
            self.switch_to_gfx_if_negotiated();
            let target = self.gfx_state.lock().unwrap().target_bitrate;
            if let Some(bps) = target.filter(|&bps| bps != self.enc_params.bitrate) {
                self.enc_params.bitrate = bps;
                self.bitrate_ctrl.set_target_bitrate(bps);
                {
                    let mut gfx = self.gfx_state.lock().unwrap();
                    gfx.take_transport_sample();
                    gfx.bandwidth = Some(self.bitrate_ctrl.bandwidth_report());
                }
                self.set_encoder_bitrate(bps);
            }
            let repaint = !self.suppressed && self.refresh_rect.has_changed().unwrap_or(false);
            if repaint && self.pending.is_empty() {
                self.refresh_rect.borrow_and_update();
                if let Some(update) = self.repaint_cached_frame().await? {
                    return Ok(Some(update));
                }
            }
            // Calculate timeout for idle IDR keepalive.
            // If we have a cached frame and are in idle state, wait at most until
            // the next IDR keepalive is due instead of blocking forever.
            let idle_deadline = if self.idle_frame_count > 0 && self.last_frame_cache.is_some()
                && !self.suppressed && self.pending.is_empty()
            {
                let elapsed = self.last_idr_time.elapsed();
                if elapsed >= IDLE_IDR_INTERVAL {
                    // IDR keepalive is overdue — send it immediately
                    if let Some(update) = self.send_idle_idr(true).await? {
                        return Ok(Some(update));
                    }
                    // Nothing to send (no encoder / GFX not AVC-capable): re-arm so we
                    // retry on the next interval instead of blocking forever.
                    self.last_idr_time = Instant::now();
                    Some(IDLE_IDR_INTERVAL)
                } else {
                    Some(IDLE_IDR_INTERVAL - elapsed)
                }
            } else {
                None
            };
            // An unsent cached frame must go out even if SCK stays silent: poll the flush (not
            // before `next_flush_at`; never faster than CACHE_FLUSH_RETRY when the flush is
            // deferred for another reason, e.g. ACK backlog).
            let idle_deadline = if self.cache_unsent && !self.suppressed {
                let flush_in = self.next_flush_at.saturating_duration_since(Instant::now()).max(CACHE_FLUSH_RETRY);
                Some(idle_deadline.map_or(flush_in, |d| d.min(flush_in)))
            } else {
                idle_deadline
            };
            // Wake even on a static desktop so plug/unplug and selection changes apply.
            let topology_in = Duration::from_secs(1).saturating_sub(self.last_topology_check.elapsed());
            let timeout = idle_deadline.map_or(topology_in, |d| d.min(topology_in));
            // Cursor shape changes preempt frame waiting (mpsc recv on both sides is cancel-safe).
            let (cur, cap) = (&mut self.cursor, &mut self.capturer);
            let cursor_changed = async {
                match cur {
                    Some(c) => c.changed().await,
                    None => std::future::pending().await,
                }
            };
            let drain = self.pending.len() >= 2 || self.pending.front().is_some_and(|p|
                p.forced || repaint || self.cache_unsent || self.deferred_capture.is_some());
            let completion = async {
                let Some(frame) = self.pending.front_mut() else {
                    return std::future::pending().await;
                };
                let deadline = frame.started + Duration::from_millis(32);
                tokio::time::timeout_at(deadline.into(), &mut frame.output).await
            };
            let capture = async {
                if let Some(event) = self.deferred_capture.take() {
                    Ok(event)
                } else {
                    tokio::time::timeout(timeout, cap.next_frame()).await
                }
            };
            let event = tokio::select! {
                biased;
                _ = self.privacy_screen.changed.notified() => continue,
                _ = self.display_target.changed() => { self.display_target.mark_changed(); continue; },
                _ = self.suppress_notify.notified() => continue,
                _ = self.refresh_rect.changed(), if !self.suppressed && !repaint => {
                    // Recheck the privacy exclusions and capture target before using cached pixels.
                    self.refresh_rect.mark_changed();
                    continue;
                }
                p = cursor_changed => match p {
                    Some(ptr) => return Ok(Some(DisplayUpdate::RGBAPointer(ptr))),
                    None => { self.cursor = None; continue; }
                },
                result = completion => {
                    let mut frame = self.pending.pop_front().unwrap();
                    let output = match result {
                        Ok(output) => output.ok(),
                        Err(_) => {
                            // Keep slow hardware flushes off the RDP I/O thread.
                            let _ = self.with_encoder_blocking(|enc| { enc.complete_pending(); Ok(()) }).await;
                            tokio::time::timeout(Duration::from_millis(50), &mut frame.output)
                                .await.ok().and_then(Result::ok)
                        }
                    };
                    let Some((encoded, finished)) = output else {
                        self.pending.clear();
                        self.cache_unsent = self.last_frame_cache.is_some();
                        self.rebuild_encoder(false).await;
                        continue;
                    };
                    let dropped = encoded.data.is_empty();
                    if let Some(enc) = self.encoder.as_mut() {
                        enc.pixel_buffer_completed(dropped);
                    }
                    // Latency is measured to the callback, not to the next poll.
                    // Only non-overlapping hardware time counts against FPS.
                    let start = self.last_completed.unwrap_or(frame.started).max(frame.started);
                    let service_ms = finished.saturating_duration_since(start).as_secs_f64() * 1000.0;
                    self.last_completed = Some(finished);
                    if dropped {
                        self.keyframe_requested |= frame.forced;
                        self.cache_unsent |= self.pending.is_empty();
                        if !frame.forced {
                            self.bitrate_ctrl.record_frame(FrameStats {
                                encode_ms: service_ms, frame_bytes: 0, is_keyframe: false,
                            });
                            self.apply_adaptive_decision().await;
                        }
                        continue;
                    }
                    let latency_ms = finished.duration_since(frame.started).as_secs_f64() * 1000.0;
                    return Ok(Some(self.avc420_update(encoded, frame.width, frame.height, frame.capture_ms, latency_ms, service_ms).await));
                }
                r = capture, if !drain => match r {
                    Ok(event) if !self.pending.is_empty() && !matches!(event,
                        Some(macrdp_capture::CaptureEvent::Frame(CapturedFrame { data: FrameData::PixelBuffer(_), .. }))) => {
                        // Finish the last P-frame before idle refinement or CG fallback.
                        self.deferred_capture = Some(event);
                        continue;
                    }
                    Ok(Some(e)) => e,
                    Ok(None) => {
                        if let Some(update) = self.cg_fallback_update().await? {
                            return Ok(Some(update));
                        }
                        continue;
                    }
                    Err(_) if !self.pending.is_empty() => continue,
                    Err(_) => {
                        if self.cache_unsent {
                            if let Some(update) = self.flush_unsent_cache().await? {
                                return Ok(Some(update));
                            }
                        } else if self.last_idr_time.elapsed() >= IDLE_IDR_INTERVAL {
                            if let Some(update) = self.send_idle_idr(true).await? {
                                return Ok(Some(update));
                            }
                        }
                        continue;
                    }
                },
            };

            // Handle idle events (desktop unchanged)
            let frame = match event {
                macrdp_capture::CaptureEvent::Frame(f) => {
                    // Desktop became active — reset idle counter
                    if self.idle_frame_count > 0 {
                        // No forced IDR here: TCP is reliable and the reference chain is intact;
                        // an IDR after every typing pause is 5-20× a P-frame (latency spike, high QP).
                        tracing::debug!(target: "macrdp_perf", idle_frames = self.idle_frame_count,
                            bps = self.last_set_bitrate, fps = self.last_applied_fps,
                            "Desktop active again — restoring bitrate/fps");

                        // Discard the partial interval covering the idle gap.
                        self.gfx_state.lock().unwrap().take_transport_sample();
                        self.bitrate_ctrl.on_idle_recovery();
                        let bps = self.bitrate_ctrl.current_bitrate();
                        self.set_encoder_bitrate(bps);
                        let target_fps = self.bitrate_ctrl.target_fps();
                        if self.last_applied_fps != target_fps {
                            // While suppressed the capturer stays at 1 fps; the restore edge
                            // in `sync_suppressed` applies `last_applied_fps`.
                            if self.suppressed || set_fps_with_timeout(&mut self.capturer, target_fps).await.is_ok() {
                                if let Some(enc) = &mut self.encoder { enc.set_frame_rate(target_fps); }
                                self.last_applied_fps = target_fps;
                                self.gfx_state.lock().unwrap().set_video_rate(bps, target_fps);
                            }
                        }
                    }
                    self.idle_frame_count = 0;
                    f
                }
                macrdp_capture::CaptureEvent::Idle => {
                    self.idle_frame_count += 1;
                    // Desktop idle: a skipped frame was the last of the burst — send it now.
                    if self.cache_unsent {
                        if let Some(update) = self.flush_unsent_cache().await? {
                            return Ok(Some(update));
                        }
                    // First idle after activity: SCK only delivers frames on change, so the last
                    // frame of a scroll/typing burst (high QP under low-latency RC) would stay
                    // blurry forever. Re-encode it once as a P-frame so the encoder refines it.
                    // Not while a keyframe is pending (stale surface) or in AVC444 (the single
                    // VT session alternates main/aux; a 420 P-frame would reference the aux view).
                    } else if self.idle_frame_count == 1 && !self.keyframe_requested && !self.mode_444 {
                        if let Some(update) = self.send_idle_idr(false).await? {
                            return Ok(Some(update));
                        }
                    }
                    continue;
                }
            };

            // Drain anything already buffered and keep only the newest frame — queued
            // frames add latency, but the newest one must never be dropped.
            let mut frame = frame;
            // Composite capture already drains all source slots once. Re-composing
            // in this loop could starve sending when a large canvas takes longer
            // to copy than the next screen frame takes to arrive.
            while !self.capturer.is_composite() {
                let Some(macrdp_capture::CaptureEvent::Frame(mut newer)) = self.capturer.try_next_frame() else { break };
                // The older frame is never sent, so its dirty rects must survive into the newer
                // one (empty = whole frame, which already covers everything).
                if frame.dirty_rects.is_empty() || newer.dirty_rects.is_empty() {
                    newer.dirty_rects.clear();
                } else {
                    newer.dirty_rects.append(&mut frame.dirty_rects);
                    // Same policy as the capture slot: dedup, >16 rects → one bounding box.
                    macrdp_capture::compact_dirty_rects(&mut newer.dirty_rects);
                }
                frame = newer;
            }
            self.coord_mapper.update_displays(self.capturer.geometry());
            if let Some(cursor) = &self.cursor { cursor.set_scale(self.coord_mapper.scale()); }
            if let Some(update) = self.encode_and_send(frame).await? {
                return Ok(Some(update));
            }
        }
    }
}

impl MacDisplayUpdates {
    fn replace_capturer(&mut self, capturer: DesktopCapturer) {
        *self.display_state.write().unwrap() = crate::callbacks::DisplayState {
            target: capturer.layout.target.clone(), applied_target: Some(capturer.layout.target.clone()),
            displays: capturer.layout.available.clone(), error: None,
        };
        self.capture_config.pixel_format = capturer.pixel_format();
        self.capturer = capturer;
        self.pending.clear();
        self.deferred_capture = None;
        self.last_frame_cache = None;
        self.cache_unsent = false;
        self.idle_frame_count = 0;
        self.keyframe_requested = true;
        self.capture_format_dirty = true;
    }

    async fn refresh_displays(&mut self) {
        let selection_changed = self.display_target.has_changed().unwrap_or(false);
        let requested = self.display_target.borrow_and_update().clone();
        let selection_changed = selection_changed || requested != self.requested_target;
        let topology_changed = if self.last_topology_check.elapsed() >= Duration::from_secs(1) {
            self.last_topology_check = Instant::now();
            macrdp_capture::list_displays().is_ok_and(|d| d != self.capturer.layout.available)
        } else { false };
        if !selection_changed && !topology_changed { return; }
        self.requested_target = requested;
        match self.new_capturer(self.requested_target.clone()).await {
            Ok(capturer) => {
                self.replace_capturer(capturer);
                tracing::info!(?self.requested_target, "Remote display selection applied");
            }
            Err(error) => {
                self.display_state.write().unwrap().error = Some(format!("Switch display: {error:#}"));
                tracing::warn!(%error, "Could not switch display; keeping the current capture");
            }
        }
    }

    /// Mirror `GfxState::output_suppressed` and act on the edges: suppressed → capture at
    /// 1 fps and stop encoding (frames are still cached); restored → previous fps and an
    /// immediate repaint from the cache or a keyframe on the next captured frame.
    async fn sync_suppressed(&mut self) {
        let suppressed = self.gfx_state.lock().unwrap().output_suppressed;
        if suppressed == self.suppressed {
            return;
        }
        self.suppressed = suppressed;
        if suppressed {
            self.pending.clear();
            self.deferred_capture = None;
            self.keyframe_requested = true;
            tracing::info!("Client suppressed output — encoding paused, capture at 1 fps");
            if let Err(e) = set_fps_with_timeout(&mut self.capturer, 1).await {
                tracing::warn!("Failed to lower frame rate for suppressed output: {e}");
            }
        } else {
            tracing::info!(fps = self.last_applied_fps, "Client restored output — resuming with keyframe");
            if let Err(e) = set_fps_with_timeout(&mut self.capturer, self.last_applied_fps).await {
                tracing::warn!("Failed to restore frame rate after suppressed output: {e}");
            }
        }
    }

    /// New SCStream with the current config and the *current* audio sender (the slot is
    /// replaced per connection by AudioFactory; passing `None` would silence audio after a
    /// rebuild).
    /// The new stream starts at `capture_config.frame_rate`; re-apply the live rate
    /// (1 fps while suppressed, else the adaptive `last_applied_fps`).
    async fn new_capturer(&mut self, target: DisplayTarget) -> Result<DesktopCapturer> {
        let audio_tx = self.shared_audio_tx.as_ref().and_then(|shared| shared.lock().unwrap().clone());
        let mut capturer = DesktopCapturer::with_window_source(
            self.capture_config.clone(), &target, audio_tx, Arc::clone(&self.stop_requested), false,
            || self.privacy_screen.refresh(),
        ).await.map_err(|error| {
            if self.privacy_screen.state().active { self.privacy_screen.failed(&error); }
            error
        })?;
        let fps = if self.suppressed { 1 } else { self.last_applied_fps };
        if fps != self.capture_config.frame_rate {
            if let Err(e) = set_fps_with_timeout(&mut capturer, fps).await {
                tracing::warn!(fps, "Failed to re-apply frame rate on rebuilt capturer: {e}");
            }
        }
        Ok(capturer)
    }

    /// Late GFX negotiation: the DVC side still completes caps exchange after our bitmap
    /// fallback latched, and a client in GFX mode ignores legacy bitmaps (frozen screen).
    /// Switch over with a keyframe; on a static desktop the cached frame is the only
    /// source for it, so mark it unsent and let `flush_unsent_cache` repaint.
    fn switch_to_gfx_if_negotiated(&mut self) {
        if !self.bitmap_fallback || !self.gfx_state.lock().unwrap().is_ready() {
            return;
        }
        tracing::info!("GFX channel negotiated after bitmap fallback — switching to GFX");
        self.bitmap_fallback = false;
        self.keyframe_requested = true;
        self.display_frame_count = 0;
        if let Some(enc) = &mut self.encoder {
            enc.force_keyframe();
        }
        self.cache_unsent = self.last_frame_cache.is_some();
        // The bitmap fallback forced BGRA capture; a VT encoder wants NV12 zero-copy back.
        self.capture_format_dirty = true;
    }

    /// Send the cached frame the client never received (see `cache_unsent`) by replaying it
    /// through `encode_and_send` (whole frame: H.264 main+aux / AVC420 / uncompressed / bitmap
    /// fallback, exactly as a live frame would go). `None` = not possible yet; retried on the
    /// next idle event / `CACHE_FLUSH_RETRY`.
    async fn flush_unsent_cache(&mut self) -> Result<Option<DisplayUpdate>> {
        if !self.cache_unsent || self.suppressed || self.bitmap_fallback || Instant::now() < self.next_flush_at {
            return Ok(None);
        }
        let (ready, avc, ack_backlog) = {
            let gs = self.gfx_state.lock().unwrap();
            (gs.is_ready(), gs.avc420_supported(), gs.frame_backlogged(max_pending_acks(gs.ack_budget_ms(), self.last_applied_fps)))
        };
        // GFX still negotiating: `encode_and_send` would only re-cache the frame. After the
        // timeout it latches the bitmap fallback (and BGRA capture) and paints the frame, so a
        // static desktop does not stay black.
        if !ready && self.encoder.is_some() && self.session_start.elapsed() < GFX_NEGOTIATE_TIMEOUT {
            return Ok(None);
        }
        // ACK backlog: `encode_and_send` would skip anyway — do not burn the skip streak on the
        // 100 ms retry; the next ACK (or an exhausted streak) lets the flush through. Only on
        // the H.264 path (same condition as `use_h264`): uncompressed frames are not ACK-gated.
        if ready && avc && self.encoder.is_some() && ack_backlog && !self.keyframe_requested && self.ack_skip_streak < MAX_ACK_SKIP_STREAK {
            return Ok(None);
        }
        let Some(frame) = self.cached_frame() else { return Ok(None) };
        let update = self.encode_and_send(frame).await?;
        if self.cache_unsent || !self.pending.is_empty() {
            // Arm the retry for a skipped or still pending replay. A successful
            // hardware completion clears it at the start of the next iteration.
            self.flush_fail_streak = self.flush_fail_streak.saturating_add(1);
            self.next_flush_at = Instant::now() + flush_backoff(self.flush_fail_streak);
        }
        Ok(update)
    }

    /// The cached frame as a whole-frame `CapturedFrame` (no dirty rects = everything changed).
    fn cached_frame(&self) -> Option<CapturedFrame> {
        let (data, width, height, stride) = match self.last_frame_cache.as_ref()? {
            CachedFrame::Bgra { data, width, height, stride } => (FrameData::Raw(data.clone()), *width, *height, *stride),
            CachedFrame::PixelBuffer(buf, w, h) => (FrameData::PixelBuffer(buf.clone_ref()), *w, *h, 0),
        };
        Some(CapturedFrame { width, height, data, stride, timestamp_us: 0, dirty_rects: Vec::new() })
    }

    /// `set_bitrate` only when the value changed (VT/OpenH264 property writes are not free).
    fn set_encoder_bitrate(&mut self, bps: u32) {
        if bps == self.last_set_bitrate {
            return;
        }
        if let Some(enc) = &mut self.encoder {
            self.gfx_state.lock().unwrap().set_video_rate(bps, self.bitrate_ctrl.current_fps());
            enc.set_bitrate(bps);
            self.last_set_bitrate = bps;
        }
    }

    /// SCStream stopped (lock screen?) — serve one CoreGraphics frame, retrying the SCStream
    /// rebuild at most every `SCK_RETRY_INTERVAL`. Returns `None` once SCK has recovered or
    /// the CG frame produced no output (caller loops), `Some(update)` for a CG frame.
    async fn cg_fallback_update(&mut self) -> Result<Option<DisplayUpdate>> {
        self.idle_frame_count = 0;
        loop {
            // CoreGraphics cannot exclude individual windows. Never send the local
            // cover or silently remove privacy when ScreenCaptureKit stops.
            if self.privacy_screen.state().enabled {
                let error = anyhow::anyhow!("ScreenCaptureKit stopped while privacy screen was enabled");
                self.privacy_screen.failed(&error);
                return Err(error);
            }
            if self.last_sck_retry.is_none_or(|t| t.elapsed() >= SCK_RETRY_INTERVAL) {
                tracing::warn!("SCStream stopped — switching to CoreGraphics fallback (lock screen?)");
                self.last_sck_retry = Some(Instant::now());
                if let Ok(new_capturer) = self.new_capturer(self.capturer.layout.target.clone()).await {
                    tracing::info!("SCStream recovered — switching back from CoreGraphics");
                    self.replace_capturer(new_capturer);
                    self.last_sck_retry = None;
                    return Ok(None);
                }
            }
            // Throttle to the configured fps on both the success and the failure path.
            tokio::time::sleep(Duration::from_micros(1_000_000 / self.capture_config.frame_rate.max(1) as u64)).await;
            self.refresh_displays().await;
            if self.privacy_screen.state().enabled { continue; }
            if let Some(cg_frame) = self.capturer.capture_fallback() {
                self.coord_mapper.update_displays(self.capturer.geometry());
                if let Some(cursor) = &self.cursor { cursor.set_scale(self.coord_mapper.scale()); }
                return self.encode_and_send(cg_frame).await;
            }
        }
    }

    /// Run a blocking encoder call on the blocking pool so the single-threaded server
    /// runtime keeps handling input/ACKs. The encoder is *always* restored afterwards: on a
    /// panic inside `f` or a cancelled task it is rebuilt from `enc_params` (and the next
    /// frame is forced to a keyframe) instead of being lost for the rest of the session.
    async fn with_encoder_blocking<T: Send + 'static>(
        &mut self,
        f: impl FnOnce(&mut dyn VideoEncoder) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let Some(mut enc) = self.encoder.take() else { anyhow::bail!("no encoder") };
        let joined = tokio::task::spawn_blocking(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(enc.as_mut())));
            (enc, r)
        })
        .await;
        let err = match joined {
            Ok((enc, Ok(r))) => {
                self.encoder = Some(enc);
                match &r {
                    Ok(_) => self.encode_fail_streak = 0,
                    Err(_) => {
                        self.encode_fail_streak += 1;
                        if self.encode_fail_streak >= ENCODE_FAIL_REBUILD {
                            tracing::error!(streak = self.encode_fail_streak, "encoder keeps failing — rebuilding H.264 encoder");
                            self.encode_fail_streak = 0;
                            self.rebuild_encoder(true).await;
                        }
                    }
                }
                return r;
            }
            Ok((_, Err(_))) => anyhow::anyhow!("encoder panicked"),
            Err(join) => anyhow::anyhow!("encoder task cancelled: {join}"),
        };
        tracing::error!("{err} — rebuilding H.264 encoder");
        self.rebuild_encoder(false).await;
        Err(err)
    }

    /// Rebuild the encoder from `enc_params`. If the rebuilt encoder accepts a different capture
    /// pixel format (VT→OpenH264 fallback: NV12 `PixelBuffer` frames would be dropped forever on
    /// the synchronous path), switch `capture_config.pixel_format` and rebuild the capturer too;
    /// if that fails, close the old stream so the CG fallback loop retries with the new config.
    /// `keep_old_on_failure`: the old encoder is still usable (it only returned `Err`s) — keep
    /// it rather than losing H.264 for the rest of the session when `create_encoder` fails.
    async fn rebuild_encoder(&mut self, keep_old_on_failure: bool) {
        let adaptive_qp = self.gfx_state.lock().unwrap().max_qp.is_none();
        match build_encoder(self.enc_params, adaptive_qp) {
            None if keep_old_on_failure && self.encoder.is_some() => {
                tracing::warn!("encoder rebuild failed — keeping the current encoder");
                return;
            }
            enc => self.encoder = enc,
        }
        self.pending.clear();
        self.keyframe_requested = true;
        self.last_set_bitrate = self.enc_params.bitrate;
        self.set_encoder_bitrate(self.bitrate_ctrl.current_bitrate());
        if let Some(enc) = &mut self.encoder { enc.set_frame_rate(self.last_applied_fps); }

        let zero_copy = self.wants_nv12();
        self.ensure_capture_format(zero_copy).await;
    }

    /// NV12 zero-copy capture is only for an encoder that takes pixel buffers (VT) in AVC420,
    /// and only when the client takes AVC420 at all (a GFX client without it needs BGRA for the
    /// uncompressed path — switching to NV12 first would rebuild the capturer twice).
    fn wants_nv12(&self) -> bool {
        self.encoder.as_ref().is_some_and(|e| e.supports_pixel_buffer())
            && !self.capturer.is_composite()
            && !self.mode_444
            && self.gfx_state.lock().unwrap().avc420_supported()
    }

    /// Switch capture between NV12 zero-copy and BGRA (also for clients that take no H.264 at
    /// all: the uncompressed / bitmap paths need BGRA, NV12 frames would be dropped forever).
    /// An NV12 cache is useless to those consumers and to OpenH264, so it is cleared.
    async fn ensure_capture_format(&mut self, want_nv12: bool) {
        let want = if want_nv12 {
            CapturePixelFormat::nv12(macrdp_encode::LIMITED_RANGE)
        } else {
            CapturePixelFormat::Bgra
        };
        if want == self.capture_config.pixel_format {
            return;
        }
        tracing::warn!(
            from = ?self.capture_config.pixel_format, to = ?want,
            "capture pixel format no longer matches the consumer — rebuilding capturer"
        );
        self.capture_config.pixel_format = want;
        if matches!(self.last_frame_cache, Some(CachedFrame::PixelBuffer(..))) {
            self.last_frame_cache = None;
            self.cache_unsent = false;
        }
        match self.new_capturer(self.capturer.layout.target.clone()).await {
            Ok(c) => self.replace_capturer(c),
            Err(e) => {
                tracing::error!("capturer rebuild failed ({e:#}) — closing stream, CG fallback will retry");
                self.capturer.close();
            }
        }
    }

    /// Size of the cached last frame.
    fn cached_frame_size(&self) -> (u16, u16) {
        match &self.last_frame_cache {
            Some(CachedFrame::Bgra { width, height, .. }) => (*width as u16, *height as u16),
            Some(CachedFrame::PixelBuffer(_, w, h)) => (*w as u16, *h as u16),
            None => (self.capture_config.width as u16, self.capture_config.height as u16),
        }
    }

    /// A full repaint covers every requested rectangle and restores both AVC444 views.
    async fn repaint_cached_frame(&mut self) -> Result<Option<DisplayUpdate>> {
        self.keyframe_requested = true;
        let Some(frame) = self.cached_frame() else { return Ok(None) };
        self.encode_and_send(frame).await
    }

    /// Re-encode the cached last frame: as an IDR keyframe (`force_kf`, idle keepalive)
    /// or as a refinement P-frame (first idle after activity). The cache itself is unchanged.
    /// Returns `None` if no cached frame or the client cannot take H.264 over GFX.
    async fn send_idle_idr(&mut self, force_kf: bool) -> Result<Option<DisplayUpdate>> {
        // `bitmap_fallback` covers the window where GFX negotiated late but the stream has not
        // yet switched over (next live frame does) — a refinement P-frame there has no IDR to reference.
        if self.suppressed || self.bitmap_fallback || self.encoder.is_none()
            || !self.gfx_state.lock().unwrap().avc420_supported() {
            return Ok(None);
        }
        if force_kf {
            return self.repaint_cached_frame().await;
        }
        let Some(cache) = self.last_frame_cache.as_ref() else { return Ok(None) };
        let (vis_w, vis_h) = self.cached_frame_size();
        // Owned copy for the blocking pool: Bytes is refcounted, PixelBuffer gets its own retain.
        let input = cache.clone_ref();

        let t0 = Instant::now();
        let result = self
            .with_encoder_blocking(move |enc| input.encode(enc, false))
            .await;

        match result {
            Ok(encoded) if !encoded.data.is_empty() => {
                let encode_ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.gfx_state.lock().unwrap().record_encode_duration(encode_ms);
                tracing::debug!(
                    h264_bytes = encoded.data.len(),
                    is_keyframe = encoded.is_keyframe,
                    encode_ms = format!("{:.1}", encode_ms),
                    idle_frames = self.idle_frame_count,
                    "Sent idle refinement frame"
                );
                if encoded.is_keyframe {
                    self.last_idr_time = Instant::now();
                    // This IDR already repaints the whole surface — no second one on the next live frame.
                    self.keyframe_requested = false;
                }
                self.cache_unsent = false;
                Ok(Some(DisplayUpdate::GfxFrame(GfxFrameUpdate {
                    capture_ms: 0,
                    h264_data: encoded.data,
                    width: vis_w,
                    height: vis_h,
                    enc_width: encoded.width as u16,
                    enc_height: encoded.height as u16,
                    is_keyframe: encoded.is_keyframe,
                    avc444: false,
                    h264_aux: None,
                })))
            }
            Ok(_) => {
                macrdp_encode::warn_limited!("Idle refinement returned empty data");
                Ok(None)
            }
            Err(e) => {
                macrdp_encode::warn_limited!("Idle refinement failed: {e}");
                Ok(None)
            }
        }
    }

    async fn avc420_update(
        &mut self, encoded: macrdp_encode::EncodedFrame, width: u16, height: u16,
        capture_ms: u64, latency_ms: f64, service_ms: f64,
    ) -> DisplayUpdate {
        let bytes = encoded.data.len() as u32;
        let is_keyframe = encoded.is_keyframe;
        {
            let mut st = self.gfx_state.lock().unwrap();
            st.record_encode_duration(latency_ms);
            st.last_encode_ms = latency_ms;
        }
        self.bitrate_ctrl.record_frame(FrameStats { encode_ms: service_ms, frame_bytes: bytes, is_keyframe });
        if let Some(ps) = &self.perf_stats {
            ps.lock().unwrap().record_frame(latency_ms, bytes, is_keyframe);
        }
        self.apply_adaptive_decision().await;
        if is_keyframe { self.last_idr_time = Instant::now(); }
        DisplayUpdate::GfxFrame(GfxFrameUpdate {
            capture_ms, h264_data: encoded.data, width, height, enc_width: encoded.width as u16,
            enc_height: encoded.height as u16, is_keyframe, avc444: false, h264_aux: None,
        })
    }

    /// Evaluate the BitrateController window and apply any adaptive bitrate/fps changes.
    async fn apply_adaptive_decision(&mut self) {
        if !self.bitrate_ctrl.should_evaluate() {
            return;
        }

        let (sample, rtt) = {
            let mut gfx = self.gfx_state.lock().unwrap();
            (gfx.take_transport_sample(), gfx.rtt_ewma_ms)
        };
        let udp = sample.udp_bytes.is_some();
        self.bitrate_ctrl.record_transport(sample);
        if rtt > 0.0 {
            self.bitrate_ctrl.update_network_rtt(rtt);
            if let Some(ps) = &self.perf_stats {
                ps.lock().unwrap().record_rtt(rtt);
            }
        }
        let (decision, stalled, pressure) = self.bitrate_ctrl.evaluate_window();
        let report = self.bitrate_ctrl.bandwidth_report();
        {
            let mut gfx = self.gfx_state.lock().unwrap();
            if gfx.udp_graphics() == udp {
                gfx.delivery.record_window(stalled, pressure);
                gfx.bandwidth = Some(report);
            }
        }
        self.set_encoder_bitrate(decision.bitrate_bps);

        if decision.fps != self.last_applied_fps {
            if let Err(e) = set_fps_with_timeout(&mut self.capturer, decision.fps).await {
                tracing::warn!("Failed to update frame rate: {e}");
            } else {
                if let Some(enc) = &mut self.encoder { enc.set_frame_rate(decision.fps); }
                self.last_applied_fps = decision.fps;
                self.gfx_state.lock().unwrap().set_video_rate(decision.bitrate_bps, decision.fps);
                tracing::debug!(
                    target: "macrdp_perf",
                    fps = decision.fps,
                    bitrate_mbps = decision.bitrate_bps as f64 / 1_000_000.0,
                    "Adaptive: fps/bitrate updated"
                );
            }
        }
    }

    /// GFX uncompressed path: send raw BGRA rects instead of H.264 (zero encode latency).
    ///
    /// `full = false`: only when the total dirty area is small (≤ UNCOMPRESSED_MAX_PIXELS).
    /// `full = true` (client negotiated GFX without AVC420): no area cap; the whole frame is
    /// sent when dirty-rect info is unavailable or this is the first frame of the stream.
    /// Returns `None` for PixelBuffer frames, no/too-large dirty rects, extraction failure, or
    /// a throttled whole frame (`full` only — nothing to send this round).
    fn try_uncompressed(&mut self, frame: &CapturedFrame, full: bool) -> Option<DisplayUpdate> {
        let whole = macrdp_capture::Rect { x: 0, y: 0, width: frame.width, height: frame.height };
        let whole_frame = full && (frame.dirty_rects.is_empty() || self.display_frame_count == 0 || self.keyframe_requested);
        if whole_frame {
            if self.last_full_uncompressed.is_some_and(|t| t.elapsed() < FULL_UNCOMPRESSED_MIN_INTERVAL) {
                // Throttled: keep it so `flush_unsent_cache` sends it once the interval passed.
                self.last_frame_cache = Some(CachedFrame::from_frame(frame));
                self.cache_unsent = true;
                return None;
            }
            self.last_full_uncompressed = Some(Instant::now());
            self.keyframe_requested = false;
        }
        let dirty_rects: &[macrdp_capture::Rect] = if whole_frame {
            std::slice::from_ref(&whole)
        } else {
            &frame.dirty_rects
        };
        if dirty_rects.is_empty() {
            return None;
        }
        let total_area: u32 = dirty_rects.iter()
            .map(|r| r.width * r.height)
            .sum();
        if total_area == 0 || (!full && total_area > UNCOMPRESSED_MAX_PIXELS) {
            return None;
        }
        let FrameData::Raw(bgra) = &frame.data else { return None };

        let rects: Vec<UncompressedRect> = dirty_rects.iter()
            .filter(|r| r.width > 0 && r.height > 0)
            .filter_map(|r| {
                // Clamp to frame bounds
                let x = r.x.min(frame.width.saturating_sub(1));
                let y = r.y.min(frame.height.saturating_sub(1));
                let w = r.width.min(frame.width - x);
                let h = r.height.min(frame.height - y);
                if w == 0 || h == 0 { return None; }

                let bpp = 4usize;
                let row_bytes = w as usize * bpp;
                let mut pixels = Vec::with_capacity(h as usize * row_bytes);
                for row in 0..h as usize {
                    let src_y = y as usize + row;
                    let offset = src_y * frame.stride + x as usize * bpp;
                    let end = offset + row_bytes;
                    if end <= bgra.len() {
                        pixels.extend_from_slice(&bgra[offset..end]);
                    }
                }
                Some(UncompressedRect {
                    x: x as u16,
                    y: y as u16,
                    width: w as u16,
                    height: h as u16,
                    pixel_data: Bytes::from(pixels),
                })
            })
            .collect();
        if rects.is_empty() {
            return None;
        }

        self.display_frame_count += 1;
        let total_bytes: usize = rects.iter().map(|r| r.pixel_data.len()).sum();
        {
            let mut st = self.gfx_state.lock().unwrap();
            st.last_encode_ms = 0.0; // zero encode time
        }
        // Keep the idle-IDR cache current so a keepalive IDR re-encodes this content,
        // not the frame from before these dirty rects.
        self.last_frame_cache = Some(CachedFrame::Bgra {
            data: bgra.clone(), width: frame.width, height: frame.height, stride: frame.stride,
        });
        self.cache_unsent = false;
        tracing::debug!(
            display_frame = self.display_frame_count,
            rects = rects.len(),
            total_pixels = total_area,
            total_bytes,
            "Display: sending GFX uncompressed dirty rects"
        );
        Some(DisplayUpdate::GfxUncompressed(GfxUncompressedUpdate {
            capture_ms: frame.timestamp_us / 1000,
            rects,
            width: frame.width as u16,
            height: frame.height as u16,
        }))
    }

    async fn encode_and_send(&mut self, mut frame: CapturedFrame) -> Result<Option<DisplayUpdate>> {
        // A skipped frame's changes are still missing on the client: partial rects from this
        // frame would leave them stale forever, so force a whole-frame update.
        if self.cache_unsent {
            frame.dirty_rects.clear();
        }
        if std::mem::take(&mut self.capture_format_dirty) {
            let zero_copy = self.wants_nv12();
            self.ensure_capture_format(zero_copy).await;
        }
        // Client minimized (Suppress Output): keep the newest frame for the restore IDR, encode nothing.
        if self.suppressed {
            self.last_frame_cache = Some(CachedFrame::from_frame(&frame));
            return Ok(None);
        }
        // AVC444 configured but this client negotiated without it: the 444 encoder session
        // (align16 size, 2× bitrate, BGRA capture + per-frame vImage conversion) buys nothing.
        // Rebuild as AVC420 once per stream — `rebuild_encoder` also switches capture to NV12
        // zero-copy when the new encoder takes pixel buffers. `mode_444` stays false afterwards.
        if self.mode_444 && !self.bitmap_fallback {
            let drop_444 = {
                let gs = self.gfx_state.lock().unwrap();
                gs.is_ready() && gs.avc420_supported() && !gs.avc444_supported()
            };
            if drop_444 {
                tracing::info!("Client has no AVC444 — switching this stream to AVC420 (zero-copy capture)");
                self.mode_444 = false;
                self.enc_params.mode_444 = false;
                self.rebuild_encoder(false).await;
            }
        }

        // GFX negotiated ≠ H.264 capable: `is_ready()` only means the channel is open and caps
        // confirmed; `GfxFrame` needs `avc420_supported()`, otherwise go uncompressed.
        let (gfx_ready, use_h264, use_444, pending_acks, max_pending, backlogged) = {
            let state = self.gfx_state.lock().unwrap();
            let max_pending = max_pending_acks(state.ack_budget_ms(), self.last_applied_fps);
            (
                state.is_ready() && !self.bitmap_fallback,
                state.avc420_supported() && self.encoder.is_some() && !self.bitmap_fallback,
                self.mode_444 && state.avc444_supported() && state.avc444_enabled,
                state.pending_acks,
                max_pending,
                state.frame_backlogged(max_pending) || state.video_backlogged(),
            )
        };

        if gfx_ready && !use_h264 {
            // Whole frame over GFX uncompressed (no H.264 on this client / no encoder).
            // `None` = throttled or not BGRA → nothing to send for this frame.
            if !matches!(frame.data, FrameData::Raw(_)) {
                macrdp_encode::warn_limited!("GFX client without AVC420 and frame is not BGRA — dropping frame, switching capture to BGRA");
                self.ensure_capture_format(false).await;
                return Ok(None);
            }
            return Ok(self.try_uncompressed(&frame, true));
        }

        if use_h264 {
            // Flow control: skip encoding (not just sending) while the client is behind on
            // ACKs, so the H.264 reference chain stays intact. Keyframes are never skipped,
            // and a client that stopped ACKing cannot stall us past MAX_ACK_SKIP_STREAK.
            if backlogged
                && !self.keyframe_requested
                && self.ack_skip_streak < MAX_ACK_SKIP_STREAK
            {
                self.ack_skip_streak += 1;
                self.bitrate_ctrl.record_transport_stall();
                self.apply_adaptive_decision().await;
                if self.ack_skip_streak == 1 {
                    tracing::debug!(target: "macrdp_perf", pending_acks, max_pending,
                        "Transport backlog — skipping frames before encode");
                }
                self.last_frame_cache = Some(CachedFrame::from_frame(&frame));
                self.cache_unsent = true;
                return Ok(None);
            }
            self.ack_skip_streak = 0;

            // GFX uncompressed path — for small dirty regions, skip H.264 encoding entirely.
            // Not while a keyframe is requested: the client surface may be stale (suppress
            // output / encoder rebuild), so partial rects must not land before a whole frame.
            if !self.keyframe_requested {
                if let Some(update) = self.try_uncompressed(&frame, false) {
                    return Ok(Some(update));
                }
            }
            // Taken here; re-armed below if the encode produces nothing, so the IDR is not lost.
            let mut force_kf = std::mem::replace(&mut self.keyframe_requested, false);

            // NV12 uses hardware callbacks. CPU conversion and dual-view encoding
            // continue to run on the blocking pool.
            if self.encoder.is_some() {
                self.display_frame_count += 1;
                let cache = CachedFrame::from_frame(&frame);

                // AVC444 dual-stream path (BGRA only; CPU colour conversion + encode → blocking pool)
                if let (true, CachedFrame::Bgra { data, width, height, stride }) =
                    (use_444 && self.encoder.as_ref().is_some_and(|e| e.supports_444()), &cache)
                {
                    let (data, w, h, stride) = (data.clone(), *width, *height, *stride);
                    let t0 = Instant::now();
                    match self
                        .with_encoder_blocking(move |enc| {
                            if force_kf {
                                enc.force_keyframe();
                            }
                            enc.encode_bgra_444(&data, w, h, stride)
                        })
                        .await
                    {
                        Ok(encoded) if !encoded.main_view.data.is_empty() => {
                            let encode_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            let aux_bytes = encoded.aux_view.as_ref().map_or(0, |a| a.data.len());
                            let total_bytes = encoded.main_view.data.len() + aux_bytes;
                            let is_keyframe = encoded.main_view.is_keyframe;
                            tracing::debug!(
                                display_frame = self.display_frame_count,
                                main_bytes = encoded.main_view.data.len(),
                                aux_bytes,
                                aux_skipped = encoded.aux_view.is_none(),
                                is_keyframe,
                                encode_ms = format!("{:.1}", encode_ms),
                                "Display: sending AVC444 GFX frame"
                            );
                            {
                                let mut st = self.gfx_state.lock().unwrap();
                                st.record_encode_duration(encode_ms);
                                st.last_encode_ms = encode_ms;
                            }
                            self.bitrate_ctrl.record_frame(FrameStats {
                                encode_ms,
                                frame_bytes: total_bytes as u32,
                                is_keyframe,
                            });
                            if let Some(ps) = &self.perf_stats {
                                ps.lock().unwrap().record_frame(encode_ms, total_bytes as u32, is_keyframe);
                            }
                            self.apply_adaptive_decision().await;
                            // Cache frame for idle IDR re-encoding. A dropped aux view leaves the
                            // client's chroma stale: flush re-encodes the frame (the encoder resends aux).
                            self.last_frame_cache = Some(cache);
                            self.cache_unsent = encoded.aux_dropped;
                            if is_keyframe {
                                self.last_idr_time = Instant::now();
                            }
                            return Ok(Some(DisplayUpdate::GfxFrame(GfxFrameUpdate {
                                capture_ms: frame.timestamp_us / 1000,
                                h264_data: encoded.main_view.data,
                                width: frame.width as u16,
                                height: frame.height as u16,
                                enc_width: encoded.main_view.width as u16,
                                enc_height: encoded.main_view.height as u16,
                                is_keyframe,
                                avc444: true,
                                h264_aux: encoded.aux_view.map(|a| a.data),
                            })));
                        }
                        Ok(_) => {
                            macrdp_encode::warn_limited!(
                                display_frame = self.display_frame_count,
                                "AVC444 encode returned EMPTY data — frame dropped!"
                            );
                            self.keyframe_requested |= force_kf;
                            // Last frame of a burst: nothing else will carry its content — flush it.
                            self.last_frame_cache = Some(cache);
                            self.cache_unsent = true;
                            return Ok(None);
                        }
                        Err(e) => {
                            macrdp_encode::warn_limited!(display_frame = self.display_frame_count, "AVC444 encode failed: {e}, falling back to AVC420");
                            // Fall through to AVC420 path below. The main view may already be in
                            // the DPB without ever reaching the client — only an IDR is safe.
                            force_kf = true;
                        }
                    }
                }

                if let CachedFrame::PixelBuffer(buffer, ..) = &cache {
                    let (tx, output) = tokio::sync::oneshot::channel();
                    let started = Instant::now();
                    // Even submission can block when the hardware queue is full.
                    // Retain the input until VT has taken its own reference.
                    let buffer = buffer.clone_ref();
                    let result = self.with_encoder_blocking(move |enc| {
                        enc.submit_pixel_buffer(buffer.as_ptr(), force_kf, Box::new(move |encoded| {
                            let _ = tx.send((encoded, Instant::now()));
                        }))
                    }).await;
                    self.last_frame_cache = Some(cache);
                    self.cache_unsent = result.is_err();
                    if let Err(error) = result {
                        macrdp_encode::warn_limited!(%error, "VT frame submission failed");
                        self.keyframe_requested |= force_kf;
                    } else {
                        self.pending.push_back(PendingFrame {
                            capture_ms: frame.timestamp_us / 1000,
                            started, output, forced: force_kf, width: frame.width as u16, height: frame.height as u16,
                        });
                    }
                    return Ok(None);
                }

                let input = cache.clone_ref();
                let t0 = Instant::now();
                let encoded = self.with_encoder_blocking(move |enc| input.encode(enc, force_kf)).await;
                match encoded {
                    Ok(encoded) if !encoded.data.is_empty() => {
                        let encode_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        self.last_frame_cache = Some(cache);
                        self.cache_unsent = false;
                        return Ok(Some(self.avc420_update(
                            encoded, frame.width as u16, frame.height as u16, frame.timestamp_us / 1000, encode_ms, encode_ms,
                        ).await));
                    }
                    Ok(_) => {
                        macrdp_encode::warn_limited!(
                            display_frame = self.display_frame_count,
                            "H.264 encode returned EMPTY data — frame dropped!"
                        );
                        self.keyframe_requested |= force_kf;
                        // Last frame of a burst: nothing else will carry its content — flush it.
                        self.last_frame_cache = Some(cache);
                        self.cache_unsent = true;
                        return Ok(None);
                    }
                    Err(e) => {
                        macrdp_encode::warn_limited!(display_frame = self.display_frame_count, "H.264 encode failed: {e}");
                        self.keyframe_requested |= force_kf;
                        self.last_frame_cache = Some(cache);
                        self.cache_unsent = true;
                        return Ok(None);
                    }
                }
            }
        } else if self.encoder.is_some() && !self.bitmap_fallback {
            // H.264 encoder exists — give the client a grace period to open and negotiate
            // the GFX channel. Mixing bitmap and GFX in one session causes 0xd06
            // DECOMPRESSION_FAILED, so once we fall back we latch to bitmap for this stream.
            if self.session_start.elapsed() < GFX_NEGOTIATE_TIMEOUT {
                // Static desktop after connect: this may be the only frame SCK ever sends.
                self.last_frame_cache = Some(CachedFrame::from_frame(&frame));
                self.cache_unsent = true;
                return Ok(None);
            }
            tracing::warn!(
                timeout_secs = GFX_NEGOTIATE_TIMEOUT.as_secs(),
                "GFX channel not negotiated — falling back to legacy bitmap updates"
            );
            self.bitmap_fallback = true;
            // Legacy bitmaps need BGRA; an NV12 zero-copy capture would be dropped forever.
            self.ensure_capture_format(false).await;
        }

        // Bitmap path (only when GFX is not available at all)
        // Requires BGRA raw bytes — PixelBuffer frames should not reach here
        let bgra_bitmap = match &frame.data {
            FrameData::Raw(bytes) => bytes,
            FrameData::PixelBuffer(_) => {
                macrdp_encode::warn_limited!("PixelBuffer frame in bitmap path — switching capture to BGRA");
                self.ensure_capture_format(false).await;
                return Ok(None);
            }
        };
        // Cached (and sent) so a late GFX switch on a static desktop has a frame for its IDR.
        self.last_frame_cache = Some(CachedFrame::from_frame(&frame));
        self.cache_unsent = false;

        // A pending keyframe request means the client surface is stale → whole frame.
        if !frame.dirty_rects.is_empty() && !std::mem::take(&mut self.keyframe_requested) {
            // Find bounding box of all dirty rects to send a single update
            let mut min_x = frame.width;
            let mut min_y = frame.height;
            let mut max_x = 0u32;
            let mut max_y = 0u32;

            for r in &frame.dirty_rects {
                min_x = min_x.min(r.x);
                min_y = min_y.min(r.y);
                max_x = max_x.max(r.x + r.width);
                max_y = max_y.max(r.y + r.height);
            }

            // Clamp to frame bounds
            max_x = max_x.min(frame.width);
            max_y = max_y.min(frame.height);

            if max_x > min_x && max_y > min_y {
                let w = max_x - min_x;
                let h = max_y - min_y;
                let Some(width) = NonZeroU16::new(w as u16) else { return Ok(None) };
                let Some(height) = NonZeroU16::new(h as u16) else { return Ok(None) };

                // Extract only the dirty region from the full frame buffer
                let bpp = 4usize;
                let dirty_stride = w as usize * bpp;
                let mut dirty_data = Vec::with_capacity(dirty_stride * h as usize);
                for row in min_y..max_y {
                    let src_offset = row as usize * frame.stride + min_x as usize * bpp;
                    let src_end = src_offset + dirty_stride;
                    if src_end <= bgra_bitmap.len() {
                        dirty_data.extend_from_slice(&bgra_bitmap[src_offset..src_end]);
                    }
                }

                let Some(stride) = NonZeroUsize::new(dirty_stride) else { return Ok(None) };

                let update = BitmapUpdate {
                    x: min_x as u16,
                    y: min_y as u16,
                    width,
                    height,
                    format: RdpPixelFormat::BgrA32,
                    data: Bytes::from(dirty_data),
                    stride,
                };

                return Ok(Some(DisplayUpdate::Bitmap(update)));
            }
        }

        // No dirty rects available — send full frame (first frame or fallback)
        self.keyframe_requested = false;
        let Some(width) = NonZeroU16::new(frame.width as u16) else { return Ok(None) };
        let Some(height) = NonZeroU16::new(frame.height as u16) else { return Ok(None) };
        let Some(stride) = NonZeroUsize::new(frame.stride) else { return Ok(None) };

        let update = BitmapUpdate {
            x: 0,
            y: 0,
            width,
            height,
            format: RdpPixelFormat::BgrA32,
            data: bgra_bitmap.clone(),
            stride,
        };

        Ok(Some(DisplayUpdate::Bitmap(update)))
    }
}

#[cfg(test)]
mod tests {
    use super::{CACHE_FLUSH_RETRY, FLUSH_BACKOFF_CAP, flush_backoff, max_pending_acks};

    #[tokio::test]
    #[ignore = "captures real screens; no listener, display-power action or input injection"]
    async fn active_capture_switches_screens_without_changing_the_client_canvas() {
        use super::*;
        assert!(macrdp_capture::check_screen_recording_permission());
        let displays = macrdp_capture::list_displays().unwrap();
        let (selection, updates) = tokio::sync::watch::channel(DisplayTarget::Primary);
        let state = Arc::new(RwLock::new(crate::callbacks::DisplayState {
            target: DisplayTarget::Primary, applied_target: None, displays: displays.clone(), error: None,
        }));
        let mapper = MouseCoordMapper::new(1920, 1080, 640, 480);
        let mut display = MacDisplay::new(640, 480, true, 5, Quality::Balanced,
            macrdp_encode::EncoderPreference::Software, false, false, false, None,
            Arc::new(Mutex::new(GfxState::new(640, 480, false))), mapper.clone(), None, None,
            Arc::new(AtomicU32::new(5)), Arc::new(tokio::sync::Notify::new()),
            Arc::new(Mutex::new(DisconnectAction::None)), updates, Arc::clone(&state));
        // Deliberately skip connection_started: this test must not wake or lock displays.
        let mut frames = display.updates().await.unwrap();
        let targets = [DisplayTarget::Primary, DisplayTarget::All,
            DisplayTarget::Display { uuid: displays.last().unwrap().uuid.clone() }, DisplayTarget::Primary];
        for target in targets {
            selection.send_replace(target.clone());
            let update = tokio::time::timeout(Duration::from_secs(15), frames.next_update()).await.unwrap().unwrap().unwrap();
            let DisplayUpdate::Bitmap(bitmap) = update else { panic!("expected universal bitmap output"); };
            assert_eq!((bitmap.width.get(), bitmap.height.get()), (640, 480));
            let current = state.read().unwrap();
            assert_eq!(current.applied_target.as_ref(), Some(&target));
            assert!(current.error.is_none());
            let layout = macrdp_capture::DesktopLayout::new(displays.clone(), &target, 640, 480).unwrap();
            for area in layout.areas {
                let (x, y) = mapper.map((area.rect.x + area.rect.width / 2) as u16,
                    (area.rect.y + area.rect.height / 2) as u16);
                assert!((x as f64 - (area.display.x + area.display.width as f64 / 2.0)).abs() < 10.0);
                assert!((y as f64 - (area.display.y + area.display.height as f64 / 2.0)).abs() < 10.0);
            }
        }
    }

    #[tokio::test]
    #[ignore = "briefly covers all local screens; requires an unlocked visible desktop and Screen Recording access"]
    async fn privacy_switch_excludes_covers_and_disconnect_removes_them() {
        use super::*;

        async fn local_frame() -> macrdp_capture::CapturedFrame {
            let mut capture = DesktopCapturer::new(CaptureConfig {
                width: 640, height: 480, frame_rate: 5,
                pixel_format: CapturePixelFormat::Bgra, show_cursor: false,
            }, &DisplayTarget::All, None, Arc::new(tokio::sync::Notify::new()), false, &[]).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(macrdp_capture::CaptureEvent::Frame(frame)) = capture.next_frame().await {
                        return frame;
                    }
                }
            }).await.expect("local capture did not produce a frame")
        }

        async fn remote_frame(updates: &mut dyn RdpServerDisplayUpdates) -> ironrdp_server::BitmapUpdate {
            let update = tokio::time::timeout(Duration::from_secs(5), updates.next_update())
                .await.unwrap().unwrap().unwrap();
            let DisplayUpdate::Bitmap(bitmap) = update else { panic!("expected bitmap output") };
            bitmap
        }

        assert!(macrdp_capture::check_screen_recording_permission());
        let lit_pixels = |bytes: &[u8]| bytes.chunks_exact(4)
            .filter(|p| p[..3].iter().any(|channel| *channel > 30)).count();
        let baseline = local_frame().await;
        assert!(lit_pixels(&baseline.data.as_bgra_bytes().unwrap()) > 100,
            "This native test needs visible nonblack desktop content before covering");
        let (_selection, updates) = tokio::sync::watch::channel(DisplayTarget::All);
        let state = Arc::new(RwLock::new(crate::callbacks::DisplayState {
            target: DisplayTarget::All, applied_target: None,
            displays: macrdp_capture::list_displays().unwrap(), error: None,
        }));
        let mut display = MacDisplay::new(640, 480, true, 5, Quality::Balanced,
            macrdp_encode::EncoderPreference::Software, false, false, false, None,
            Arc::new(Mutex::new(GfxState::new(640, 480, false))),
            MouseCoordMapper::new(1920, 1080, 640, 480), None, None,
            Arc::new(AtomicU32::new(5)), Arc::new(tokio::sync::Notify::new()),
            Arc::new(Mutex::new(DisconnectAction::None)), updates, state);
        let privacy = Arc::clone(&display.privacy_screen);
        privacy.set_enabled(true);
        assert!(privacy.refresh().await.unwrap().is_empty(), "no cover before a connection");
        privacy.set_enabled(false);
        // Enter only the privacy lifetime: do not wake, lock, or sleep displays.
        privacy.begin();
        let mut frames = display.updates().await.unwrap();
        assert!(lit_pixels(&remote_frame(frames.as_mut()).await.data) > 100);

        privacy.set_enabled(true);
        assert!(lit_pixels(&remote_frame(frames.as_mut()).await.data) > 100,
            "remote capture must see behind the privacy covers");
        assert!(privacy.state().active);
        assert!(!privacy.refresh().await.unwrap().is_empty(),
            "the helper must keep its physical cover windows while remote capture runs");

        privacy.set_enabled(false);
        assert!(lit_pixels(&remote_frame(frames.as_mut()).await.data) > 100);
        assert!(!privacy.state().active);
        assert!(lit_pixels(&local_frame().await.data.as_bgra_bytes().unwrap()) > 100,
            "turning the switch off must remove the covers");
        eprintln!("privacy off: local desktop restored during the same connection");

        privacy.set_enabled(true);
        assert!(lit_pixels(&remote_frame(frames.as_mut()).await.data) > 100);
        assert!(privacy.state().active);
        // Match the server's actual teardown order: drop capture, then close the connection.
        drop(frames);
        display.connection_closed().await;
        assert!(!privacy.state().active);
        assert!(privacy.state().enabled, "keep the saved preference for the next connection");
        assert!(privacy.refresh().await.unwrap().is_empty());
        assert!(lit_pixels(&local_frame().await.data.as_bgra_bytes().unwrap()) > 100,
            "disconnect must remove all cover windows");
        eprintln!("disconnect: local desktop restored, preference retained");
    }

    #[tokio::test]
    async fn resolution_changes_apply_exact_size_and_restore_auto_for_reconnect() {
        use super::*;

        // Construct from known display metadata: no capture, encoder or OS queries.
        let mapper = MouseCoordMapper::new(1920, 1080, 3840, 2160);
        let mut display = MacDisplay {
            width: 3840, height: 2160,
            native_size: Some((3840, 2160)),
            max_width: 3840, max_height: 2160,
            fixed_resolution: false,
            frame_rate: 30,
            quality: Quality::Balanced,
            encoder_pref: macrdp_encode::EncoderPreference::Software,
            mode_444: false,
            show_cursor: false,
            cursor_pdu: false,
            bitrate_override: None,
            base_bitrate: 0,
            gfx_state: Arc::new(Mutex::new(GfxState::new(3840, 2160, false))),
            coord_mapper: mapper.clone(),
            shared_audio_tx: None,
            perf_stats: None,
            hot_fps: Arc::new(AtomicU32::new(30)),
            stop_requested: Arc::new(tokio::sync::Notify::new()),
            disconnect_action: Arc::new(Mutex::new(DisconnectAction::None)),
            session: None,
            events: None,
            connection: None,
            desktop_mirror: None,
            display_target: tokio::sync::watch::channel(DisplayTarget::Primary).1,
            refresh_rect: tokio::sync::watch::Sender::new(()),
            privacy_screen: Arc::new(crate::privacy::PrivacyScreen::new(false)),
            display_state: Arc::new(RwLock::new(crate::callbacks::DisplayState {
                target: DisplayTarget::Primary, applied_target: None, displays: vec![], error: None,
            })),
        };
        display.set_resolution("5120x2880");
        assert_eq!(display.size().await, DesktopSize { width: 5120, height: 2880 });
        assert_eq!(mapper.map(2560, 1440), (960, 540));
        display.request_resize(1920, 1080);
        assert_eq!(display.size().await, DesktopSize { width: 5120, height: 2880 });

        display.set_resolution("1920x1080");
        assert_eq!(display.size().await, DesktopSize { width: 1920, height: 1080 });
        display.set_resolution("auto");
        assert_eq!(display.size().await, DesktopSize { width: 3840, height: 2160 });
        assert_eq!(mapper.map(1920, 1080), (960, 540));
        // Preserve Auto's existing client resize behavior and native upper bound.
        display.request_resize(2560, 1440);
        assert_eq!(display.size().await, DesktopSize { width: 2560, height: 1440 });
        display.request_resize(7680, 4320);
        assert_eq!(display.size().await, DesktopSize { width: 3840, height: 2160 });

        display.set_size(2560, 1440);
        display.request_resize(1920, 1080);
        assert_eq!(display.size().await, DesktopSize { width: 2560, height: 1440 });

        // A failed pixel query must not lower the existing resize limit or turn
        // that limit into Auto's detected resolution.
        display.native_size = None;
        display.set_resolution("auto");
        assert_eq!(display.size().await, DesktopSize { width: 1920, height: 1080 });
        display.request_resize(7680, 4320);
        assert_eq!(display.size().await, DesktopSize { width: 3840, height: 2160 });
    }

    #[test]
    fn flush_backoff_doubles_and_caps() {
        assert_eq!(flush_backoff(0), CACHE_FLUSH_RETRY);
        assert_eq!(flush_backoff(1), CACHE_FLUSH_RETRY * 2);
        assert_eq!(flush_backoff(3), CACHE_FLUSH_RETRY * 8);
        assert_eq!(flush_backoff(7), FLUSH_BACKOFF_CAP); // 12.8 s → capped
        assert_eq!(flush_backoff(u32::MAX), FLUSH_BACKOFF_CAP); // shift stays in range
    }

    #[test]
    fn ack_threshold_tracks_rtt() {
        assert_eq!(max_pending_acks(0.0, 60), 3); // RTT unknown
        assert_eq!(max_pending_acks(5.0, 60), 3); // LAN: floor
        assert_eq!(max_pending_acks(40.0, 60), 4); // ceil(40/16.7)=3, +1
        assert_eq!(max_pending_acks(100.0, 30), 4); // ceil(100/33.3)=3, +1
        assert_eq!(max_pending_acks(500.0, 60), 8); // ceiling
    }
}
