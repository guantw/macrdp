use super::{BandwidthReport, DeliveryState};
use std::time::Instant;

/// Session-local assessment for observers. Never feeds the rate controller.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryQuality {
    #[default]
    Connected,
    Good,
    Variable,
    Limited,
    Poor,
}

#[derive(Debug, Default)]
pub struct DeliveryHistory {
    pub quality: DeliveryQuality,
    pub idle: bool,
    /// Last usable rate, whether it was a lower bound, and when it was measured.
    pub reference: Option<(u32, bool, Instant)>,
    active: bool,
    stalls: u32,
    pressure: bool,
    previous_stall: bool,
    previous_shortfall: bool,
    stable: u8,
}

impl DeliveryHistory {
    /// A clear second half of a tick must not hide pressure in the first half.
    pub fn record_window(&mut self, stalled: bool, pressure: bool) {
        self.active = true;
        self.stalls += u32::from(stalled);
        self.pressure |= pressure;
    }

    /// Advance only on the one-second metrics tick. Opening a window or polling
    /// a snapshot cannot advance the recovery counter.
    pub fn sample(
        &mut self,
        report: BandwidthReport,
        frames: u32,
        pending: u32,
        delay_ms: f64,
        now: Instant,
    ) {
        use DeliveryQuality::*;
        let active = std::mem::take(&mut self.active);
        let stalls = std::mem::take(&mut self.stalls);
        let pressure = std::mem::take(&mut self.pressure);
        self.idle = !active && frames == 0 && pending == 0 && self.quality != Connected;
        if self.idle || (!active && frames == 0 && self.quality == Connected) {
            return;
        }

        if let Some(rate) = report.available_bps {
            // A quiet interval can raise a proven floor, but cannot disprove
            // higher capacity. Never renew the timestamp on a repeated value.
            if !report.lower_bound || self.reference.is_none_or(|(old, _, _)| rate > old) {
                self.reference = Some((rate, report.lower_bound, report.sampled_at));
            }
        }

        let stalled = stalls > 0;
        let shortfall = report.state == DeliveryState::Tight
            && now.duration_since(report.sampled_at) < BandwidthReport::FRESH;
        let delayed = delay_ms > 2000.0 / f64::from(report.target_fps.max(1));
        let blocked = frames == 0 && pending > 0;
        // A blocked TCP write also stops the controller's sampling windows.
        // Missing windows don't clear an outage while ACKs are outstanding.
        let stopped =
            blocked && (stalled || (self.previous_stall && delayed) || self.quality == Poor);
        let warning =
            pressure || blocked || stalls >= 2 || (stalled && (delayed || self.previous_stall));
        let limited = shortfall && self.previous_shortfall;
        self.previous_stall = stalled;
        self.previous_shortfall = shortfall;
        // If ACKs stop, the last measured RTT and capacity can still look
        // excellent. No output despite repeated skips is a delivery failure.
        if (active && report.state == DeliveryState::Stalled) || stopped {
            self.quality = Poor;
            self.stable = 0;
        } else if warning || limited {
            self.quality = if warning { Variable } else { Limited };
            self.stable = 0;
        } else if matches!(self.quality, Poor | Variable | Limited) {
            self.stable = if stalled || shortfall {
                0
            } else {
                self.stable + 1
            };
            self.quality = if self.stable >= 3 {
                Good
            } else if shortfall {
                Limited
            } else {
                Variable
            };
        } else {
            self.quality = Good;
        }
    }
}
