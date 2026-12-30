use super::{
    BandwidthReport, BitrateController, DeliveryState, Duration, Instant, TransportSample,
};
use std::collections::VecDeque;

// Keep a recent successful flight through a short repair, not across an
// indefinitely idle desktop. No extra traffic is sent to refresh an estimate.
const FRESH: Duration = BandwidthReport::FRESH;

#[derive(Default)]
pub(super) struct PathEstimate {
    pub(super) udp: bool,
    pub(super) sampled: bool,
    clean: u32,
    pressure: u32,
    // Confirmations and offered payload may fall on opposite sides of a tick.
    delivered: Option<(u32, u32)>,
    probe: Option<u32>,
    previous: Option<(u32, u32)>,
    probes: VecDeque<(Instant, u32)>,
    // A lower bound can establish sufficiency but never a shortfall.
    available: Option<(Instant, u32, bool)>,
    verified: Option<(Instant, u32)>,
    bottleneck: Option<u32>,
    state: DeliveryState,
}

impl PathEstimate {
    pub(super) fn sample(&mut self, sample: &TransportSample, seconds: f64) {
        self.sampled = true;
        let bps = |bytes: u64| (bytes as f64 * 8.0 / seconds) as u32;
        let payload_ratio = sample.payload_bytes as f64 / sample.video_bytes.max(1) as f64;
        let video = |wire: u32| {
            if self.udp {
                wire
            } else {
                (f64::from(wire.saturating_sub(bps(sample.audio_bytes))) * payload_ratio) as u32
            }
        };
        self.probe = sample.probe_bps.map(video).filter(|&v| v > 0);
        self.delivered = None;
        if sample.writes < 2 || sample.payload_bytes == 0 {
            return;
        }

        // Account for fractional frames at interval boundaries. A compressed
        // ACK burst is not a reliable clock; use the whole tick in that case.
        let confirmed = match (sample.acked_payload, sample.udp_bytes) {
            (Some((bytes, span)), _) if span.as_secs_f64() >= seconds / 2.0 => {
                (bytes as f64 * 8.0 / span.as_secs_f64()) as u32
            }
            (_, Some(bytes)) => bps(bytes),
            (Some((bytes, _)), _) => bps(bytes),
            _ if sample.blocked > Duration::ZERO => video(bps(sample.delivered_bytes)),
            _ => return,
        };
        // One frame may straddle a tick. Bound ACK compression without
        // rounding a steady 60 Hz stream down to 30 frames / 501 ms.
        let one_frame = sample.payload_bytes / u64::from(sample.writes);
        self.delivered = Some((confirmed, bps(sample.payload_bytes + one_frame)));
    }

    fn observe(&mut self, clean: bool, pressure: bool, stalled: bool, budget: Option<u32>) {
        use DeliveryState::*;
        let now = Instant::now();
        let fresh = |t: Instant| now.duration_since(t) < FRESH;
        self.available = self.available.filter(|&(t, _, _)| fresh(t));
        self.verified = self.verified.filter(|&(t, _)| fresh(t));
        let delivered = self.delivered.take();
        let probe = self.probe.take();
        let pair = delivered
            .zip(self.previous)
            .map(|((ack, sent), (prev_ack, prev_sent))| {
                let confirmed = ack.midpoint(prev_ack);
                if pressure {
                    confirmed
                } else {
                    confirmed.min(sent.midpoint(prev_sent))
                }
            })
            .filter(|&rate| rate > 0);
        self.previous = delivered;
        self.clean = if clean {
            self.clean.saturating_add(1)
        } else {
            0
        };
        self.pressure = if pressure {
            self.pressure.saturating_add(1)
        } else {
            0
        };

        if pressure {
            self.probes.clear();
            // Keep the old verified rate for recovery, but don't continue
            // displaying it as available while the path is backed up.
            self.available = None;
            self.bottleneck = budget.or(delivered.map(|(ack, _)| ack));
            if self.pressure >= 2 {
                // Sustained backpressure supplies the missing evidence that
                // the delivered rate is a bottleneck, not a quiet source.
                self.available = pair.map(|rate| (now, rate, false));
                self.bottleneck = pair.or(self.bottleneck);
            }
            self.state = if self.pressure >= 2 && stalled {
                Stalled
            } else {
                Unstable
            };
            return;
        }

        if clean {
            // TCP continuous measurement spans ordinary traffic (including
            // idle gaps). UDP brackets individual large graphics writes.
            // A median of three independent bursts rejects timer/ACK outliers.
            self.probes.retain(|&(t, _)| fresh(t));
            if let Some(rate) = probe.filter(|_| self.udp) {
                if self.probes.len() == 3 {
                    self.probes.pop_front();
                }
                self.probes.push_back((now, rate));
                if self.probes.len() == 3 {
                    let mut rates = [self.probes[0].1, self.probes[1].1, self.probes[2].1];
                    rates.sort_unstable();
                    if self
                        .available
                        .is_none_or(|(_, old, bound)| !bound || rates[1] >= old)
                    {
                        self.available = Some((now, rates[1], false));
                        self.verified = Some((now, rates[1]));
                    }
                }
            }
            if self.clean >= 2 {
                let floor = pair.max(probe.filter(|_| !self.udp));
                if let Some(rate) = floor {
                    if self.available.is_none_or(|(_, old, _)| rate >= old) {
                        self.available = Some((now, rate, true));
                    }
                    if self.verified.is_none_or(|(_, old)| rate >= old) {
                        self.verified = Some((now, rate));
                    }
                }
            }
        }
        self.state = if stalled {
            // ACK flow control skipped frames, but the queue alone does not
            // establish a bottleneck or justify lowering the estimate.
            Unstable
        } else if matches!(self.state, Unstable | Stalled | Recovering) && self.clean < 2 {
            Recovering
        } else {
            Assessing
        };
    }

    pub(super) fn congested_rate(&self) -> Option<u32> {
        if self.pressure < 2 {
            return None;
        }
        self.available.map(|(_, rate, _)| rate)
    }

    pub(super) fn recovery_limit(&self) -> u32 {
        if self.clean < 2 {
            return 0;
        }
        // An empty queue after cutting the rate does not prove recovery.
        // First confirm a delivery above the last congestion sample.
        if let Some(limit) = self.bottleneck {
            if self.available.is_none_or(|(_, bps, _)| bps <= limit) {
                return 0;
            }
        }
        self.verified
            .filter(|(t, _)| t.elapsed() < FRESH)
            .map_or(0, |(_, bps)| bps)
    }

    pub(super) fn resume_rate(&mut self, current: u32, ceiling: u32, unverified_wan: bool) -> u32 {
        self.previous = None;
        self.clean = 0;
        self.pressure = 0;
        match self.available {
            None if self.bottleneck.is_some() || unverified_wan => current,
            None => ceiling,
            Some((t, bps, _)) if t.elapsed() < FRESH => current.max(bps).min(ceiling),
            Some(_) => current,
        }
    }
}

impl BitrateController {
    pub fn set_video_format(&mut self, width: u32, height: u32, quality: macrdp_encode::Quality) {
        use macrdp_encode::Quality;
        // Desktop-motion baseline from 4K60 high-quality sessions. Scale
        // using the encoder preset ratios; complex frames can raise it.
        let quality_weight = match quality {
            Quality::LowLatency => 0.10,
            Quality::Balanced => 0.20,
            Quality::HighQuality => 0.35,
        };
        let pixels = f64::from(width) * f64::from(height) * f64::from(self.target_fps);
        self.demand_seed =
            (5_400_000.0 * pixels / (3840.0 * 2160.0 * 60.0) * quality_weight / 0.35) as u32;
        self.motion_rates.clear();
    }

    fn demand(&self) -> u32 {
        let rate = if self.motion_rates.len() < 4 {
            self.demand_seed
        } else {
            let mut sorted: Vec<_> = self.motion_rates.iter().copied().collect();
            let index = (9 * sorted.len()).div_ceil(10) - 1;
            *sorted.select_nth_unstable(index).1
        };
        // Even a cursor animation can run at 60 FPS. Never learn the cost
        // of dragging a window down to the cost of that animation.
        rate.max(self.demand_seed).min(self.initial_bitrate)
    }

    pub(super) fn observe_bandwidth(&mut self, clean: bool, pressure: bool, stalled: bool) {
        // Only learn bytes/frame at the configured quality and near the
        // requested cadence. Reducing the encoder target must not make the
        // same congested link appear adequate. IDRs are excluded upstream.
        let seconds = self.last_eval_time.elapsed().as_secs_f64();
        if clean
            && self.current_bitrate == self.initial_bitrate
            && self.dropped == 0
            && self.frames >= 2
            && f64::from(self.frames) >= 0.9 * f64::from(self.target_fps) * seconds
        {
            let rate = (self.frame_bytes as f64 * 8.0 * f64::from(self.target_fps)
                / f64::from(self.frames)) as u32;
            if self.motion_rates.len() == 60 {
                self.motion_rates.pop_front();
            }
            self.motion_rates.push_back(rate);
        }
        self.path
            .observe(clean, pressure, stalled, self.payload_budget);
    }

    pub fn bandwidth_report(&self) -> BandwidthReport {
        use DeliveryState::*;
        let demand_bps = self.demand();
        let state = match (self.path.state, self.path.available) {
            (Assessing, Some((_, rate, _))) if rate >= demand_bps => Healthy,
            (Assessing, Some((_, _, false))) => Tight,
            (state, _) => state,
        };
        let evaluated_at = Instant::now();
        BandwidthReport {
            evaluated_at,
            // Republishing a lower bound must not prolong its lifetime.
            sampled_at: self.path.available.map_or(evaluated_at, |(at, _, _)| at),
            available_bps: self.path.available.map(|(_, bps, _)| bps),
            lower_bound: self.path.available.is_some_and(|(_, _, bound)| bound),
            demand_bps,
            ceiling_bps: self.initial_bitrate,
            target_fps: self.target_fps,
            state,
        }
    }
}
