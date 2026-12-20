//! Reliable UDP path feedback and optional media pacing.
use crate::{MonotonicInstant as Instant, send_window::SendWindow};
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::time::Duration;

#[derive(Debug, Clone, Copy, Default)]
pub struct PathStats {
    pub version: u16,
    pub srtt: Duration,
    pub baseline: Duration,
    pub bytes_in_flight: u64,
    pub delivered: u64,
    pub delivery_bps: u64,
    pub retransmits: u64,
    pub reordered: u64,
    pub spurious: u64,
    pub timeouts: u32,
    pub window: u64,
    pub peer_packets: u32,
}

pub trait PathObserver: core::fmt::Debug + Send + Sync {
    fn update(&self, sample: PathStats);
}

#[derive(Debug, Clone)]
pub(crate) struct MediaPath {
    observer: Arc<dyn PathObserver>,
    pub stats: PathStats,
    round: Instant,
    delivered: u64,
    repaired: u64,
    loss_permille: u64,
    queued: bool,
    threshold: u64,
    high: u64,
    recent: VecDeque<(u64, Instant)>,
    gap: Option<(u64, Instant)>,
    credit: u64,
    last_send: Instant,
    pub pace_at: Option<Instant>,
}

const MTU: u64 = 1232;

impl PathStats {
    fn minimum_window(&self) -> u64 {
        if self.version < 3 { 2 * MTU } else { 8 * MTU }
    }
}

impl MediaPath {
    pub fn new(observer: Arc<dyn PathObserver>, now: Instant, rtt: Duration) -> Self {
        Self {
            observer,
            stats: PathStats {
                version: 3,
                window: 32 * MTU,
                baseline: rtt,
                srtt: rtt,
                ..Default::default()
            },
            round: now,
            delivered: 0,
            repaired: 0,
            loss_permille: 0,
            queued: false,
            threshold: 3,
            high: 0,
            recent: VecDeque::new(),
            gap: None,
            credit: 4 * MTU,
            last_send: now,
            pace_at: None,
        }
    }

    pub fn publish(&mut self, window: &SendWindow) {
        self.stats.bytes_in_flight = window.bytes_in_flight();
        self.observer.update(self.stats);
    }

    // Sample only newly delivered data. Averaging over at least one flight
    // avoids treating an ACK train as an instantaneous capacity estimate.
    pub fn ack(&mut self, now: Instant, bytes: u64, rtt: Duration, variance: Duration) {
        let s = &mut self.stats;
        s.delivered += bytes;
        s.timeouts = 0;
        s.srtt = rtt;
        if s.baseline.is_zero() || (!rtt.is_zero() && rtt < s.baseline) {
            s.baseline = rtt;
        }
        let elapsed = now.duration_since(self.round);
        if elapsed < rtt.max(Duration::from_millis(20)) {
            return;
        }
        let delivered = s.delivered - self.delivered;
        let repairs = s.retransmits - self.repaired;
        self.delivered = s.delivered;
        self.repaired = s.retransmits;
        self.round = now;
        let rate = delivered * 8000 / elapsed.as_millis() as u64;
        s.delivery_bps = if s.delivery_bps == 0 {
            rate
        } else {
            (3 * s.delivery_bps + rate) / 4
        };
        let bdp = s.delivery_bps * s.baseline.as_millis() as u64 / 8000;
        let loss = (repairs * 1000 / (delivered / MTU).max(1)).min(1000);
        let burst = repairs >= 3 && loss >= 100 && loss > self.loss_permille + 50;
        self.loss_permille = (7 * self.loss_permille + loss) / 8;
        let queue = rtt.saturating_sub(s.baseline);
        let queued = queue > Duration::from_millis(15).max(s.baseline / 2).max(variance * 4);
        if burst || (queued && self.queued) {
            s.window = (s.window * 7 / 10).max(s.minimum_window());
        } else if !queued {
            // Keep headroom for bursts, while probing beyond the current BDP.
            let probe = (delivered / 8).max(MTU);
            s.window = (s.window + probe).min((2 * bdp + 8 * MTU).max(32 * MTU));
        }
        // Legacy peers can advertise zero, then reopen without ACKing
        // another byte. Their packet limit is enforced by SendWindow itself.
        if s.version >= 3 {
            s.window = s.window.min(u64::from(s.peer_packets) * MTU);
        }
        self.queued = queued;
        if self.threshold > 3 && repairs == 0 && self.recent.is_empty() {
            self.threshold -= 1;
        }
    }

    // An ACK after AckOfAcks can cover an abandoned sequence even if the
    // original never arrived. Only a receipt too early for that round trip
    // is evidence of a spurious repair.
    pub fn received(&mut self, seq: u64, now: Instant) {
        let grace = self.stats.baseline / 2;
        while self
            .recent
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) >= grace)
        {
            self.recent.pop_front();
        }
        if let Some(i) = self.recent.iter().position(|&(s, _)| s == seq) {
            self.recent.remove(i);
            self.stats.spurious += 1;
            self.threshold = (self.threshold * 2).min(128);
        }
    }

    pub fn detect(&mut self, window: &SendWindow, now: Instant) -> Vec<u64> {
        let mut lost = Vec::new();
        let first = window.lowest_unacknowledged();
        if let Some((seq, _)) = self.gap.filter(|(seq, _)| *seq < first) {
            self.stats.reordered += 1;
            self.threshold = self.threshold.max(self.high.saturating_sub(seq) + 1).min(128);
            self.gap = None;
        }
        let Some(high) = window.highest_acked_data_seq() else {
            self.gap = None;
            return lost;
        };
        self.high = high;
        // A short reorder window also protects the first out-of-order burst.
        // Arm a timer even for a short tail with fewer than three later ACKs.
        let grace = (self.stats.srtt / 8).clamp(Duration::from_millis(2), Duration::from_millis(8));
        let delay = if high - first >= self.threshold {
            grace
        } else {
            grace * 2
        };
        let deadline = self.gap.map_or(now + delay, |(_, t)| t.min(now + delay));
        self.gap = Some((first, deadline));
        if now >= deadline {
            for e in window.pending_entries().take_while(|e| e.data_seq < high) {
                lost.push(e.data_seq);
                if self.recent.len() == 128 {
                    self.recent.pop_front();
                }
                self.recent.push_back((e.data_seq, now));
            }
            self.gap = None;
        }
        lost
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pace_at.into_iter().chain(self.gap.map(|(_, t)| t)).min()
    }

    // Use one token budget for both repairs and new data. A repair gets
    // priority, but it cannot bypass pacing or the receiver's window.
    pub fn ready(&mut self, now: Instant) -> bool {
        let ms = now.duration_since(self.last_send).as_millis() as u64;
        let rate = (2 * self.stats.window / (self.stats.srtt.as_millis() as u64).max(1)).max(1);
        self.credit = (self.credit + ms * rate).min((rate * 3).max(4 * MTU));
        self.last_send = now;
        self.pace_at = (self.credit < MTU).then(|| now + Duration::from_millis(1));
        self.pace_at.is_none()
    }

    pub fn sent(&mut self, bytes: usize, repair: bool) {
        self.credit = self.credit.saturating_sub(bytes as u64);
        self.stats.retransmits += u64::from(repair);
    }

    pub fn timeout(&mut self) {
        self.stats.timeouts += 1;
        self.stats.window = (self.stats.window / 2).max(self.stats.minimum_window());
        self.gap = None;
    }

    pub fn congestion_notification(&mut self) {
        self.stats.window = (self.stats.window / 2).max(self.stats.minimum_window());
        self.credit = self.credit.min(MTU);
    }
}

#[test]
fn reordered_burst_heals_but_a_missing_tail_is_repaired_before_rto() {
    #[derive(Debug)]
    struct Sink;
    impl PathObserver for Sink {
        fn update(&self, _: PathStats) {}
    }

    let at = Instant::from_millis;
    let mut path = MediaPath::new(Arc::new(Sink), at(0), Duration::from_millis(40));
    let mut window = SendWindow::new(1, 1, 6);
    for _ in 1..=6 {
        window.push(alloc::vec![1], at(0)).unwrap();
    }
    for seq in [2, 3, 4] {
        window.mark_received(seq);
    }
    assert!(path.detect(&window, at(40)).is_empty());
    window.mark_received(1);
    assert!(path.detect(&window, at(43)).is_empty());
    assert!(path.deadline().is_none());

    // Only one later packet, so a packet-count threshold alone would wait
    // for the full retransmission timeout.
    window.mark_received(6);
    assert!(path.detect(&window, at(44)).is_empty());
    let wake = path.deadline().unwrap();
    assert!(wake < at(100));
    assert_eq!(path.detect(&window, wake), [5]);
}
