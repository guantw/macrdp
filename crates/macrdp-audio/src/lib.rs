pub mod converter;
mod microphone;
pub use microphone::run_microphone_helper;

use std::fmt;

use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler};
use ironrdp_server::{ServerEvent, SoundServerFactory, ServerEventSender};
use macrdp_capture::AudioFrame;
use tokio::sync::mpsc;

/// Emit 20 ms of PCM per wave.
async fn audio_loop(
    mut audio_rx: mpsc::Receiver<AudioFrame>,
    event_sender: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
    format: AudioFormat,
) {
    let channels = format.n_channels;
    let sample_rate = format.n_samples_per_sec;
    let block_frames = (sample_rate as usize / 50).max(1);
    let frame_size_interleaved = block_frames * usize::from(channels);
    let mut samples = Vec::new();
    let mut packet_ms = 0;
    // Keep the fractional sample across capture callbacks (e.g. 48 kHz to 44.1 kHz).
    let mut phase = 0u32;
    let mut sum = [0.0f32; 2];

    tracing::info!(
        frame_size_interleaved,
        "Audio loop started ({}Hz, {}ch)",
        sample_rate,
        channels
    );

    while let Some(frame) = audio_rx.recv().await {
        // A block may straddle two callbacks. Preserve its first sample's
        // time, then anchor subsequent blocks to the new capture timestamp.
        let carried = samples.len() / usize::from(channels);
        if carried == 0 {
            packet_ms = frame.timestamp_ms;
        }
        if frame.channels == channels && frame.sample_rate == sample_rate {
            if samples.is_empty() {
                // The usual SCK callback already contains a complete PCM packet.
                samples = frame.data;
            } else {
                samples.extend(frame.data);
            }
        } else {
            // SCK supplies mono or stereo. Average each output sample over the
            // corresponding input interval, then mix stereo down for a mono client.
            for input in frame.data.chunks_exact(usize::from(frame.channels)) {
                let mut remaining = sample_rate;
                while remaining > 0 {
                    let weight = remaining.min(frame.sample_rate - phase);
                    sum[0] += input[0] * weight as f32;
                    sum[1] += *input.last().unwrap() * weight as f32;
                    remaining -= weight;
                    phase += weight;
                    if phase == frame.sample_rate {
                        let left = sum[0] / phase as f32;
                        let right = sum[1] / phase as f32;
                        if channels == 1 {
                            samples.push((left + right) * 0.5);
                        } else {
                            samples.extend([left, right]);
                            samples.resize(samples.len() + usize::from(channels - 2), 0.);
                        }
                        phase = 0;
                        sum = [0.0; 2];
                    }
                }
            }
        }

        let packets = samples.chunks_exact(frame_size_interleaved);
        let consumed = samples.len() - packets.remainder().len();
        for (i, chunk) in packets.enumerate() {
            let wave_data = converter::AudioConverter::float32_to_s16le(chunk);
            let wave = ServerEvent::AudioWave {
                data: wave_data, timestamp: packet_ms as u32, ready: std::time::Instant::now(),
            };
            if event_sender.send(wave).is_err() {
                return;
            }
            let offset = (i + 1) * block_frames - carried;
            packet_ms = frame.timestamp_ms + offset as u64 * 1000 / u64::from(sample_rate);
        }
        samples.drain(..consumed);
    }
    tracing::info!("Audio loop ended");
}

/// Formats are offered in preference order. The result indexes the server list.
pub fn find_matching_format(server_formats: &[AudioFormat], client_formats: &[AudioFormat]) -> Option<usize> {
    server_formats.iter().position(|f| client_formats.iter().any(|c| f.matches_for_negotiation(c)))
}

pub struct MacAudioHandler {
    formats: Vec<AudioFormat>,
    selected_format: Option<usize>,
    stream: Option<(mpsc::Receiver<AudioFrame>, mpsc::UnboundedSender<ServerEvent>)>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl fmt::Debug for MacAudioHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacAudioHandler")
            .field("selected_format", &self.selected_format)
            .finish_non_exhaustive()
    }
}

impl MacAudioHandler {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let mut formats = Vec::new();
        formats.push(AudioFormat {
            format: WaveFormat::PCM,
            n_channels: channels,
            n_samples_per_sec: sample_rate,
            n_avg_bytes_per_sec: sample_rate * u32::from(channels) * 2,
            n_block_align: channels * 2,
            bits_per_sample: 16,
            data: None,
        });

        Self { formats, selected_format: None, stream: None, task: None }
    }
}

impl RdpsndServerHandler for MacAudioHandler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, selected: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        let format = selected.format();
        if let Some((mut rx, sender)) = self.stream.take() {
            // Capture can already be running during training. Pre-training
            // callbacks never belonged to the negotiated stream.
            for _ in 0..rx.len() { let _ = rx.try_recv(); }
            self.task = Some(tokio::spawn(audio_loop(rx, sender, format.clone())));
        }
        self.selected_format = self.formats.iter().position(|f| f == format);
        tracing::info!("Audio started (format {:?}, block {} bytes)", format.format, format.n_block_align);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(task) = self.task.take() { task.abort(); }
        tracing::info!("Audio stopped");
        self.selected_format = None;
    }
}

/// Shared audio sender that can be swapped on each connection.
/// Display reads the current sender; AudioFactory replaces it with a fresh one per connection.
pub type SharedAudioTx = std::sync::Arc<std::sync::Mutex<Option<mpsc::Sender<AudioFrame>>>>;

/// Create a shared audio sender slot for use by both MacDisplay and MacAudioFactory.
pub fn new_shared_audio_tx() -> SharedAudioTx {
    std::sync::Arc::new(std::sync::Mutex::new(None))
}

/// Factory that creates MacAudioHandler instances.
/// Creates a fresh audio channel for each connection so the server survives reconnects.
pub struct MacAudioFactory {
    shared_tx: SharedAudioTx,
    event_sender: Option<tokio::sync::mpsc::UnboundedSender<ServerEvent>>,
    sample_rate: u32,
    channels: u16,
}

impl MacAudioFactory {
    pub fn new(shared_tx: SharedAudioTx, sample_rate: u32, channels: u16) -> Self {
        Self {
            shared_tx,
            event_sender: None,
            sample_rate,
            channels,
        }
    }
}

impl SoundServerFactory for MacAudioFactory {
    fn build_audio_input(&self) -> Option<Box<dyn ironrdp_server::AudioInputSink>> {
        Some(microphone::input())
    }

    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        let sender = self.event_sender.clone()
            .expect("event sender not set");

        // Create a fresh channel for this connection
        let (tx, rx) = mpsc::channel::<AudioFrame>(32);
        // Store the new sender so the display capturer uses it
        *self.shared_tx.lock().unwrap() = Some(tx);

        let mut handler = MacAudioHandler::new(self.sample_rate, self.channels);
        handler.stream = Some((rx, sender));
        Box::new(handler)
    }
}

impl ServerEventSender for MacAudioFactory {
    fn set_sender(&mut self, sender: tokio::sync::mpsc::UnboundedSender<ServerEvent>) {
        self.event_sender = Some(sender);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_48k_stereo() -> AudioFormat {
        AudioFormat {
            format: WaveFormat::PCM,
            n_channels: 2,
            n_samples_per_sec: 48000,
            n_avg_bytes_per_sec: 192000,
            n_block_align: 4,
            bits_per_sample: 16,
            data: None,
        }
    }

    #[tokio::test]
    async fn captured_stereo_matches_configured_mono_rate_across_callbacks() {
        let (audio_tx, audio_rx) = mpsc::channel(3);
        let (events, mut output) = mpsc::unbounded_channel();
        for (count, timestamp_ms) in [(511, 100), (449, 110), (960, 380)] {
            audio_tx.send(AudioFrame {
                data: [1., -1.].repeat(count), channels: 2, sample_rate: 48000,
                num_samples: count, timestamp_ms,
            }).await.unwrap();
        }
        drop(audio_tx);
        audio_loop(audio_rx, events, MacAudioHandler::new(44100, 1).formats.remove(0)).await;
        let Some(ServerEvent::AudioWave { data, timestamp: 100, .. }) = output.recv().await
            else { panic!("expected one 20 ms PCM packet"); };
        assert_eq!(data, vec![0; 882 * 2]);
        assert!(matches!(output.recv().await,
            Some(ServerEvent::AudioWave { timestamp: 380, .. })));
        assert!(output.recv().await.is_none());
    }

    #[test]
    fn match_format_pcm_found() {
        let server_formats = vec![pcm_48k_stereo()];
        let client_formats = vec![pcm_48k_stereo()];
        let result = find_matching_format(&server_formats, &client_formats);
        assert_eq!(result, Some(0));
    }

    #[test]
    fn match_format_no_match() {
        let server_formats = vec![pcm_48k_stereo()];
        let client_formats = vec![AudioFormat {
            format: WaveFormat::PCM,
            n_channels: 1,
            n_samples_per_sec: 44100,
            n_avg_bytes_per_sec: 88200,
            n_block_align: 2,
            bits_per_sample: 16,
            data: None,
        }];
        let result = find_matching_format(&server_formats, &client_formats);
        assert_eq!(result, None);
    }
}
