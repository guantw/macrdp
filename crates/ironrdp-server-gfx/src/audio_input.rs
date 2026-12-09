use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    sink: Box<dyn AudioInputSink>,
    peer: Option<Socket>,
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
                for index in 0..first_word.unwrap() {
                    let Ok(format) = AudioFormat::decode(&mut formats) else {
                        break;
                    };
                    if !c.formats.contains(&format) {
                        continue;
                    }
                    reply.push(OPEN);
                    reply.extend_from_slice(&(format.n_samples_per_sec / 50).to_le_bytes());
                    reply.extend_from_slice(&index.to_le_bytes());
                    reply.extend(encode_vec(&format).map_err(|e| ironrdp_pdu::encode_err!(e))?);
                    c.state = State::Opening { index, format };
                    break;
                }
                if reply.is_empty() {
                    c.state = State::Closed;
                }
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
            (State::Streaming(format), DATA)
                if !body.is_empty() && body.len() % usize::from(format.n_block_align) == 0 =>
            {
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
                c.sink
                    .write(format.n_samples_per_sec, format.n_channels, body);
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
            id: None,
            state: State::Closed,
            formats,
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
        DrdynvcDataPdu,
    };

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
        send(vec![
            FORMATS, 1, 0, 0, 0, 27, 0, 0, 0, 1, 0, 1, 0, 0x80, 0xbb, 0, 0, 0, 0x77, 1, 0, 2, 0,
            16, 0, 0, 0,
        ]);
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
        let result = received.lock().unwrap();
        assert_eq!(result.samples, [42, 0, 84, 0]);
        assert_eq!(result.closes, 1);
    }
}
