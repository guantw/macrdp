use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ironrdp_core::{decode, impl_as_any};
use ironrdp_pdu::{gcc::ChannelName, PduResult};
use ironrdp_rdpsnd::pdu::{
    AudioFormat, ClientAudioOutputPdu, WaveFormat,
};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServer, RdpsndSvcMessages};
pub use ironrdp_rdpsnd::server::{RdpsndServerHandler, RdpsndServerMessage};
use ironrdp_svc::{SvcMessage, SvcProcessor, SvcServerProcessor};

use crate::gfx::GfxState;
use crate::timing::{host_ms, Timings};
use crate::ServerEventSender;

pub trait SoundServerFactory: ServerEventSender {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler>;

    fn build_audio_input(&self) -> Option<Box<dyn AudioInputSink>> {
        None
    }
}

/// Receives interleaved 16-bit little-endian PCM for a single remote session.
pub trait AudioInputSink: Send {
    fn write(&mut self, sample_rate: u32, channels: u16, samples: &[u8]);
    fn close(&mut self);
}

#[derive(Debug)]
struct Backend {
    inner: Box<dyn RdpsndServerHandler>,
    gfx: Arc<std::sync::Mutex<GfxState>>,
    batch_limit: Arc<OnceLock<usize>>,
}

impl RdpsndServerHandler for Backend {
    fn get_formats(&self) -> &[AudioFormat] { self.inner.get_formats() }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        self.inner.choose_format(common)
    }

    fn start(&mut self, selected: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        self.inner.start(selected)?;
        let format = selected.format();
        self.gfx.lock().unwrap().audio_active = true;
        // Preserve the four PCM packets per batch. Short ADPCM blocks
        // need more packets to cover the same 80 ms of audio.
        let batch_limit = if format.format == WaveFormat::ADPCM {
            (format.n_avg_bytes_per_sec as usize * 80)
                .div_ceil(1000 * usize::from(format.n_block_align.max(1))).max(4)
        } else {
            4
        };
        let _ = self.batch_limit.set(batch_limit);
        Ok(())
    }

    fn stop(&mut self) { self.inner.stop(); }
}

#[derive(Debug, Clone, Copy)]
struct PendingWave {
    sent: Instant,
    timestamp: u16,
    capture_age: Option<Duration>,
    confirmed: bool,
}

#[derive(Debug, Default)]
struct OutputStats {
    capture: Timings,
    queue: Timings,
    write: Timings,
    first: Timings,
    later: Timings,
    first_hold: Timings,
    later_hold: Timings,
    capture_to_first: Timings,
    capture_to_later: Timings,
    expired: u32,
    dropped: u32,
}

#[derive(Debug)]
pub(crate) struct AudioOutputChannel {
    pub inner: RdpsndServer,
    batch_limit: Arc<OnceLock<usize>>,
    next_block: u8,
    pending: Box<[Option<PendingWave>; 256]>,
    since: Instant,
    stats: OutputStats,
}

impl AudioOutputChannel {
    pub fn new(backend: Box<dyn RdpsndServerHandler>, gfx: Arc<std::sync::Mutex<GfxState>>) -> Self {
        let batch_limit = Arc::new(OnceLock::new());
        Self {
            inner: RdpsndServer::new(Box::new(Backend { inner: backend, gfx, batch_limit: batch_limit.clone() })),
            batch_limit,
            next_block: 0,
            pending: Box::new([None; 256]),
            since: Instant::now(),
            stats: OutputStats::default(),
        }
    }

    pub fn accept_wave(&mut self, count: usize) -> bool {
        let limit = self.batch_limit.get().copied().unwrap_or(4);
        if count >= limit {
            self.stats.dropped += 1;
            return false;
        }
        true
    }

    pub fn wave(&mut self, data: Vec<u8>, ts: u32, ready: Option<Instant>) -> PduResult<RdpsndSvcMessages> {
        let now = Instant::now();
        let messages = self.inner.wave(data, ts)?;
        let block_no = self.next_block;
        self.next_block = block_no.wrapping_add(1);
        if tracing::enabled!(target: "macrdp_perf", tracing::Level::DEBUG) {
            let timestamp = ts as u16;
            let capture_age = (ts != 0).then(|| {
                let age = (host_ms() as u32).wrapping_sub(ts) as i32;
                Duration::from_millis(age.max(0) as u64)
            });
            let pending = PendingWave { sent: now, timestamp, capture_age, confirmed: false };
            if self.pending[usize::from(block_no)].replace(pending).is_some_and(|w| !w.confirmed) {
                self.stats.expired += 1;
            }
            if let Some(ready) = ready {
                self.stats.queue.add(now.duration_since(ready));
            }
            if let Some(age) = capture_age {
                self.stats.capture.add(age);
            }
        }
        Ok(messages)
    }

    pub fn written(&mut self, elapsed: Duration) {
        let s = &mut self.stats;
        s.write.add(elapsed);
        if self.since.elapsed() >= Duration::from_secs(5) {
            tracing::debug!(target: "macrdp_perf",
                "Audio output p50/p95/max, capture to dispatch {}, ready queue {}, write {}, first confirm {} (client hold {}), later confirm {} (client hold {}), {} expired, {} batch drops",
                s.capture.report(), s.queue.report(), s.write.report(), s.first.report(),
                s.first_hold.report(), s.later.report(), s.later_hold.report(), s.expired, s.dropped,
            );
            tracing::debug!(target: "macrdp_perf",
                "Audio capture to confirm p50/p95/max, first {}, later {}",
                s.capture_to_first.report(), s.capture_to_later.report());
            self.since = Instant::now();
            s.expired = 0;
            s.dropped = 0;
        }
    }

    fn confirm(&mut self, block: u8, timestamp: u16) {
        let Some(wave) = self.pending[usize::from(block)].as_mut() else { return };
        let elapsed = wave.sent.elapsed();
        // The client adds its holding time modulo 2^16. A late confirm
        // from a previous use of this slot must not confirm a newer packet.
        let held = Duration::from_millis(u64::from(timestamp.wrapping_sub(wave.timestamp)));
        if held > elapsed + Duration::from_millis(1) { return; }
        if let Some(age) = wave.capture_age {
            let timings = if wave.confirmed { &mut self.stats.capture_to_later } else { &mut self.stats.capture_to_first };
            timings.add(age + elapsed);
        }
        if wave.confirmed {
            self.stats.later.add(elapsed);
            self.stats.later_hold.add(held);
        } else {
            self.stats.first.add(elapsed);
            self.stats.first_hold.add(held);
            wave.confirmed = true;
        }
    }
}

impl_as_any!(AudioOutputChannel);
impl SvcServerProcessor for AudioOutputChannel {}

impl SvcProcessor for AudioOutputChannel {
    fn channel_name(&self) -> ChannelName { self.inner.channel_name() }
    fn start(&mut self) -> PduResult<Vec<SvcMessage>> { self.inner.start() }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let reply = self.inner.process(payload)?;
        const SNDC_WAVECONFIRM: u8 = 0x05;
        if payload.first() == Some(&SNDC_WAVECONFIRM) && tracing::enabled!(target: "macrdp_perf", tracing::Level::DEBUG) {
            if let Ok(ClientAudioOutputPdu::WaveConfirm(ack)) = decode(payload) {
                self.confirm(ack.block_no, ack.timestamp);
            }
        }
        Ok(reply)
    }
}
