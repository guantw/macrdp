pub use ironrdp_rdpsnd::server::{RdpsndServerHandler, RdpsndServerMessage};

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
