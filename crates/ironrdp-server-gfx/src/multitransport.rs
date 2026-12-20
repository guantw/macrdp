//! Connection-local reliable transport for the graphics DVC (MS-RDPEMT).
use ironrdp_pdu::rdp::autodetect::{AutoDetectReqPdu, AutoDetectResponse};
use ironrdp_rdpeudp::path::{PathObserver, PathStats};
use ironrdp_rdpeudp_tokio::TunnelMessage;
use ironrdp_server_session::autodetect::{
    request_sub_header, response_from_sub_header, AutoDetectManager, AutoDetectOutcome,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use ironrdp_core::{decode, encode_vec, Encode as _};
use ironrdp_dvc::pdu::{DataFirstPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu};
use ironrdp_pdu::mcs::SendDataIndication;
use ironrdp_pdu::rdp::headers::{
    CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
};
use ironrdp_pdu::rdp::message_channel::ClientMessageChannelPdu;
use ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu;
use ironrdp_pdu::rdp::session_info::{
    InfoData, InfoType, LogonExFlags, LogonInfoExtended, SaveSessionInfoPdu, ServerAutoReconnect,
};
use ironrdp_pdu::x224::X224;
use ironrdp_rdpeudp_tokio::{
    accept_udp, TunnelConfig, UdpAcceptConfig, UdpTransport, UdpTransportError, UdpTransportSender,
};
use ironrdp_svc::SvcMessage;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

#[derive(Debug, Default)]
pub(crate) struct Feedback(pub Mutex<PathStats>);

impl PathObserver for Feedback {
    fn update(&self, sample: PathStats) {
        *self.0.lock().unwrap() = sample;
    }
}

pub(super) fn connection_config(feedback: Arc<Feedback>) -> ironrdp_rdpeudp::ConnectionConfig {
    ironrdp_rdpeudp::ConnectionConfig {
        initial_sequence_number: rand::random(),
        media: Some(feedback),
        keep_alive_interval: Duration::from_secs(4),
        ..Default::default()
    }
}

/// Keep the socket and receive task across desktop reactivation, but never
/// across connections. Dropping a JoinHandle alone would leave the port bound.
#[derive(Default)]
pub(super) struct Driver {
    pending: Option<JoinHandle<Result<UdpTransport, UdpTransportError>>>,
    transport: Option<UdpTransport>,
    pub feedback: Arc<Feedback>,
    pub early: Option<Vec<u8>>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(task) = &self.pending {
            task.abort();
        }
    }
}

pub(super) enum Event {
    Ready(UdpTransportSender),
    Payload(TunnelMessage),
    Closed,
}

impl Driver {
    pub fn start(&mut self, socket: UdpSocket, tls: &TlsAcceptor, request: MultitransportRequestPdu) {
        let config = UdpAcceptConfig {
            tls_config: tls.config().clone(),
            tunnel_config: TunnelConfig {
                request_id: request.request_id,
                security_cookie: request.security_cookie,
            },
            connection_config: connection_config(self.feedback.clone()),
            accept_timeout: Duration::from_secs(15),
        };
        self.pending = Some(tokio::spawn(accept_udp(socket, config)));
    }

    pub async fn next(&mut self) -> Event {
        if let Some(task) = &mut self.pending {
            let result = task.await;
            self.pending = None;
            match result {
                Ok(Ok(transport)) => {
                    let sender = transport.sender();
                    self.transport = Some(transport);
                    return Event::Ready(sender);
                }
                Ok(Err(error)) => warn!(%error, "UDP unavailable, continuing on TCP"),
                Err(error) => warn!(%error, "UDP accept ended, continuing on TCP"),
            }
            return Event::Closed;
        }
        match &mut self.transport {
            Some(tunnel) => tunnel.recv_message().await.map_or(Event::Closed, Event::Payload),
            None => std::future::pending().await,
        }
    }
}

pub(super) struct Probes {
    channel: u16,
    gfx: Arc<Mutex<crate::gfx::GfxState>>,
    epoch: Instant,
    tcp: AutoDetectManager,
    udp: AutoDetectManager,
}

impl Probes {
    pub fn new(channel: u16, gfx: Arc<Mutex<crate::gfx::GfxState>>) -> Self {
        Self {
            channel,
            gfx,
            epoch: Instant::now(),
            tcp: AutoDetectManager::new(),
            udp: AutoDetectManager::new(),
        }
    }

    pub fn tick(&mut self, user: u16) -> Result<Vec<u8>> {
        let ms = self.epoch.elapsed().as_millis() as u64;
        self.tcp.expire_stale_probes(ms, 30_000);
        self.udp.expire_stale_probes(ms, 30_000);
        let mut bytes = Vec::new();
        for request in [
            Some(self.tcp.send_rtt_request(ms)),
            self.tcp.build_bandwidth_measure(),
            self.tcp.build_netchar_result(ms),
        ]
        .into_iter()
        .flatten()
        {
            bytes.extend(encode_vec(&X224(SendDataIndication {
                initiator_id: user,
                channel_id: self.channel,
                user_data: encode_vec(&AutoDetectReqPdu::new(request))?.into(),
            }))?);
        }
        Ok(bytes)
    }

    pub fn bracket(&mut self, len: usize) -> Option<[TunnelMessage; 2]> {
        let start = self
            .udp
            .begin_bandwidth_measure(len, self.epoch.elapsed().as_millis() as u64)?;
        let stop = self.udp.end_bandwidth_measure()?;
        let message = |pdu| {
            Some(TunnelMessage {
                sub_headers: vec![request_sub_header(pdu).ok()?],
                data: Vec::new(),
            })
        };
        Some([message(&start)?, message(&stop)?])
    }

    fn response(&mut self, response: &AutoDetectResponse, udp: bool) {
        let ms = self.epoch.elapsed().as_millis() as u64;
        let manager = if udp { &mut self.udp } else { &mut self.tcp };
        match manager.handle_response(response, ms) {
            AutoDetectOutcome::Rtt(rtt_ms) => debug!(rtt_ms, "TCP RTT probe"),
            AutoDetectOutcome::Bandwidth(Some(kbps)) => {
                let AutoDetectResponse::BandwidthMeasureResults { time_delta_ms, byte_count, .. } = response else { return };
                // The peer times in whole milliseconds. Discard small transfers
                // and measurements where one timer tick exceeds 20% of the span.
                if *byte_count < 10 * 1024 || *time_delta_ms < 5 { return; }
                let mut gfx = self.gfx.lock().unwrap();
                if gfx.udp_graphics() == udp {
                    gfx.transport.probe_bps = Some(kbps.saturating_mul(1000));
                    debug!(target: "macrdp_perf", udp, kbps, time_delta_ms, byte_count, "RDP bandwidth sample");
                }
            }
            _ => {}
        }
    }

    pub fn receive(&mut self, message: &TunnelMessage) {
        for response in message.sub_headers.iter().filter_map(response_from_sub_header) {
            self.response(&response, true);
        }
    }
}

/// One recent route is enough for the single active desktop. Never use the
/// address or the transport history for authentication.
pub(super) struct RouteHistory {
    pub peer: std::net::IpAddr,
    pub at: Instant,
    pub failed: bool,
    pub stats: PathStats,
}

#[derive(Default)]
pub(super) struct VideoPath {
    pub request: Option<(u16, u32)>,
    pub confirmed: Option<bool>,
    pub sender: Option<UdpTransportSender>,
    pub moved: Option<u32>,
    pub can_reconnect: bool,
    pub probes: Option<Probes>,
    favorable_since: Option<Instant>,
    outstanding: Option<(Instant, u64)>,
    pub tcp_rx: Option<Instant>,
    pub degraded: u8,
    pub feedback: Arc<Feedback>,
}

impl VideoPath {
    pub fn on_message(&mut self, channel: u16, payload: &[u8]) -> bool {
        let request = self.request.filter(|(expected, _)| *expected == channel);
        let probes = self.probes.as_mut().filter(|p| p.channel == channel);
        if request.is_none() && probes.is_none() {
            return false;
        }
        match decode(payload) {
            Ok(ClientMessageChannelPdu::MultitransportResponse(response)) => {
                if request.is_some_and(|(_, id)| id == response.request_id) && self.confirmed.is_none() {
                    self.confirmed = Some(response.is_success());
                    debug!(success = response.is_success(), "Multitransport response");
                }
            }
            Ok(ClientMessageChannelPdu::AutoDetectResponse(pdu)) => {
                if let Some(probes) = probes {
                    probes.response(&pdu.response, false);
                }
            }
            Err(error) => debug!(%error, "Ignoring unrecognized message channel PDU"),
        }
        true
    }

    pub fn measured_tcp_ms(&self) -> Option<f64> {
        self.probes.as_ref()?.tcp.snapshot().map(|s| f64::from(s.avg_ms))
    }

    /// Decide at frame boundaries only, before the irreversible Soft-Sync.
    pub fn prefer_tunnel(&mut self, gfx: &crate::gfx::GfxState, previous: Option<&RouteHistory>) -> bool {
        let udp = *self.feedback.0.lock().unwrap();
        let Some(tcp_ms) = self.measured_tcp_ms().or_else(|| gfx.tcp_rtt_ms()) else {
            return false;
        };
        let udp_ms = udp.srtt.as_secs_f64() * 1000.0;
        let history = previous.filter(|h| Some(h.peer) == gfx.peer_addr && h.at.elapsed() < Duration::from_secs(60));
        // A clean local connection has little to gain from a second ordered
        // stream. On a WAN, separating graphics from sound avoids TCP stalls.
        let faster = udp_ms + 2.0 < tcp_ms * 0.85;
        let pressure = gfx.rtt_ewma_ms > tcp_ms + 35.0 || gfx.video_backlogged();
        let impaired = gfx.tcp_loss();
        let similar = udp_ms <= tcp_ms * 1.25 + 2.0;
        let proven = history.is_some_and(|h| {
            !h.failed
                && h.stats.delivered > 0
                && h.stats.srtt <= udp.srtt * 2
                && h.stats.delivery_bps >= gfx.output_bitrate_kbps * 1000
        });
        // An advertised window is a hard ceiling even if the RTT looks good.
        let ceiling = f64::from(udp.peer_packets) * 1024.0 * 8.0 / udp_ms.max(1.0);
        let limited = udp.peer_packets == 0 || gfx.output_bitrate_kbps as f64 > ceiling;
        if udp_ms == 0.0
            || tcp_ms == 0.0
            || udp.timeouts > 0
            || limited
            || history.is_some_and(|h| h.failed)
            || !(faster || (similar && (pressure || impaired || proven || tcp_ms >= 1000.0 / 60.0)))
        {
            self.favorable_since = None;
            return false;
        }
        // Observe multiple frames across at least two RTTs. No sleep on the
        // display path, so graphics remain on TCP throughout the assessment.
        self.favorable_since.get_or_insert_with(Instant::now).elapsed()
            >= (udp.srtt * 2).max(Duration::from_millis(200))
    }

    pub fn stalled(&mut self, gfx: &crate::gfx::GfxState) -> bool {
        if self.sender.is_some() && tracing::enabled!(target: "macrdp_perf", tracing::Level::DEBUG) {
            let udp = *self.feedback.0.lock().unwrap();
            debug!(target: "macrdp_perf", version = udp.version, confirmed = self.confirmed, moved = self.moved.is_some(),
                tcp_ms = self.measured_tcp_ms().or_else(|| gfx.tcp_rtt_ms()),
                udp_ms = udp.srtt.as_secs_f64() * 1000.0, timeouts = udp.timeouts,
                peer_packets = udp.peer_packets, udp_delivered = udp.delivered,
                favorable_ms = self.favorable_since.map(|t| t.elapsed().as_millis() as u64),
                "Graphics paths");
        }
        if self.moved.is_none() {
            return false;
        }
        let s = *self.feedback.0.lock().unwrap();
        let tcp = self.measured_tcp_ms().or_else(|| gfx.tcp_rtt_ms());
        debug!(?tcp, udp = ?s, frame_ms = gfx.rtt_ewma_ms, pending = gfx.pending_acks, "Graphics path");
        if gfx.output_suppressed || gfx.acks_suspended || gfx.pending_acks == 0 || s.bytes_in_flight == 0 {
            self.outstanding = None;
            return false;
        }
        if tcp.is_some_and(|ms| s.srtt.as_secs_f64() * 1000.0 > 2.0 * ms + 30.0) {
            self.degraded = self.degraded.saturating_add(1);
        } else {
            self.degraded = 0;
        }
        let Some((since, _)) = self.outstanding.filter(|(_, n)| *n == s.delivered) else {
            self.outstanding = Some((Instant::now(), s.delivered));
            return false;
        };
        // Require independent TCP progress during the UDP outage. The
        // protocol idle timeout remains authoritative while the client sleeps.
        s.timeouts >= 2
            && since.elapsed() >= Duration::from_secs(2).max(s.srtt * 4)
            && self
                .tcp_rx
                .is_some_and(|t| t > since && t.elapsed() < Duration::from_secs(2))
    }

    // The DVC processor may also emit replies outside the display loop.
    // Migrate only DATA for the selected channel, never DVC control traffic.
    pub async fn route_replies(&self, messages: Vec<SvcMessage>) -> Result<Vec<SvcMessage>> {
        let (Some(id), Some(sender)) = (self.moved, &self.sender) else {
            return Ok(messages);
        };
        let mut tcp = Vec::new();
        for message in messages {
            let bytes = message.encode_unframed_pdu()?;
            if matches!(decode::<DrdynvcServerPdu>(&bytes), Ok(DrdynvcServerPdu::Data(data)) if data.channel_id() == id)
            {
                sender.send(bytes).await.context(Lost)?;
            } else {
                tcp.push(message);
            }
        }
        Ok(tcp)
    }
}

#[derive(Debug)]
pub(super) struct Lost;
impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reliable UDP graphics transport closed after Soft-Sync")
    }
}
impl std::error::Error for Lost {}

pub(super) fn reconnect_packet(cookie: &ServerAutoReconnect, user: u16, io: u16) -> Result<Vec<u8>> {
    let info = SaveSessionInfoPdu {
        info_type: InfoType::LogonExtended,
        info_data: InfoData::LogonExtended(LogonInfoExtended {
            present_fields_flags: LogonExFlags::AUTO_RECONNECT_COOKIE,
            auto_reconnect: Some(cookie.clone()),
            errors_info: None,
        }),
    };
    let header = ShareControlHeader {
        share_id: 0,
        pdu_source: user,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: ShareDataPdu::SaveSessionInfo(info),
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: ironrdp_pdu::rdp::client_info::CompressionType::K8,
        }),
    };
    Ok(encode_vec(&X224(SendDataIndication {
        initiator_id: user,
        channel_id: io,
        user_data: encode_vec(&header)?.into(),
    }))?)
}

/// Each RDPEMT message carries one complete DRDYNVC PDU, without MCS or
/// static-channel headers. The bounded upstream writer provides backpressure.
pub(super) async fn write_frame(
    sender: &UdpTransportSender,
    id: u32,
    data: &[u8],
    probes: Option<[TunnelMessage; 2]>,
) -> Result<usize> {
    let stop = if let Some([start, stop]) = probes {
        sender.send_message(start).await.context(Lost)?;
        Some(stop)
    } else {
        None
    };
    // The default RDPEUDP2 MTU leaves 1089 bytes after packet and ACK
    // overhead. Leave space for TLS, RDPEMT and DATA_FIRST, so the 1590-byte
    // SVC fragment size doesn't consume two send-window slots per message.
    const CHUNK: usize = 1024;
    let total = u32::try_from(data.len())?;
    let mut written = 0;
    for (i, chunk) in data.chunks(CHUNK).enumerate() {
        let header = if i == 0 && data.len() > CHUNK {
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(id, total, Vec::new()))
        } else {
            DrdynvcDataPdu::Data(DataPdu::new(id, Vec::new()))
        };
        let mut bytes = vec![0; header.size() + chunk.len()];
        let offset = ironrdp_core::encode(&header, &mut bytes)?;
        bytes[offset..].copy_from_slice(chunk);
        written += bytes.len();
        sender.send(bytes).await.context(Lost)?;
    }
    if let Some(stop) = stop {
        sender.send_message(stop).await.context(Lost)?;
    }
    Ok(written)
}
