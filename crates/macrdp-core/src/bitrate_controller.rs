use std::net::IpAddr;
use std::time::{Duration, Instant};
use ironrdp_server::gfx::{BandwidthReport, DeliveryState, TransportSample};

mod bandwidth;
use bandwidth::PathEstimate;

/// Determine if an IP address belongs to a private/local network.
pub fn is_private_ip(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Continuous network quality based on RTT measurement.
#[derive(Debug, Clone, Copy)]
pub struct NetworkQuality {
    pub rtt_ms: f64,
    pub is_private_ip: bool,
}

impl NetworkQuality {
    /// Score in [0.1, 1.0]: higher means better (lower latency) network.
    pub fn score(&self) -> f64 {
        match self.rtt_ms {
            r if r < 2.0   => 1.0,
            r if r < 5.0   => 0.9,
            r if r < 10.0  => 0.8,
            r if r < 20.0  => 0.6,
            r if r < 50.0  => 0.4,
            r if r < 100.0 => 0.2,
            _              => 0.1,
        }
    }

    /// Bootstrap from IP type before any RTT samples are available.
    pub fn from_ip(is_private: bool) -> Self {
        Self {
            rtt_ms: if is_private { 5.0 } else { 50.0 },
            is_private_ip: is_private,
        }
    }

    /// Bootstrap from connection peer IP and kernel-measured TCP handshake RTT.
    /// VPN and overlay tunnels use private IP ranges but have WAN RTT,
    /// so a measured TCP RTT overrides the IP-based guess.
    pub fn from_connection(is_private: bool, tcp_rtt_ms: Option<f64>) -> Self {
        let mut q = Self::from_ip(is_private);
        if let Some(rtt) = tcp_rtt_ms.filter(|r| r.is_finite() && *r > 0.0) {
            q.rtt_ms = rtt;
        }
        q
    }

    /// Update RTT with a new EWMA sample.
    pub fn update_rtt(&mut self, rtt_ewma_ms: f64) {
        self.rtt_ms = rtt_ewma_ms;
    }
}

/// Per-frame statistics for BitrateController evaluation.
#[derive(Debug, Clone, Copy)]
pub struct FrameStats {
    pub encode_ms: f64,
    pub frame_bytes: u32,
    pub is_keyframe: bool,
}

/// Decision output from BitrateController.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptiveDecision {
    pub bitrate_bps: u32,
    pub fps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Pressure { Encoder, Transport }

pub struct BitrateController {
    initial_bitrate: u32,
    current_bitrate: u32,
    target_fps: u32,
    current_fps: u32,
    frames: u32,
    frame_bytes: u64,
    dropped: u32,
    encode_ms: f64,
    transport_stalls: u32,
    mean_write_ms: f64,
    queue_ms: f64,
    writes: u32,
    writer_load: f64,
    blocked_ms: f64,
    udp_growth_ms: f64,
    payload_budget: Option<u32>,
    path: PathEstimate,
    demand_seed: u32,
    motion_rates: std::collections::VecDeque<u32>,
    pressure: Option<Pressure>,
    last_eval_time: Instant,
    eval_interval: Duration,
    network: NetworkQuality,
}

/// Initial bitrate cap when starting on a non-LAN / overlay link (RTT >= 10 ms)
/// so cold start does not slam a 32+ Mbps burst into an unverified tunnel.
const CONSERVATIVE_START_BPS: u32 = 10_000_000;
const CONSERVATIVE_RTT_THRESHOLD_MS: f64 = 10.0;

impl BitrateController {
    pub fn new(initial_bitrate: u32, target_fps: u32, network: NetworkQuality) -> Self {
        Self {
            initial_bitrate,
            current_bitrate: initial_bitrate,
            target_fps,
            current_fps: target_fps,
            frames: 0,
            frame_bytes: 0,
            dropped: 0,
            encode_ms: 0.0,
            transport_stalls: 0,
            mean_write_ms: 0.0,
            queue_ms: 0.0,
            writes: 0,
            writer_load: 0.0,
            blocked_ms: 0.0,
            udp_growth_ms: 0.0,
            payload_budget: None,
            path: PathEstimate::default(),
            demand_seed: initial_bitrate,
            motion_rates: Default::default(),
            pressure: None,
            last_eval_time: Instant::now(),
            eval_interval: Duration::from_millis(500),
            network,
        }
    }

    pub fn record_frame(&mut self, stats: FrameStats) {
        // An IDR does not represent the cost of steady motion.
        if stats.is_keyframe { return; }
        if stats.frame_bytes == 0 {
            self.dropped += 1;
        } else {
            self.frames += 1;
            self.frame_bytes += u64::from(stats.frame_bytes);
            self.encode_ms += stats.encode_ms;
        }
    }

    pub fn record_transport_stall(&mut self) { self.transport_stalls += 1; }
    pub fn record_transport(&mut self, sample: TransportSample) {
        if self.path.udp != sample.udp_bytes.is_some() {
            // Stalls preceding the TCP to UDP handoff belong to the old path.
            if self.path.sampled { self.transport_stalls = 0; }
            self.path = PathEstimate::default();
            self.path.udp = sample.udp_bytes.is_some();
            self.pressure = None;
        }
        self.queue_ms = sample.queue_ms;
        self.writes = sample.writes;
        let seconds = self.last_eval_time.elapsed().as_secs_f64();
        self.path.sample(&sample, seconds);
        self.writer_load = sample.busy.as_secs_f64() / seconds;
        self.blocked_ms = sample.blocked.as_secs_f64() * 1000.0 / f64::from(sample.writes.max(1));
        self.mean_write_ms = sample.busy.as_secs_f64() * 1000.0 / f64::from(sample.writes.max(1));
        // Only a saturated interval estimates capacity. Do not interpret a
        // quiet desktop or one oversized keyframe as a slow network.
        if let Some(bytes) = sample.udp_bytes {
            // UDP writes time the local enqueue. The peer's transport ACKs
            // measure delivery even when one large frame is still incomplete.
            // Sound uses TCP, so its bytes aren't part of this measurement.
            if bytes > 0 && sample.writes >= 2 {
                // Transport ACKs include framing, so excess video payload
                // alone is a lower bound on bytes building up in the tunnel.
                let excess = sample.payload_bytes.saturating_sub(bytes);
                self.udp_growth_ms = excess as f64 * seconds * 1000.0 / bytes as f64;
                self.payload_budget = Some((bytes as f64 * 8.0 / seconds) as u32);
            }
        } else if sample.writes >= 2 && sample.video_bytes != 0 && self.writer_load >= 0.5 {
            let available = sample.delivered_bytes.saturating_sub(sample.audio_bytes);
            let payload_ratio = sample.payload_bytes as f64 / sample.video_bytes as f64;
            // Exclude time waiting for the next capture. An application-limited
            // sender can be idle even during a burst of expensive frames.
            self.payload_budget = Some((available as f64 * payload_ratio * 8.0 / sample.busy.as_secs_f64()) as u32);
        }
    }

    pub fn current_bitrate(&self) -> u32 { self.current_bitrate }
    pub fn current_fps(&self) -> u32 { self.current_fps }
    pub fn target_fps(&self) -> u32 { self.target_fps }
    pub fn network_score(&self) -> f64 { self.network.score() }

    pub fn update_network_rtt(&mut self, rtt_ewma_ms: f64) {
        self.network.update_rtt(rtt_ewma_ms);
    }

    fn clear_window(&mut self) {
        self.frames = 0;
        self.frame_bytes = 0;
        self.dropped = 0;
        self.encode_ms = 0.0;
        self.transport_stalls = 0;
        self.writes = 0;
        self.writer_load = 0.0;
        self.blocked_ms = 0.0;
        self.udp_growth_ms = 0.0;
        self.queue_ms = 0.0;
        self.mean_write_ms = 0.0;
        self.payload_budget = None;
        self.last_eval_time = Instant::now();
    }

    pub fn set_target_bitrate(&mut self, bps: u32) {
        self.initial_bitrate = bps;
        self.motion_rates.clear();
        self.current_bitrate = bps;
        self.pressure = None;
        self.clear_window();
    }

    /// Cap the initial starting bitrate on high-RTT WAN or overlay links (RTT >= 10 ms)
    /// while preserving `initial_bitrate` as the ramp-up ceiling. Real LANs (< 10 ms)
    /// keep starting at the full configured ceiling.
    pub fn start_conservative(&mut self) {
        if self.network.rtt_ms >= CONSERVATIVE_RTT_THRESHOLD_MS {
            self.current_bitrate = self.initial_bitrate.min(CONSERVATIVE_START_BPS);
        }
    }

    pub fn on_idle_recovery(&mut self) {
        self.clear_window();
        // A typing pause does not demonstrate that a previously congested or
        // unverified WAN/overlay link can carry the full user ceiling.
        let unverified_wan = self.network.rtt_ms >= CONSERVATIVE_RTT_THRESHOLD_MS;
        self.current_bitrate =
            self.path.resume_rate(self.current_bitrate, self.initial_bitrate, unverified_wan);
        self.current_fps = self.target_fps;
        self.pressure = None;
    }

    pub fn evaluate(&mut self) -> AdaptiveDecision {
        self.evaluate_window().0
    }

    /// Return the same pressure signals used for this decision before clearing the window.
    pub(crate) fn evaluate_window(&mut self) -> (AdaptiveDecision, bool, bool) {
        let fps = self.current_fps.max(1);
        let bitrate = self.current_bitrate;
        let budget_ms = 1000.0 / f64::from(fps);
        // A high user ceiling gives no information about available capacity.
        let floor = self.initial_bitrate.min(1_000_000);
        let min_fps = self.target_fps.div_ceil(4);
        let attempts = self.frames + self.dropped;
        let sample_count = attempts + self.transport_stalls;
        // Compare recurring TCP or ACK stalls and time spent writing against the
        // frame budget. A long but stable RTT by itself costs no bandwidth.
        let stalled = self.transport_stalls > 1 && self.transport_stalls * 10 >= sample_count;
        let queued = self.queue_ms > 2.0 * budget_ms && self.frames > 0;
        let saturated = self.writes >= 2 && self.writer_load >= 0.5 && self.mean_write_ms > budget_ms;
        // ACK delay alone needs a second window. If stalls coincide with
        // growth beyond a full flight plus two frames of jitter, the sender
        // is already outrunning the tunnel. Don't wait another half second.
        let ack_pressure = stalled && (queued || self.writes == 0);
        let growing = stalled && queued && self.udp_growth_ms > self.network.rtt_ms + 2.0 * budget_ms;
        let congested = saturated || growing || (ack_pressure && self.pressure == Some(Pressure::Transport));
        let clean = !queued && !stalled && self.writer_load < 0.5;
        self.observe_bandwidth(clean, ack_pressure || saturated, stalled);
        if congested {
            if self.current_bitrate > floor {
                let delivered = attempts as f64 / sample_count.max(1) as f64;
                let ratio = delivered.min(budget_ms / self.mean_write_ms.max(budget_ms));
                let mut limit = (self.current_bitrate as f64 * ratio.clamp(0.65, 0.90)) as u32;
                if growing || self.pressure == Some(Pressure::Transport) {
                    // A TCP relay may accept writes long before the client
                    // receives them. Use its repeated frame ACKs in that case.
                    if let Some(bps) = self.payload_budget.or_else(|| self.path.congested_rate()) {
                        let measured = if queued { bps - bps / 8 } else { bps };
                        if (saturated || growing) && measured > 0 {
                            limit = measured.min(self.current_bitrate);
                        } else if queued && measured > 0 {
                            // A short repair can depress a single delivery
                            // sample. Limit the cut to one halving per window.
                            limit = measured.clamp(bitrate / 2, limit);
                        }
                    }
                }
                self.current_bitrate = limit.max(floor);
            } else if self.pressure == Some(Pressure::Transport) {
                self.current_fps = fps.saturating_sub(fps.div_ceil(10)).max(min_fps);
            }
            self.pressure = Some(Pressure::Transport);
        } else if ack_pressure {
            self.pressure = Some(Pressure::Transport);
        } else if attempts >= min_fps.div_ceil(2) {
            // Service time excludes concurrent work on the previous frame.
            // Allow one pacing step of jitter. Require two consecutive busy
            // windows before reducing capture, then follow measured capacity.
            let throughput = (1000.0 * self.frames as f64 / self.encode_ms).round() as u32;
            // A rate-limited drop often completes immediately. Successful work
            // alone would therefore suggest increasing the capture rate.
            let capacity = if self.dropped > 0 {
                throughput.min(fps * self.frames / attempts)
            } else {
                throughput
            };
            let step = fps.div_ceil(10);
            let busy = capacity < fps.saturating_sub(step);
            if busy && self.pressure == Some(Pressure::Encoder) {
                self.current_fps = capacity.max(min_fps);
            } else if !busy && self.current_fps < self.target_fps && capacity >= fps {
                self.current_fps = (fps + step).min(self.target_fps);
            }
            self.pressure = busy.then_some(Pressure::Encoder);
            // Restore only to the configured target. Sparse/cheap frames need
            // no padding or rate reduction to match a synthetic byte count.
            if bitrate < self.initial_bitrate && clean {
                // Accelerate only up to a rate sustained on this path. Beyond
                // it, keep probing at the normal 10% step.
                let normal = bitrate.saturating_add(bitrate.div_ceil(10));
                let fast = bitrate.saturating_add(bitrate / 2).min(self.path.recovery_limit());
                self.current_bitrate = normal.max(fast).min(self.initial_bitrate);
            }
        } else {
            self.pressure = None;
        }
        tracing::debug!(
            target: "macrdp_perf",
            window_ms = self.last_eval_time.elapsed().as_millis() as u64,
            encoded = self.frames, empty = self.dropped, skipped = self.transport_stalls,
            service_ms = self.encode_ms / f64::from(self.frames.max(1)),
            write_ms = self.mean_write_ms, blocked_ms = self.blocked_ms, load = self.writer_load, queue_ms = self.queue_ms,
            stalled, queued, saturated, udp_growth_ms = self.udp_growth_ms, measured_bps = self.payload_budget,
            fps, next_fps = self.current_fps, bps = bitrate, next_bps = self.current_bitrate,
            pressure = ?self.pressure, "Video adaptation"
        );
        self.clear_window();
        let decision = AdaptiveDecision { bitrate_bps: self.current_bitrate, fps: self.current_fps };
        (decision, stalled, saturated || (stalled && queued))
    }

    pub fn should_evaluate(&self) -> bool {
        self.last_eval_time.elapsed() >= self.eval_interval && self.frames + self.dropped + self.transport_stalls > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn test_private_ipv4_ranges() {
        assert!(is_private_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(is_private_ip(IpAddr::V4(Ipv4Addr::new(10, 255, 255, 255))));
        assert!(is_private_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(is_private_ip(IpAddr::V4(Ipv4Addr::new(172, 31, 255, 255))));
        assert!(is_private_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(is_private_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_private_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1))));
    }

    #[test]
    fn test_public_ipv4() {
        assert!(!is_private_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_private_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_private_ip(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1))));
    }

    #[test]
    fn test_ipv6() {
        assert!(is_private_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_private_ip(IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1))));
        assert!(!is_private_ip(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))));
    }

    fn make_controller(initial_bitrate: u32, is_lan: bool, target_fps: u32) -> BitrateController {
        let nq = if is_lan {
            NetworkQuality::from_ip(true)
        } else {
            NetworkQuality { rtt_ms: 30.0, is_private_ip: false }
        };
        BitrateController::new(initial_bitrate, target_fps, nq)
    }

    fn motion(ctrl: &mut BitrateController, service_ms: f64) {
        for _ in 0..40 {
            ctrl.record_frame(FrameStats { encode_ms: service_ms, frame_bytes: 12_000, is_keyframe: false });
        }
    }

    #[test]
    fn encoder_capacity_changes_pacing_without_cutting_bitrate() {
        let mut ctrl = make_controller(32_000_000, false, 60);
        motion(&mut ctrl, 16.7);
        assert_eq!(ctrl.evaluate(), AdaptiveDecision { fps: 60, bitrate_bps: 32_000_000 });
        motion(&mut ctrl, 20.0);
        assert_eq!(ctrl.evaluate().fps, 60);
        motion(&mut ctrl, 20.0);
        assert_eq!(ctrl.evaluate(), AdaptiveDecision { fps: 50, bitrate_bps: 32_000_000 });
        for _ in 0..3 {
            motion(&mut ctrl, 15.5);
            ctrl.evaluate();
        }
        assert_eq!(ctrl.current_fps(), 60);

        // Fast callbacks with no output must not count as spare capacity.
        for _ in 0..2 {
            motion(&mut ctrl, 4.0);
            for _ in 0..20 {
                ctrl.record_frame(FrameStats { encode_ms: 0.1, frame_bytes: 0, is_keyframe: false });
            }
            ctrl.evaluate();
        }
        assert_eq!(ctrl.current_fps(), 40);
    }

    #[test]
    fn brief_ack_backlog_on_a_lightly_loaded_writer_is_not_a_bandwidth_limit() {
        let mut ctrl = make_controller(32_000_000, false, 60);
        for (ms, writes, busy_ms, payload, skips, queue_ms) in [
            (501, 10, 65, 268_955, 10, 70.3),
            (508, 23, 76, 79_260, 3, 16.4),
        ] {
            ctrl.last_eval_time = Instant::now() - Duration::from_millis(ms);
            for _ in 0..writes {
                ctrl.record_frame(FrameStats { encode_ms: 17.0, frame_bytes: payload as u32 / writes, is_keyframe: false });
            }
            for _ in 0..skips { ctrl.record_transport_stall(); }
            ctrl.record_transport(ironrdp_server::gfx::TransportSample {
                writes, busy: Duration::from_millis(busy_ms), queue_ms,
                payload_bytes: payload, delivered_bytes: payload, video_bytes: payload, ..Default::default()
            });
            assert_eq!(ctrl.evaluate(), AdaptiveDecision { fps: 60, bitrate_bps: 32_000_000 });
        }
    }

    #[test]
    fn light_traffic_preserves_proven_capacity_but_a_route_change_does_not() {
        let mut ctrl = make_controller(32_000_000, false, 60);
        ctrl.set_video_format(3840, 2160, macrdp_encode::Quality::HighQuality);
        let mut window = |bytes, udp: bool, probe_bps| {
            let span = Duration::from_millis(500);
            ctrl.last_eval_time = Instant::now() - span;
            for _ in 0..30 {
                ctrl.record_frame(FrameStats {
                    frame_bytes: (bytes / 30) as u32, encode_ms: 5.0, is_keyframe: false,
                });
            }
            ctrl.record_transport(TransportSample {
                writes: 30, video_bytes: bytes, payload_bytes: bytes,
                acked_payload: Some((bytes, span)), udp_bytes: udp.then_some(bytes),
                probe_bps, ..Default::default()
            });
            ctrl.evaluate();
            ctrl.bandwidth_report()
        };
        for _ in 0..4 {
            assert_eq!(window(30_000, false, None).state, DeliveryState::Assessing);
        }
        window(500_000, false, None);
        window(500_000, false, None);
        window(30_000, false, None);
        let light = window(30_000, false, None);
        assert!(light.lower_bound && light.available_bps == Some(8_000_000));
        assert_eq!(light.state, DeliveryState::Healthy);
        assert_eq!(window(30_000, true, Some(4_000_000)).state, DeliveryState::Assessing);
        assert_eq!(window(30_000, true, Some(80_000_000)).state, DeliveryState::Assessing);
        let udp = window(30_000, true, Some(4_000_000));
        assert_eq!(udp.available_bps, Some(4_000_000));
        assert_eq!(udp.state, DeliveryState::Tight);
    }

    #[test]
    fn growing_udp_queue_reacts_in_the_first_overloaded_window() {
        let mut ctrl = make_controller(32_000_000, false, 60);
        ctrl.last_eval_time = Instant::now() - Duration::from_millis(515);
        ctrl.update_network_rtt(126.5);
        for _ in 0..11 {
            ctrl.record_frame(FrameStats { encode_ms: 17.1, frame_bytes: 61_477, is_keyframe: false });
        }
        for _ in 0..18 { ctrl.record_transport_stall(); }
        ctrl.record_transport(ironrdp_server::gfx::TransportSample {
            writes: 12, busy: Duration::from_micros(1405), queue_ms: 69.5,
            payload_bytes: 676_251, udp_bytes: Some(479_087), ..Default::default()
        });
        let decision = ctrl.evaluate();
        assert!((6_400_000..=6_520_000).contains(&decision.bitrate_bps));
        assert_eq!(decision.fps, 60);
    }

    #[test]
    fn sustained_tunnel_backlog_uses_peer_delivery_even_when_enqueue_is_fast() {
        let mut ctrl = make_controller(10_000_000, false, 60);
        for _ in 0..2 {
            ctrl.last_eval_time = Instant::now() - Duration::from_millis(500);
            motion(&mut ctrl, 5.0);
            for _ in 0..12 { ctrl.record_transport_stall(); }
            ctrl.record_transport(ironrdp_server::gfx::TransportSample {
                writes: 40, busy: Duration::from_millis(3), queue_ms: 150.0,
                udp_bytes: Some(375_000), audio_bytes: 80_000, ..Default::default()
            });
            ctrl.evaluate();
        }
        assert!((5_200_000..=5_250_000).contains(&ctrl.current_bitrate()));
        assert_eq!(ctrl.current_fps(), 60);
    }

    #[test]
    fn writer_pressure_and_transport_stalls_reduce_rate_even_on_lan() {
        let mut ctrl = make_controller(10_000_000, true, 60);
        motion(&mut ctrl, 5.0);
        ctrl.record_transport(ironrdp_server::gfx::TransportSample {
            writes: 40, busy: Duration::from_secs(1), ..Default::default()
        });
        let first = ctrl.evaluate();
        assert!(first.bitrate_bps < 10_000_000);
        assert_eq!(first.fps, 60);
        // With 4% framing, the remaining 390625 B/s after sound is
        // enough for 3 Mbps of video, even on a private address.
        ctrl.last_eval_time = Instant::now() - Duration::from_secs(1);
        motion(&mut ctrl, 5.0);
        ctrl.record_transport(ironrdp_server::gfx::TransportSample {
            writes: 40, busy: Duration::from_secs(1), delivered_bytes: 465_625,
            video_bytes: 625_000, payload_bytes: 600_000, audio_bytes: 75_000, ..Default::default()
        });
        // The actual measurement includes the time spent recording samples.
        assert!((2_990_000..=3_000_000).contains(&ctrl.evaluate().bitrate_bps));
        for _ in 0..10 {
            motion(&mut ctrl, 5.0);
            for _ in 0..12 { ctrl.record_transport_stall(); }
            ctrl.evaluate();
        }
        assert!(ctrl.current_bitrate() < 3_000_000);
        assert!(ctrl.current_fps() < 60);
        let low = ctrl.current_bitrate();
        motion(&mut ctrl, 5.0);
        assert!(ctrl.evaluate().bitrate_bps > low);
        ctrl.on_idle_recovery();
        assert_eq!(ctrl.current_fps(), 60);
        assert_eq!(ctrl.current_bitrate(), 10_000_000);
    }

    #[test]
    fn live_bitrate_change_survives_idle_and_keyframes() {
        let mut ctrl = make_controller(32_000_000, false, 60);
        ctrl.set_target_bitrate(2_000_000);
        ctrl.record_frame(FrameStats { encode_ms: 70.0, frame_bytes: 500_000, is_keyframe: true });
        assert_eq!(ctrl.evaluate().bitrate_bps, 2_000_000);
        ctrl.on_idle_recovery();
        assert_eq!(ctrl.current_bitrate(), 2_000_000);
        ctrl.set_target_bitrate(32_000_000);
        ctrl.update_network_rtt(80.0);
        motion(&mut ctrl, 12.0);
        assert_eq!(ctrl.evaluate(), AdaptiveDecision { fps: 60, bitrate_bps: 32_000_000 });
    }

    #[test]
    fn test_network_quality_scores() {
        let nq = NetworkQuality { rtt_ms: 1.0, is_private_ip: true };
        assert_eq!(nq.score(), 1.0);
        let nq = NetworkQuality { rtt_ms: 8.0, is_private_ip: true };
        assert!((nq.score() - 0.8).abs() < 0.01);
        let nq = NetworkQuality { rtt_ms: 30.0, is_private_ip: false };
        assert!((nq.score() - 0.4).abs() < 0.01);
        let nq = NetworkQuality { rtt_ms: 150.0, is_private_ip: false };
        assert!((nq.score() - 0.1).abs() < 0.01);
    }

    #[test]
    fn test_network_quality_from_ip() {
        let nq = NetworkQuality::from_ip(true);
        assert!(nq.score() >= 0.8);
        let nq = NetworkQuality::from_ip(false);
        assert!(nq.score() <= 0.5);
    }

    #[test]
    fn overlay_private_ip_with_wan_rtt_starts_conservatively_while_true_lan_starts_full() {
        // Private-IP overlay peer with 35 ms measured handshake RTT
        let overlay = NetworkQuality::from_connection(true, Some(35.0));
        let mut ctrl = BitrateController::new(32_000_000, 60, overlay);
        ctrl.start_conservative();
        assert_eq!(ctrl.current_bitrate(), 10_000_000);

        // First idle pause before any proven capacity must not jump straight to 32 Mbps
        ctrl.on_idle_recovery();
        assert_eq!(ctrl.current_bitrate(), 10_000_000);

        // Clean motion windows ramp up smoothly toward the 32 Mbps ceiling
        motion(&mut ctrl, 5.0);
        assert!(ctrl.evaluate().bitrate_bps > 10_000_000);

        // Real local LAN (3 ms RTT) still starts at full ceiling
        let lan = NetworkQuality::from_connection(true, Some(3.0));
        let mut lan_ctrl = BitrateController::new(32_000_000, 60, lan);
        lan_ctrl.start_conservative();
        assert_eq!(lan_ctrl.current_bitrate(), 32_000_000);
    }
}
