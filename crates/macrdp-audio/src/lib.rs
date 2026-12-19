pub mod converter;
mod microphone;
pub use microphone::run_microphone_helper;

use std::collections::VecDeque;
use std::fmt;

use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{RdpsndServerHandler, RdpsndServerMessage};
use ironrdp_server::{ServerEvent, SoundServerFactory, ServerEventSender};
use macrdp_capture::AudioFrame;
use tokio::sync::mpsc;

/// Audio processing loop: receives AudioFrames from SCK, converts to S16LE,
/// and sends RdpsndServerMessage::Wave events.
async fn audio_loop(
    mut audio_rx: mpsc::Receiver<AudioFrame>,
    event_sender: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
    frame_size_interleaved: usize,
    channels: u16,
    sample_rate: u32,
) {
    let mut ring_buffer: VecDeque<f32> = VecDeque::with_capacity(frame_size_interleaved * 4);
    let mut base_timestamp_ms: Option<u64> = None;
    let mut samples_sent: u64 = 0;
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
        if base_timestamp_ms.is_none() {
            base_timestamp_ms = Some(frame.timestamp_ms);
        }
        if frame.channels == channels && frame.sample_rate == sample_rate {
            ring_buffer.extend(frame.data);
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
                            ring_buffer.push_back((left + right) * 0.5);
                        } else {
                            ring_buffer.extend([left, right]);
                            ring_buffer.resize(ring_buffer.len() + usize::from(channels - 2), 0.);
                        }
                        phase = 0;
                        sum = [0.0; 2];
                    }
                }
            }
        }

        while ring_buffer.len() >= frame_size_interleaved {
            let chunk: Vec<f32> = ring_buffer.drain(..frame_size_interleaved).collect();
            let wave_data = converter::AudioConverter::float32_to_s16le(&chunk);

            let samples_per_ch = frame_size_interleaved / channels as usize;
            let offset_ms = (samples_sent * 1000) / sample_rate as u64;
            let ts = base_timestamp_ms.unwrap_or(0) + offset_ms;

            let _ = event_sender.send(ServerEvent::Rdpsnd(
                RdpsndServerMessage::Wave(wave_data, ts as u32),
            ));

            samples_sent += samples_per_ch as u64;
        }
    }
    tracing::info!("Audio loop ended");
}

/// Find best matching server format index given client's supported formats.
pub fn find_matching_format(
    server_formats: &[AudioFormat],
    client_formats: &[AudioFormat],
) -> Option<usize> {
    for (idx, server_fmt) in server_formats.iter().enumerate().rev() {
        for client_fmt in client_formats {
            if server_fmt.format == client_fmt.format
                && server_fmt.n_samples_per_sec == client_fmt.n_samples_per_sec
                && server_fmt.n_channels == client_fmt.n_channels
                && server_fmt.bits_per_sample == client_fmt.bits_per_sample
            {
                return Some(idx);
            }
        }
    }
    None
}

pub struct MacAudioHandler {
    formats: Vec<AudioFormat>,
    selected_format: Option<usize>,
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
        let formats = vec![
            AudioFormat {
                format: WaveFormat::PCM,
                n_channels: channels,
                n_samples_per_sec: sample_rate,
                n_avg_bytes_per_sec: sample_rate * (channels as u32) * 2,
                n_block_align: channels * 2,
                bits_per_sample: 16,
                data: None,
            },
        ];

        Self {
            formats,
            selected_format: None,
        }
    }
}

impl RdpsndServerHandler for MacAudioHandler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn start(&mut self, client_format: &ironrdp_rdpsnd::pdu::ClientAudioFormatPdu) -> Option<u16> {
        let idx = find_matching_format(&self.formats, &client_format.formats)?;
        self.selected_format = Some(idx);
        tracing::info!(format_idx = idx, "Audio started");
        Some(idx as u16)
    }

    fn stop(&mut self) {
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

        let channels = self.channels;
        let sample_rate = self.sample_rate;
        // 20ms frame: sample_rate/50 samples per channel * channels
        let frame_size_interleaved = (sample_rate as usize / 50).max(1) * channels as usize;

        // Create a fresh channel for this connection
        let (tx, rx) = mpsc::channel::<AudioFrame>(32);
        // Store the new sender so the display capturer uses it
        *self.shared_tx.lock().unwrap() = Some(tx);

        tokio::spawn(audio_loop(rx, sender, frame_size_interleaved, channels, sample_rate));

        Box::new(MacAudioHandler::new(sample_rate, channels))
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
        let (audio_tx, audio_rx) = mpsc::channel(2);
        let (events, mut output) = mpsc::unbounded_channel();
        for count in [511, 449] {
            audio_tx.send(AudioFrame {
                data: [1., -1.].repeat(count), channels: 2, sample_rate: 48000,
                num_samples: count, timestamp_ms: 100,
            }).await.unwrap();
        }
        drop(audio_tx);
        audio_loop(audio_rx, events, 882, 1, 44100).await;
        let Some(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(data, 100))) = output.recv().await
            else { panic!("expected one 20 ms PCM packet"); };
        assert_eq!(data, vec![0; 882 * 2]);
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
