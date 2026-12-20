use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_core::{
    decode, encode_vec, impl_as_any, Decode, Encode, EncodeResult, ReadCursor, WriteCursor,
};
use ironrdp_dvc::pdu::DrdynvcClientPdu;
use ironrdp_dvc::{DrdynvcServer, DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::{gcc::ChannelName, PduResult};
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_svc::{CompressionCondition, SvcMessage, SvcProcessor, SvcServerProcessor};
use socket2::{Socket, TcpKeepalive};

use crate::AudioInputSink;

struct ControlPdu(Vec<u8>);

impl Encode for ControlPdu {
    fn name(&self) -> &'static str {
        "AudioInputControl"
    }
    fn size(&self) -> usize {
        self.0.len()
    }
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        self.0.encode(dst)
    }
}

impl DvcEncode for ControlPdu {}

// MS-RDPEAI message identifiers. PCM uses the same WAVEFORMATEX as RDPSND.
const VERSION: u8 = 1;
const FORMATS: u8 = 2;
const OPEN: u8 = 3;
const OPEN_REPLY: u8 = 4;
const DATA: u8 = 6;
const FORMAT_CHANGE: u8 = 7;

// Ten milliseconds on the 48 kHz wire, independent of the capture rate.
const MONO_48K_FRAMES: u32 = 480;

#[derive(Default)]
struct InputRecovery {
    alternatives: Vec<(u32, AudioFormat)>,
    pending: Option<(u32, AudioFormat)>,
    first: Option<Instant>,
    packets: u32,
    bytes: u64,
    // The virtual device stays open at 48 kHz mono while the wire format changes.
    previous: Option<i32>,
    phase: u32,
    mono: Vec<u8>,
}

impl InputRecovery {
    fn observe(&mut self, format: &AudioFormat, bytes: usize, now: Instant) -> Option<u32> {
        let expected = MONO_48K_FRAMES * u32::from(format.n_block_align);
        if self.first.is_none() && bytes != expected as usize {
            tracing::warn!(
                expected_bytes = expected,
                received_bytes = bytes,
                rate = format.n_samples_per_sec,
                channels = format.n_channels,
                alternatives = self.alternatives.len(),
                "First remote microphone packet differs from the requested size"
            );
        }
        let elapsed = now.duration_since(*self.first.get_or_insert(now));
        if self.pending.is_some() || self.alternatives.is_empty() {
            return None;
        }
        // A short packet alone is harmless if the client sends more often.
        if bytes >= expected as usize {
            self.alternatives.clear();
            return None;
        }
        self.packets += 1;
        self.bytes += bytes as u64;
        if self.packets < 32 || elapsed < Duration::from_millis(400) {
            return None;
        }
        let bytes_per_second = self.bytes as f64 / elapsed.as_secs_f64();
        if bytes_per_second >= f64::from(format.n_avg_bytes_per_sec) * 0.75 {
            self.alternatives.clear();
            return None;
        }
        let (index, next) = self.alternatives.pop()?;
        tracing::warn!(
            expected_bytes = expected,
            received_bytes = bytes,
            bytes_per_second,
            rate = next.n_samples_per_sec,
            channels = next.n_channels,
            "Remote microphone is undersupplied, requesting another negotiated PCM format"
        );
        self.pending = Some((index, next));
        Some(index)
    }

    fn convert(&mut self, format: &AudioFormat, data: &[u8]) -> &[u8] {
        self.mono.clear();
        for frame in data.chunks_exact(usize::from(format.n_block_align)) {
            let mut sample = i32::from(i16::from_le_bytes([frame[0], frame[1]]));
            if format.n_channels == 2 {
                sample = (sample + i32::from(i16::from_le_bytes([frame[2], frame[3]]))) / 2;
            }
            // Carry both interpolation endpoints and fractional time across packets.
            let last = self.previous.replace(sample).unwrap_or(sample);
            while self.phase < 48_000 {
                let weight = self.phase as i32;
                let value = (last * (48_000 - weight) + sample * weight) / 48_000;
                self.mono.extend_from_slice(&(value as i16).to_le_bytes());
                self.phase += format.n_samples_per_sec;
            }
            self.phase -= 48_000;
        }
        &self.mono
    }
}

enum State {
    Version,
    Formats,
    Opening { index: u32, format: AudioFormat },
    Confirmed(AudioFormat),
    Streaming(AudioFormat),
    Closed,
}

struct Channel {
    id: Option<u32>,
    state: State,
    formats: Vec<AudioFormat>,
    recovery: Option<InputRecovery>,
    sink: Box<dyn AudioInputSink>,
    peer: Option<Socket>,
    last_packet: Option<Instant>,
    report_start: Instant,
    intervals: crate::timing::Timings,
}

impl Channel {
    fn close(&mut self) {
        if self.id.take().is_some() {
            self.state = State::Closed;
            self.sink.close();
        }
    }
}

#[derive(Clone)]
struct InputChannel(Arc<Mutex<Channel>>);
impl_as_any!(InputChannel);

impl DvcProcessor for InputChannel {
    fn channel_name(&self) -> &str {
        "AUDIO_INPUT"
    }

    fn start(&mut self, id: u32) -> PduResult<Vec<DvcMessage>> {
        let mut c = self.0.lock().unwrap();
        c.id = Some(id);
        c.state = State::Version;
        c.recovery = None;
        c.last_packet = None;
        c.report_start = Instant::now();
        c.intervals = Default::default();
        Ok(vec![Box::new(ControlPdu(vec![VERSION, 1, 0, 0, 0]))])
    }

    fn process(&mut self, _id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let Some((&kind, body)) = payload.split_first() else {
            return Ok(Vec::new());
        };
        let c = &mut *self.0.lock().unwrap();
        let first_word = body
            .get(..4)
            .map(|v| u32::from_le_bytes(v.try_into().unwrap()));
        let mut reply = Vec::new();
        match (&c.state, kind) {
            (State::Version, VERSION) if first_word.is_some_and(|v| v >= 1) => {
                reply.push(FORMATS);
                reply.extend_from_slice(&(c.formats.len() as u32).to_le_bytes());
                reply.extend_from_slice(&0u32.to_le_bytes()); // ignored in the server offer
                for format in &c.formats {
                    reply.extend(encode_vec(format).map_err(|e| ironrdp_pdu::encode_err!(e))?);
                }
                c.state = State::Formats;
            }
            (State::Formats, FORMATS) if body.len() >= 8 => {
                let mut formats = ReadCursor::new(&body[8..]);
                let mut accepted = (0..first_word.unwrap())
                    .map_while(|index| AudioFormat::decode(&mut formats).ok().map(|f| (index, f)))
                    .filter(|(_, f)| c.formats.contains(f));
                let Some((index, format)) = accepted.next() else {
                    c.state = State::Closed;
                    return Ok(Vec::new());
                };
                let mut capture = &format;
                let frames = if (format.n_samples_per_sec, format.n_channels) == (48_000, 1) {
                    // Keep the client's indices, including any unsupported formats it skipped.
                    let mut alternatives: Vec<_> = accepted.filter(|(_, f)| f != &format).collect();
                    alternatives.sort_by_key(|(_, f)| match (f.n_samples_per_sec, f.n_channels) {
                        (44_100, 2) => 4,
                        (48_000, 2) => 3,
                        (44_100, 1) => 2,
                        (16_000, 1) => 1,
                        _ => 0,
                    });
                    let recovery = c.recovery.insert(InputRecovery {
                        alternatives,
                        ..Default::default()
                    });
                    // Some Windows clients send only 261 mono frames per 10 ms
                    // when asked to capture at 48 kHz mono. OPEN can request
                    // 44.1 kHz stereo capture while keeping the mono wire index.
                    if let Some((_, stereo)) = recovery
                        .alternatives
                        .iter()
                        .find(|(_, f)| (f.n_samples_per_sec, f.n_channels) == (44_100, 2))
                    {
                        capture = stereo;
                    }
                    capture.n_samples_per_sec / 100
                } else {
                    format.n_samples_per_sec / 50
                };
                reply.push(OPEN);
                reply.extend_from_slice(&frames.to_le_bytes());
                reply.extend_from_slice(&index.to_le_bytes());
                reply.extend(encode_vec(capture).map_err(|e| ironrdp_pdu::encode_err!(e))?);
                c.state = State::Opening { index, format };
            }
            (State::Opening { index, format }, FORMAT_CHANGE) if first_word == Some(*index) => {
                c.state = State::Confirmed(format.clone());
            }
            (State::Confirmed(format), OPEN_REPLY)
                if first_word.is_some_and(|v| (v as i32) >= 0) =>
            {
                c.state = State::Streaming(format.clone());
            }
            (State::Opening { .. } | State::Confirmed(_), OPEN_REPLY) => {
                tracing::debug!(?first_word, "Remote microphone did not open");
                c.state = State::Closed;
            }
            (State::Streaming(_), FORMAT_CHANGE) => {
                if let Some(recovery) = &mut c.recovery {
                    if let Some((_, format)) =
                        recovery.pending.take_if(|(i, _)| Some(*i) == first_word)
                    {
                        c.state = State::Streaming(format);
                        *recovery = InputRecovery {
                            alternatives: std::mem::take(&mut recovery.alternatives),
                            ..Default::default()
                        };
                    }
                }
            }
            (State::Streaming(format), DATA)
                if !body.is_empty() && body.len() % usize::from(format.n_block_align) == 0 =>
            {
                if tracing::enabled!(target: "macrdp_perf", tracing::Level::DEBUG) {
                    let now = Instant::now();
                    if let Some(last) = c.last_packet.replace(now) {
                        c.intervals.add(now.duration_since(last));
                    } else {
                        tracing::debug!(target: "macrdp_perf", "Microphone channel open to first PCM {} ms", c.report_start.elapsed().as_millis());
                    }
                    if now.duration_since(c.report_start) >= Duration::from_secs(5) {
                        tracing::debug!(target: "macrdp_perf", "Microphone receive interval p50/p95/max {}", c.intervals.report());
                        c.report_start = now;
                    }
                }
                // Silence is valid. Let TCP detect a lost peer even when the desktop is idle.
                if let Some(peer) = c.peer.take() {
                    let result = peer.keepalive().and_then(|already_enabled| {
                        if already_enabled {
                            return Ok(());
                        }
                        peer.set_tcp_keepalive(
                            &TcpKeepalive::new()
                                .with_time(Duration::from_secs(5))
                                .with_interval(Duration::from_secs(2))
                                .with_retries(3),
                        )
                    });
                    if let Err(error) = result {
                        tracing::warn!(%error, "Could not enable TCP keepalive for the remote microphone");
                    }
                }
                if let Some(recovery) = &mut c.recovery {
                    if let Some(index) = recovery.observe(format, body.len(), Instant::now()) {
                        reply.push(FORMAT_CHANGE);
                        reply.extend_from_slice(&index.to_le_bytes());
                    }
                    // MS-RDPEAI keeps the old format until the client confirms the change.
                    let pcm = if (format.n_samples_per_sec, format.n_channels) == (48_000, 1) {
                        body
                    } else {
                        recovery.convert(format, body)
                    };
                    c.sink.write(48_000, 1, pcm);
                } else {
                    c.sink
                        .write(format.n_samples_per_sec, format.n_channels, body);
                }
            }
            _ => {}
        }
        Ok(if reply.is_empty() {
            Vec::new()
        } else {
            vec![Box::new(ControlPdu(reply))]
        })
    }

    fn close(&mut self, id: u32) {
        let mut c = self.0.lock().unwrap();
        if c.id == Some(id) {
            c.close();
        }
    }
}

impl DvcServerProcessor for InputChannel {}

/// The transport handles fragmentation. Its current version does not notify
/// a dynamic channel when only that channel closes, so forward that event.
pub(crate) struct AudioInputDvc {
    transport: DrdynvcServer,
    input: InputChannel,
}

impl AudioInputDvc {
    pub(crate) fn close_input(&self) {
        let mut channel = self.input.0.lock().unwrap();
        channel.close();
        channel.peer = None;
    }

    pub(crate) fn new(
        transport: DrdynvcServer,
        input: Box<dyn AudioInputSink>,
        peer: Option<Socket>,
    ) -> Self {
        let formats = [48_000, 44_100, 16_000]
            .into_iter()
            .flat_map(|rate| {
                [1, 2].map(|channels| AudioFormat {
                    format: WaveFormat::PCM,
                    n_channels: channels,
                    n_samples_per_sec: rate,
                    n_avg_bytes_per_sec: rate * u32::from(channels) * 2,
                    n_block_align: channels * 2,
                    bits_per_sample: 16,
                    data: None,
                })
            })
            .collect();
        let input = InputChannel(Arc::new(Mutex::new(Channel {
            last_packet: None,
            report_start: Instant::now(),
            intervals: Default::default(),
            id: None,
            state: State::Closed,
            formats,
            recovery: None,
            sink: input,
            peer,
        })));
        Self {
            transport: transport.with_dynamic_channel(input.clone()),
            input,
        }
    }
}

impl_as_any!(AudioInputDvc);
impl std::fmt::Debug for AudioInputDvc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.transport.fmt(f)
    }
}

impl SvcProcessor for AudioInputDvc {
    fn channel_name(&self) -> ChannelName {
        self.transport.channel_name()
    }
    fn compression_condition(&self) -> CompressionCondition {
        self.transport.compression_condition()
    }
    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.transport.start()
    }
    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let response = self.transport.process(payload)?;
        // Only decode a CLOSE command a second time, never graphics or audio data.
        if payload.first().is_some_and(|header| header >> 4 == 4) {
            if let Ok(DrdynvcClientPdu::Close(close)) = decode(payload) {
                self.input.close(close.channel_id());
            }
        }
        Ok(response)
    }
}

impl SvcServerProcessor for AudioInputDvc {}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_dvc::pdu::{
        CapabilitiesResponsePdu, CapsVersion, ClosePdu, CreateResponsePdu, CreationStatus, DataPdu,
        DrdynvcDataPdu, DrdynvcServerPdu,
    };
    use ironrdp_pdu::rdp::vc::ChannelPduHeader;
    use ironrdp_svc::StaticVirtualChannel;

    #[test]
    fn short_packets_only_trigger_recovery_when_audio_falls_behind() {
        let mono = AudioFormat {
            format: WaveFormat::PCM,
            n_channels: 1,
            n_samples_per_sec: 48_000,
            n_avg_bytes_per_sec: 96_000,
            n_block_align: 2,
            bits_per_sample: 16,
            data: None,
        };
        let stereo = AudioFormat {
            n_channels: 2,
            n_samples_per_sec: 44_100,
            n_avg_bytes_per_sec: 176_400,
            n_block_align: 4,
            ..mono.clone()
        };
        let start = Instant::now();
        for (interval, expected) in [(5, None), (10, Some(2))] {
            let mut recovery = InputRecovery {
                alternatives: vec![(2, stereo.clone())],
                ..Default::default()
            };
            let request = (0..100).find_map(|i| {
                recovery.observe(&mono, 522, start + Duration::from_millis(interval * i))
            });
            assert_eq!(request, expected);
        }
        // Two unequal packets must still give exactly 10 ms of mono output.
        let mut recovery = InputRecovery::default();
        let data = [0, 64, 0, 32].repeat(441);
        let mut output = recovery.convert(&stereo, &data[..400]).to_vec();
        output.extend_from_slice(recovery.convert(&stereo, &data[400..]));
        assert_eq!(output, [0, 48].repeat(480));
    }

    #[test]
    fn only_negotiated_pcm_reaches_input_and_channel_close_releases_it() {
        #[derive(Default)]
        struct Received {
            samples: Vec<u8>,
            closes: usize,
        }
        struct Recorder(Arc<Mutex<Received>>);
        impl AudioInputSink for Recorder {
            fn write(&mut self, rate: u32, channels: u16, data: &[u8]) {
                assert_eq!((rate, channels), (48_000, 1));
                self.0.lock().unwrap().samples.extend_from_slice(data);
            }
            fn close(&mut self) {
                self.0.lock().unwrap().closes += 1;
            }
        }

        let received = Arc::new(Mutex::new(Received::default()));
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let peer = Socket::from(stream);
        peer.set_keepalive(false).unwrap();
        let mut svc = AudioInputDvc::new(
            DrdynvcServer::new(),
            Box::new(Recorder(received.clone())),
            Some(peer.try_clone().unwrap()),
        );
        svc.start().unwrap();
        svc.process(
            &encode_vec(&DrdynvcClientPdu::Capabilities(
                CapabilitiesResponsePdu::new(CapsVersion::V1),
            ))
            .unwrap(),
        )
        .unwrap();
        svc.process(
            &encode_vec(&DrdynvcClientPdu::Create(CreateResponsePdu::new(
                0,
                CreationStatus::OK,
            )))
            .unwrap(),
        )
        .unwrap();
        let mut send = |payload| {
            svc.process(
                &encode_vec(&DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
                    0, payload,
                ))))
                .unwrap(),
            )
            .unwrap()
        };
        send(vec![VERSION, 1, 0, 0, 0]);
        // One 48 kHz mono PCM WAVEFORMATEX, as sent by a recording client.
        let mut formats = vec![
            FORMATS, 1, 0, 0, 0, 27, 0, 0, 0, 1, 0, 1, 0, 0x80, 0xbb, 0, 0, 0, 0x77, 1, 0, 2, 0,
            16, 0, 0, 0,
        ];
        let open = send(formats.clone());
        let chunks = StaticVirtualChannel::chunkify(open).unwrap();
        let mut cursor = ReadCursor::new(chunks[0].filled());
        ChannelPduHeader::decode(&mut cursor).unwrap();
        let DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(pdu)) =
            DrdynvcServerPdu::decode(&mut cursor).unwrap()
        else {
            panic!("expected audio input OPEN");
        };
        let mut open = ReadCursor::new(pdu.data());
        assert_eq!(open.read_u8(), OPEN);
        assert_eq!(open.read_u32(), 480);
        assert_eq!(open.read_u32(), 0);
        assert_eq!(open.remaining(), &formats[9..]);
        send(vec![DATA, 10, 0]); // before the device has opened
        send(vec![FORMAT_CHANGE, 0, 0, 0, 0]);
        send(vec![OPEN_REPLY, 0, 0, 0, 0]);
        send(vec![DATA]);
        assert!(received.lock().unwrap().samples.is_empty());
        assert!(!peer.keepalive().unwrap());
        send(vec![DATA, 42, 0, 84, 0]);
        assert!(peer.keepalive().unwrap());
        svc.process(&encode_vec(&DrdynvcClientPdu::Close(ClosePdu::new(0))).unwrap())
            .unwrap();
        assert_eq!(received.lock().unwrap().closes, 1);
        svc.close_input();

        // On reconnect the client offers 44.1 kHz stereo capture.
        // The wire index and incoming samples remain 48 kHz mono.
        let mut input = svc.input;
        input.start(1).unwrap();
        input.process(1, &[VERSION, 1, 0, 0, 0]).unwrap();
        let stereo = [
            1, 0, 2, 0, 0x44, 0xac, 0, 0, 0x10, 0xb1, 2, 0, 4, 0, 16, 0, 0, 0,
        ];
        formats[1] = 2;
        formats[5] = 45;
        formats.extend(stereo);
        let reply = input.process(1, &formats).unwrap();
        let bytes = encode_vec(reply[0].as_ref()).unwrap();
        let mut open = ReadCursor::new(&bytes);
        assert_eq!(open.read_u8(), OPEN);
        assert_eq!(open.read_u32(), 441);
        assert_eq!(open.read_u32(), 0);
        assert_eq!(open.remaining(), stereo);
        input.process(1, &[FORMAT_CHANGE, 0, 0, 0, 0]).unwrap();
        input.process(1, &[OPEN_REPLY, 0, 0, 0, 0]).unwrap();
        input.process(1, &[DATA, 21, 0]).unwrap();
        let result = received.lock().unwrap();
        assert_eq!(result.samples, [42, 0, 84, 0, 21, 0]);
        assert_eq!(result.closes, 1);
    }
}
