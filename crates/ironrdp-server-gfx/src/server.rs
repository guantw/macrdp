use core::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context as _, Result};
use ironrdp_acceptor::{
    Acceptor, AcceptorResult, BeginResult, ConnectionSetupHandler, ConnectorError, ConnectorErrorExt as _,
    ConnectorResult, CredentialOrigin, DesktopSize, ReceivedCredentials,
};
use ironrdp_async::Framed;
use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_cliprdr::pdu::{ClipboardPdu, FileContentsRequest, FormatDataRequest, FormatList, OwnedFileContentsResponse};
use ironrdp_core::{decode, encode_vec, impl_as_any};
use ironrdp_displaycontrol::pdu::DisplayControlCapabilities;
use ironrdp_displaycontrol::server::DisplayControlServer;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent};
use ironrdp_pdu::input::InputEventPdu;
use ironrdp_pdu::mcs::{SendDataIndication, SendDataRequest};
use ironrdp_pdu::rdp::capability_sets::{BitmapCodecs, CapabilitySet, CmdFlags, CodecProperty, GeneralExtraFlags};
pub use ironrdp_pdu::rdp::client_info::Credentials;
use ironrdp_pdu::rdp::headers::{ServerDeactivateAll, ShareControlPdu};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{decode_err, mcs, nego, rdp, Action, PduResult};
use ironrdp_svc::{server_encode_svc_messages, StaticChannelId, StaticChannelSet, SvcProcessor};
use ironrdp_tokio::{split_tokio_framed, unsplit_tokio_framed, FramedRead, FramedWrite, TokioFramed};
use rdpsnd::server::RdpsndServerMessage;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, trace, warn};
use {ironrdp_dvc as dvc, ironrdp_rdpsnd as rdpsnd};

use crate::audio_input::AudioInputDvc;
use crate::clipboard::{clipboard_message, ClipboardChannel, CliprdrServerFactory};
use crate::display::{DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates};
use crate::encoder::{UpdateEncoder, UpdateEncoderCodecs};
use crate::gfx::{GfxHandler, GfxState};
use crate::handler::RdpServerInputHandler;
use crate::multitransport::{self as udp, Driver, VideoPath};
use ironrdp_pdu::gcc::MultiTransportFlags;
use ironrdp_pdu::rdp::session_info::ServerAutoReconnect;
use ironrdp_rdpeudp_tokio::UdpTransportSender;
use tokio::net::UdpSocket;
use crate::sound::AudioOutputChannel;
use crate::{builder, capabilities, SoundServerFactory};

#[derive(Clone)]
pub struct RdpServerOptions {
    pub addr: SocketAddr,
    pub security: RdpServerSecurity,
    pub codecs: BitmapCodecs,
}

impl RdpServerOptions {
    fn has_image_remote_fx(&self) -> bool {
        self.codecs
            .0
            .iter()
            .any(|codec| matches!(codec.property, CodecProperty::ImageRemoteFx(_)))
    }

    fn has_remote_fx(&self) -> bool {
        self.codecs
            .0
            .iter()
            .any(|codec| matches!(codec.property, CodecProperty::RemoteFx(_)))
    }

    #[cfg(feature = "qoi")]
    fn has_qoi(&self) -> bool {
        self.codecs
            .0
            .iter()
            .any(|codec| matches!(codec.property, CodecProperty::Qoi))
    }

    #[cfg(feature = "qoiz")]
    fn has_qoiz(&self) -> bool {
        self.codecs
            .0
            .iter()
            .any(|codec| matches!(codec.property, CodecProperty::QoiZ))
    }
}

#[derive(Clone)]
pub enum RdpServerSecurity {
    None,
    Tls(TlsAcceptor),
    /// Used for both hybrid + hybrid-ex.
    Hybrid((TlsAcceptor, Vec<u8>)),
}

impl RdpServerSecurity {
    pub fn flag(&self) -> nego::SecurityProtocol {
        match self {
            RdpServerSecurity::None => nego::SecurityProtocol::empty(),
            RdpServerSecurity::Tls(_) => nego::SecurityProtocol::SSL,
            // Advertise HYBRID + HYBRID_EX + SSL so the acceptor can negotiate
            // down to TLS-only if the client doesn't support NLA
            RdpServerSecurity::Hybrid(_) => {
                nego::SecurityProtocol::HYBRID
                    | nego::SecurityProtocol::HYBRID_EX
                    | nego::SecurityProtocol::SSL
            }
        }
    }
}

// The server has one local account. Windows may supply the client PC
// as its domain. Check both local fields exactly before capability exchange.
struct LocalAccount<'a>(Option<&'a Credentials>);

#[async_trait::async_trait(?Send)]
impl ConnectionSetupHandler for LocalAccount<'_> {
    async fn handle_credentials(&mut self, received: Option<ReceivedCredentials>) -> ConnectorResult<()> {
        if let Some(received) = received {
            match received.origin {
                CredentialOrigin::CredSspDelegated => return Ok(()),
                CredentialOrigin::ClientInfo => {
                    if self.0.is_some_and(|expected| {
                        expected.username == received.credentials.username
                            && expected.password == received.credentials.password
                    }) {
                        return Ok(());
                    }
                }
            }
        }
        Err(ConnectorError::general("invalid credentials"))
    }
}

struct AInputHandler {
    handler: Arc<std::sync::Mutex<Box<dyn RdpServerInputHandler>>>,
}

impl_as_any!(AInputHandler);

impl dvc::DvcProcessor for AInputHandler {
    fn channel_name(&self) -> &str {
        ironrdp_ainput::CHANNEL_NAME
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<dvc::DvcMessage>> {
        use ironrdp_ainput::{ServerPdu, VersionPdu};

        let pdu = ServerPdu::Version(VersionPdu::default());

        Ok(vec![Box::new(pdu)])
    }

    fn close(&mut self, _channel_id: u32) {}

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<dvc::DvcMessage>> {
        use ironrdp_ainput::ClientPdu;

        match decode(payload).map_err(|e| decode_err!(e))? {
            ClientPdu::Mouse(pdu) => {
                // Process in wire order, before a subsequent release or session teardown.
                let mut handler = self.handler.lock().unwrap();
                let (x, y) = (pdu.x, pdu.y);
                if pdu.flags.contains(ironrdp_ainput::MouseEventFlags::REL) {
                    handler.mouse_relative(pdu.into(), x, y);
                } else if let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) {
                    handler.mouse_at(pdu.into(), x, y);
                } else {
                    handler.mouse(pdu.into());
                }
            }
        }

        Ok(Vec::new())
    }
}

impl dvc::DvcServerProcessor for AInputHandler {}

/// RDP Server
///
/// A server is created to listen for connections.
/// After the connection sequence is finalized using the provided security mechanism, the server can:
///  - receive display updates from a [`RdpServerDisplay`] and forward them to the client
///  - receive input events from a client and forward them to an [`RdpServerInputHandler`]
///
/// # Example
///
/// ```
/// use ironrdp_server::{RdpServer, RdpServerInputHandler, RdpServerDisplay, RdpServerDisplayUpdates};
///
///# use anyhow::Result;
///# use ironrdp_server::{DisplayUpdate, DesktopSize, KeyboardEvent, MouseEvent};
///# use tokio_rustls::TlsAcceptor;
///# struct NoopInputHandler;
///# impl RdpServerInputHandler for NoopInputHandler {
///#     fn keyboard(&mut self, _: KeyboardEvent) {}
///#     fn mouse(&mut self, _: MouseEvent) {}
///# }
///# struct NoopDisplay;
///# #[async_trait::async_trait]
///# impl RdpServerDisplay for NoopDisplay {
///#     async fn size(&mut self) -> DesktopSize {
///#         todo!()
///#     }
///#     async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
///#         todo!()
///#     }
///# }
///# async fn stub() -> Result<()> {
/// fn make_tls_acceptor() -> TlsAcceptor {
///    /* snip */
///#    todo!()
/// }
///
/// fn make_input_handler() -> impl RdpServerInputHandler {
///    /* snip */
///#    NoopInputHandler
/// }
///
/// fn make_display_handler() -> impl RdpServerDisplay {
///    /* snip */
///#    NoopDisplay
/// }
///
/// let tls_acceptor = make_tls_acceptor();
/// let input_handler = make_input_handler();
/// let display_handler = make_display_handler();
///
/// let mut server = RdpServer::builder()
///     .with_addr(([127, 0, 0, 1], 3389))
///     .with_tls(tls_acceptor)
///     .with_input_handler(input_handler)
///     .with_display_handler(display_handler)
///     .build();
///
/// server.run().await;
/// Ok(())
///# }
/// ```
pub struct RdpServer {
    opts: RdpServerOptions,
    // FIXME: replace with a channel and poll/process the handler?
    handler: Arc<std::sync::Mutex<Box<dyn RdpServerInputHandler>>>,
    display: Arc<Mutex<Box<dyn RdpServerDisplay>>>,
    static_channels: StaticChannelSet,
    sound_factory: Option<Box<dyn SoundServerFactory>>,
    cliprdr_factory: Option<Box<dyn CliprdrServerFactory>>,
    sound_receiver: Option<Arc<Mutex<mpsc::UnboundedReceiver<ServerEvent>>>>,
    ev_sender: mpsc::UnboundedSender<ServerEvent>,
    ev_receiver: Arc<Mutex<mpsc::UnboundedReceiver<ServerEvent>>>,
    creds: Option<Credentials>,
    local_addr: Option<SocketAddr>,
    gfx_state: Arc<std::sync::Mutex<GfxState>>,
    gfx_enabled: bool,
    udp_enabled: bool,
    prefer_udp: bool,
    history: Option<udp::RouteHistory>,
    video: VideoPath,
    reconnect_cookie: Option<ServerAutoReconnect>,
    tcp_retry_peer: Option<std::net::IpAddr>,
}

#[derive(Debug)]
pub enum ServerEvent {
    Quit(String),
    Clipboard(ClipboardMessage),
    ClipboardFileContents(OwnedFileContentsResponse),
    ClipboardFileLock,
    ClipboardFileContentsRequest(FileContentsRequest),
    ClipboardFileUnlock,
    Rdpsnd(RdpsndServerMessage),
    AudioWave { data: Vec<u8>, timestamp: u32, ready: std::time::Instant },
    SetCredentials(Credentials),
    GetLocalAddr(oneshot::Sender<Option<SocketAddr>>),
}

pub trait ServerEventSender {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>);
}

impl ServerEvent {
    pub fn create_channel() -> (mpsc::UnboundedSender<Self>, mpsc::UnboundedReceiver<Self>) {
        mpsc::unbounded_channel()
    }
}

#[derive(Debug, PartialEq)]
enum RunState {
    Continue,
    Disconnect,
    DeactivationReactivation { desktop_size: DesktopSize },
}

impl RdpServer {
    pub fn new(
        opts: RdpServerOptions,
        handler: Box<dyn RdpServerInputHandler>,
        display: Box<dyn RdpServerDisplay>,
        sound_factory: Option<Box<dyn SoundServerFactory>>,
        mut cliprdr_factory: Option<Box<dyn CliprdrServerFactory>>,
    ) -> Self {
        let (ev_sender, ev_receiver) = ServerEvent::create_channel();
        if let Some(cliprdr) = cliprdr_factory.as_mut() {
            cliprdr.set_sender(ev_sender.clone());
        }
        Self {
            opts,
            handler: Arc::new(std::sync::Mutex::new(handler)),
            display: Arc::new(Mutex::new(display)),
            static_channels: StaticChannelSet::new(),
            sound_factory,
            sound_receiver: None,
            cliprdr_factory,
            ev_sender,
            ev_receiver: Arc::new(Mutex::new(ev_receiver)),
            creds: None,
            local_addr: None,
            gfx_state: Arc::new(std::sync::Mutex::new(GfxState::new(0, 0, false))),
            gfx_enabled: true,
            udp_enabled: true,
            prefer_udp: false,
            history: None,
            video: VideoPath::default(),
            reconnect_cookie: None,
            tcp_retry_peer: None,
        }
    }

    /// Set the GFX state (call before run() to share state with display)
    pub fn set_gfx_state(&mut self, state: Arc<std::sync::Mutex<GfxState>>) {
        self.gfx_state = state;
    }

    /// Get a reference to the GFX state
    pub fn gfx_state(&self) -> &Arc<std::sync::Mutex<GfxState>> {
        &self.gfx_state
    }

    /// Allow the negotiated graphics tunnel. TCP remains available.
    pub fn set_udp_enabled(&mut self, enabled: bool) {
        self.udp_enabled = enabled;
    }

    /// Skip automatic quality selection, never the protocol or retry checks.
    pub fn set_prefer_udp(&mut self, prefer_udp: bool) {
        self.prefer_udp = prefer_udp;
    }

    /// Enable or disable GFX H.264 channel
    pub fn set_gfx_enabled(&mut self, enabled: bool) {
        self.gfx_enabled = enabled;
    }

    pub fn builder() -> builder::RdpServerBuilder<builder::WantsAddr> {
        builder::RdpServerBuilder::new()
    }

    pub fn event_sender(&self) -> &mpsc::UnboundedSender<ServerEvent> {
        &self.ev_sender
    }

    fn attach_channels(&mut self, acceptor: &mut Acceptor, stream: &TcpStream) {
        if let Some(cliprdr_factory) = self.cliprdr_factory.as_deref() {
            let backend = cliprdr_factory.build_cliprdr_backend();

            acceptor.attach_static_channel(ClipboardChannel::new(backend));
        }

        if let Some(factory) = self.sound_factory.as_deref_mut() {
            // An encoded wave belongs to this connection's negotiated format.
            // Never drain a previous client's waves into a new session.
            let (tx, rx) = ServerEvent::create_channel();
            factory.set_sender(tx);
            self.sound_receiver = Some(Arc::new(Mutex::new(rx)));
            let backend = factory.build_backend();

            acceptor.attach_static_channel(AudioOutputChannel::new(backend, Arc::clone(&self.gfx_state)));
        }

        let caps = DisplayControlCapabilities::new(1, 3840, 2400).expect("valid display bounds");
        let mut dvc = dvc::DrdynvcServer::new()
            .with_dynamic_channel(AInputHandler {
                handler: Arc::clone(&self.handler),
            })
            .with_dynamic_channel(DisplayControlServer::new(caps));

        // Only register GFX channel if GFX frame sending is enabled
        if self.gfx_enabled {
            let gfx_handler = GfxHandler::new(Arc::clone(&self.gfx_state));
            dvc = dvc.with_dynamic_channel(gfx_handler);
            debug!("GFX channel registered");
        }

        if let Some(input) = self.sound_factory.as_ref().and_then(|f| f.build_audio_input()) {
            let peer = socket2::SockRef::from(stream)
                .try_clone()
                .inspect_err(|error| warn!(%error, "Could not monitor the remote microphone connection"))
                .ok();
            acceptor.attach_static_channel(AudioInputDvc::new(dvc, input, peer));
        } else {
            acceptor.attach_static_channel(dvc);
        }
    }

    pub async fn run_connection(&mut self, stream: TcpStream) -> Result<()> {
        self.video = VideoPath::default();
        let result = self.run_connection_inner(stream).await;
        let lost = result.as_ref().is_err_and(|err| err.is::<udp::Lost>());
        let peer = self.gfx_state.lock().unwrap().peer_addr;
        if let Some(peer) = peer.filter(|_| self.video.moved.is_some()) {
            self.history = Some(udp::RouteHistory {
                peer, at: std::time::Instant::now(),
                failed: lost || self.video.degraded >= 3,
                stats: *self.video.feedback.0.lock().unwrap(),
            });
        }
        if lost {
            // Soft-Sync cannot be undone in this session. Leave the listener
            // available for a fresh authenticated connection on TCP.
            self.tcp_retry_peer = peer;
            warn!("UDP graphics interrupted, next connection from this client will use TCP");
        }
        self.video = VideoPath::default();
        self.finish_connection().await;
        result
    }

    /// Finish cleanup after a connection ends or the owner cancels `run()`.
    /// The connection future must be dropped before calling this method.
    pub async fn finish_connection(&self) {
        self.gfx_state.lock().unwrap().transport_closed();
        if let Some(audio) = self.static_channels
            .get_by_type::<AudioInputDvc>()
            .and_then(|channel| channel.channel_processor_downcast_ref::<AudioInputDvc>())
        {
            audio.close_input();
        }
        self.release_inputs().await;
        self.display.lock().await.connection_closed().await;
    }

    /// Also called when the owner cancels the server during an active connection.
    pub async fn release_inputs(&self) {
        self.handler.lock().unwrap().release_all();
    }

    async fn run_connection_inner(&mut self, stream: TcpStream) -> Result<()> {
        let local_addr = stream.local_addr()?;
        let peer_ip = stream.peer_addr().map(|addr| addr.ip()).ok();
        // Keep the metrics descriptor local to this future. Cancellation must
        // close it even when the shared graphics state outlives the connection.
        #[cfg(target_os = "macos")]
        let metrics_fd = {
            use std::os::fd::AsFd;
            stream.as_fd().try_clone_to_owned().ok().map(Arc::new)
        };
        // SVC chunks are only 1600 bytes; Nagle would batch them and add latency to every frame.
        if let Err(e) = stream.set_nodelay(true) {
            warn!("Failed to set TCP_NODELAY: {e}");
        }
        // Reset per-session GFX state for the new connection; size, avc444_enabled and all
        // hot-updated fields (bitrate/cursor/encoder/chroma/resolution) survive the reset.
        let pending_resolution = {
            let mut gs = self.gfx_state.lock().unwrap();
            gs.reset_session();
            gs.peer_addr = peer_ip;
            #[cfg(target_os = "macos")]
            if let Some(fd) = &metrics_fd {
                gs.metrics_fd = Arc::downgrade(fd);
            }
            gs.resolution.take()
        };

        self.display.lock().await.prepare_connection();

        // Apply hot-updated resolution for this new connection
        if let Some(ref res) = pending_resolution {
            info!(%res, "Applying hot-updated resolution for new connection");
            self.display.lock().await.set_resolution(res);
        }

        let (size, refresh_rect) = {
            let mut display = self.display.lock().await;
            (display.size().await, display.refresh_rect_signal().is_some())
        };
        {
            let mut gs = self.gfx_state.lock().unwrap();
            gs.width = size.width;
            gs.height = size.height;
        }
        let capabilities = capabilities::capabilities(&self.opts, size, refresh_rect, self.udp_enabled && self.gfx_enabled);
        let mut acceptor = Acceptor::new(self.opts.security.flag(), size, capabilities, self.creds.clone());

        acceptor.set_graphics_pipeline_offer(self.gfx_enabled);
        // ClientInfo is checked by LocalAccount. CredSSP still uses the
        // configured credential list and is never replaced by this hook.
        acceptor.set_accept_auto_reconnect(false);
        self.attach_channels(&mut acceptor, &stream);
        let framed = TokioFramed::new(stream);

        let res = ironrdp_acceptor::accept_begin(framed, &mut acceptor)
            .await
            .context("accept_begin failed")?;

        match res {
            BeginResult::ShouldUpgrade(stream) => {
                let tls_acceptor = match &self.opts.security {
                    RdpServerSecurity::Tls(acceptor) => acceptor,
                    RdpServerSecurity::Hybrid((acceptor, _)) => acceptor,
                    RdpServerSecurity::None => unreachable!(),
                };
                let accept = match tls_acceptor.accept(stream).await {
                    Ok(accept) => accept,
                    Err(e) => {
                        warn!("Failed to TLS accept: {}", e);
                        return Ok(());
                    }
                };
                let mut framed = TokioFramed::new(accept);

                acceptor.mark_security_upgrade_as_done();
                let nla = acceptor.should_perform_credssp();
                acceptor.set_allow_unverified_credentials(!nla);
                // A cookie identifies a retry only *after* a fresh CredSSP
                // login. A TLS-only login must always validate its password.
                acceptor.set_accept_auto_reconnect(nla && self.reconnect_cookie.is_some());

                if let RdpServerSecurity::Hybrid((_, pub_key)) = &self.opts.security {
                    // how to get the client name?
                    // doesn't seem to matter yet
                    let client_name = framed.get_inner().0.get_ref().0.peer_addr()?.to_string();

                    ironrdp_acceptor::accept_credssp(
                        &mut framed,
                        &mut acceptor,
                        &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
                        client_name.into(),
                        pub_key.clone(),
                        None,
                    )
                    .await?;
                }

                let mut udp_socket = None;
                if nla && self.gfx_enabled && self.udp_enabled && self.tcp_retry_peer != peer_ip {
                    match UdpSocket::bind(local_addr).await {
                        Ok(socket) => {
                            acceptor.set_multitransport_offer(Some(
                                MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR
                                    | MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
                            ));
                            udp_socket = Some((socket, tls_acceptor.clone()));
                        }
                        Err(error) => warn!(%error, %local_addr, "UDP port unavailable, using TCP"),
                    }
                }
                let framed = self.accept_finalize(framed, acceptor, udp_socket).await?;
                debug!("Shutting down TLS connection");
                let (mut tls_stream, _) = framed.into_inner();
                if let Err(e) = tls_stream.shutdown().await {
                    debug!(?e, "TLS shutdown error");
                }
            }

            BeginResult::Continue(framed) => {
                acceptor.set_allow_unverified_credentials(true);
                self.accept_finalize(framed, acceptor, None).await?;
            }
        };

        Ok(())
    }

    pub async fn run(&mut self) -> Result<()> {
        let listener = TcpListener::bind(self.opts.addr).await?;
        self.run_with_listener(&listener).await
    }

    /// Serve the socket already bound by the application during startup.
    pub async fn run_with_listener(&mut self, listener: &TcpListener) -> Result<()> {
        let local_addr = listener.local_addr()?;

        debug!("Listening for connections on {local_addr}");
        self.local_addr = Some(local_addr);

        loop {
            let ev_receiver = Arc::clone(&self.ev_receiver);
            let mut ev_receiver = ev_receiver.lock().await;
            tokio::select! {
                Some(event) = ev_receiver.recv() => {
                    match event {
                        ServerEvent::Quit(reason) => {
                            debug!("Got quit event {reason}");
                            break;
                        }
                        ServerEvent::GetLocalAddr(tx) => {
                            let _ = tx.send(self.local_addr);
                        }
                        ServerEvent::SetCredentials(creds) => {
                            self.set_credentials(Some(creds));
                        }
                        ev => {
                            debug!(kind = ?std::mem::discriminant(&ev), "Unexpected event");
                        }
                    }
                },
                Ok((stream, peer)) = listener.accept() => {
                    debug!(?peer, "Received connection");
                    drop(ev_receiver);
                    if let Err(error) = self.run_connection(stream).await {
                        let err_str = format!("{error:#}");
                        if err_str.contains("reset by peer") || err_str.contains("Broken pipe") {
                            warn!(%peer, "Client disconnected: {err_str}");
                        } else {
                            error!(%peer, ?error, "Connection error");
                        }
                    }
                    info!("Ready for next connection");
                    self.static_channels = StaticChannelSet::new();
                }
                else => break,
            }
        }

        Ok(())
    }

    pub fn get_svc_processor<T: SvcProcessor + 'static>(&mut self) -> Option<&mut T> {
        self.static_channels
            .get_by_type_mut::<T>()
            .and_then(|svc| svc.channel_processor_downcast_mut())
    }

    pub fn get_channel_id_by_type<T: SvcProcessor + 'static>(&self) -> Option<StaticChannelId> {
        self.static_channels.get_channel_id_by_type::<T>()
    }

    fn drdynvc_id(&self) -> Option<StaticChannelId> {
        self.get_channel_id_by_type::<dvc::DrdynvcServer>()
            .or_else(|| self.get_channel_id_by_type::<AudioInputDvc>())
    }

    fn drdynvc(&mut self) -> Option<&mut dvc::DrdynvcServer> {
        if self.static_channels.get_by_type::<AudioInputDvc>().is_some() {
            return Some(&mut self.get_svc_processor::<AudioInputDvc>()?.transport);
        }
        self.static_channels.get_by_type_mut::<dvc::DrdynvcServer>()?.channel_processor_downcast_mut()
    }

    // Called only by the ordered display writer, between complete frames.
    // An ACK or a late transport response must never split a TCP frame.
    async fn graphics_route(
        &mut self,
        route: &GfxRoute,
        io: u16,
        writer: &mut impl FramedWrite,
    ) -> Result<Option<UdpTransportSender>> {
        let Some(sender) = self.video.sender.clone().filter(|_| self.video.confirmed == Some(true)) else {
            return Ok(None);
        };
        if let Some(channel) = self.video.moved {
            return Ok((channel == route.channel_id).then_some(sender));
        }
        if !self.prefer_udp && !self.video.prefer_tunnel(&self.gfx_state.lock().unwrap(), self.history.as_ref()) {
            return Ok(None);
        }
        let dvc = self.drdynvc().context("missing dynamic channel transport")?;
        if !dvc.is_channel_opened(route.channel_id) {
            return Ok(None);
        }
        let request = dvc.request_reliable_udp(vec![route.channel_id])?;
        let mut packet = Vec::new();
        if self.video.can_reconnect {
            let cookie = ServerAutoReconnect { logon_id: rand::random(), random_bits: rand::random() };
            packet = udp::reconnect_packet(&cookie, route.user_channel_id, io)?;
            self.reconnect_cookie = Some(cookie);
        }
        packet.extend(server_encode_svc_messages(vec![request], route.drdynvc_id, route.user_channel_id)?);
        writer.write_all(&packet).await?;
        self.video.moved = Some(route.channel_id);
        self.gfx_state.lock().unwrap().begin_udp(self.video.feedback.clone());
        info!(id = route.channel_id, "Graphics switched to reliable UDP, audio and input remain on TCP");
        Ok(Some(sender))
    }

    async fn handle_tunnel(
        &mut self, payload: &[u8], user: u16, writer: &mut impl FramedWrite,
    ) -> Result<()> {
        let Some(id) = self.drdynvc_id() else { return Ok(()) };
        let Some(dvc) = self.drdynvc() else { return Ok(()) };
        // Upstream rejects control PDUs and all non-migrated channel IDs.
        match dvc.process_tunnel(payload) {
            Ok(replies) => {
                let replies = self.video.route_replies(replies).await?;
                if !replies.is_empty() {
                    writer.write_all(&server_encode_svc_messages(replies, id, user)?).await?;
                }
            }
            Err(error) => debug!(%error, "Ignoring invalid tunnel data"),
        }
        Ok(())
    }

    async fn dispatch_pdu(
        &mut self,
        action: Action,
        bytes: bytes::BytesMut,
        writer: &mut impl FramedWrite,
        io_channel_id: u16,
        user_channel_id: u16,
    ) -> Result<RunState> {
        match action {
            Action::FastPath => {
                let input = decode(&bytes)?;
                self.handle_fastpath(input).await;
            }

            Action::X224 => {
                if self
                    .handle_x224(writer, io_channel_id, user_channel_id, &bytes)
                    .await
                    .context("X224 input error")?
                {
                    debug!("Got disconnect request");
                    return Ok(RunState::Disconnect);
                }
            }
        }

        Ok(RunState::Continue)
    }

    async fn dispatch_display_update(
        update: DisplayUpdate,
        writer: &mut impl FramedWrite,
        user_channel_id: u16,
        io_channel_id: u16,
        buffer: &mut Vec<u8>,
        mut encoder: UpdateEncoder,
        gfx_state: &Arc<std::sync::Mutex<GfxState>>,
        channel: Option<GfxChannel<'_, '_>>,
    ) -> Result<(RunState, UpdateEncoder)> {
        if let DisplayUpdate::Resize(desktop_size) = update {
            debug!(?desktop_size, "Display resize");
            encoder.set_desktop_size(desktop_size);
            deactivate_all(io_channel_id, user_channel_id, writer).await?;
            return Ok((RunState::DeactivationReactivation { desktop_size }, encoder));
        }

        // Finish packet construction under the state lock. Neither pacing
        // nor a blocked socket may prevent the other channels from running.
        if matches!(update, DisplayUpdate::GfxFrame(_) | DisplayUpdate::GfxUncompressed(_)) {
            let prepared = {
                let mut state = gfx_state.lock().unwrap();
                match (&update, channel.filter(|_| state.is_ready())) {
                    (DisplayUpdate::GfxFrame(frame), Some(id)) => {
                        let data = match GfxHandler::create_frame_pdu(&mut state, frame) {
                            Ok(data) => data,
                            Err(e) => {
                                // The client negotiated GFX without AVC420.
                                static LAST_WARN: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
                                let mut last = LAST_WARN.lock().unwrap();
                                if last.is_none_or(|t| t.elapsed() >= core::time::Duration::from_secs(5)) {
                                    warn!("Dropping GfxFrame: {e}");
                                    *last = Some(std::time::Instant::now());
                                }
                                return Ok((RunState::Continue, encoder));
                            }
                        };
                        Some((state.channel_id.unwrap(), id, data, frame.capture_ms))
                    }
                    (DisplayUpdate::GfxUncompressed(frame), Some(id)) => {
                        let data = GfxHandler::create_uncompressed_pdu(&mut state, frame);
                        if data.is_empty() { return Ok((RunState::Continue, encoder)); }
                        Some((state.channel_id.unwrap(), id, data, frame.capture_ms))
                    }
                    _ => None,
                }
            };
            if let Some((channel_id, channel, data, capture_ms)) = prepared {
                let route = GfxRoute { channel_id, drdynvc_id: channel.id, user_channel_id };
                let udp = if let Some(server) = channel.server {
                    let mut server = server.lock().await;
                    server.graphics_route(&route, io_channel_id, writer).await?.map(|sender| {
                        let probes = server.video.probes.as_mut().and_then(|p| p.bracket(data.len()));
                        (sender, probes)
                    })
                } else {
                    None
                };
                let start = std::time::Instant::now();
                let on_udp = udp.is_some();
                let (wire_bytes, blocked) = if let Some((sender, probes)) = udp {
                    (udp::write_frame(&sender, channel_id, &data, probes).await?, std::time::Duration::ZERO)
                } else {
                    write_gfx(writer, buffer, &data, route, gfx_state)
                        .await.context("failed to write GFX frame")?
                };
                let elapsed = start.elapsed();
                let mut state = gfx_state.lock().unwrap();
                // The UDP sender completes on enqueue. Use the client ACK
                // for output metrics whenever the client provides one.
                if !on_udp || state.acks_suspended {
                    state.record_frame_sent();
                }
                state.record_video_timing(capture_ms);
                if matches!(&update, DisplayUpdate::GfxFrame(frame) if !frame.is_keyframe) {
                    state.record_gfx_write(elapsed, wire_bytes, blocked);
                }
                return Ok((RunState::Continue, encoder));
            }
            trace!("GFX not ready, falling back to bitmap path");
        }

        let is_bitmap = matches!(&update, DisplayUpdate::Bitmap(_));
        let mut written = 0u64;
        let mut encoder_iter = encoder.update(update);
        loop {
            let Some(fragmenter) = encoder_iter.next().await else {
                break;
            };

            let mut fragmenter = fragmenter.context("error while encoding")?;
            if fragmenter.size_hint() > buffer.len() {
                buffer.resize(fragmenter.size_hint(), 0);
            }

            while let Some(len) = fragmenter.next(buffer) {
                writer
                    .write_all(&buffer[..len])
                    .await
                    .context("failed to write display update")?;
                written += len as u64;
            }
        }

        if is_bitmap && written != 0 {
            let mut state = gfx_state.lock().unwrap();
            state.last_frame_bytes = written as u32;
            state.record_frame_sent();
        }

        Ok((RunState::Continue, encoder))
    }

    /// Prepare at most one update ahead of the writer. Reserving the slot before
    /// `next_update` bounds encoding work as well as queued output; encoded H.264
    /// frames must reach the client in order to preserve their reference chain.
    async fn dispatch_display_updates(
        mut display_updates: Box<dyn RdpServerDisplayUpdates>,
        writer: &mut impl FramedWrite,
        user_channel_id: u16,
        io_channel_id: u16,
        mut encoder: UpdateEncoder,
        gfx_state: &Arc<std::sync::Mutex<GfxState>>,
        channel: Option<GfxChannel<'_, '_>>,
    ) -> Result<RunState> {
        let (tx, mut rx) = mpsc::channel(1);
        let prepare = async move {
            while let Ok(slot) = tx.reserve().await {
                let Some(update) = display_updates.next_update().await.context("display update stream failed")? else {
                    break;
                };
                let resize = matches!(&update, DisplayUpdate::Resize(_));
                slot.send(update);
                // Reactivation creates a new stream for the resized surface.
                if resize {
                    break;
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        let send = async move {
            let mut buffer = vec![0u8; 4096];
            while let Some(update) = rx.recv().await {
                // Freeing the slot lets the producer start the next blocking encode
                // before we pack this update, even if socket writes complete at once.
                tokio::task::yield_now().await;
                let (state, enc) = Self::dispatch_display_update(
                    update, writer, user_channel_id, io_channel_id,
                    &mut buffer, encoder, gfx_state, channel,
                ).await?;
                match state {
                    RunState::Continue => encoder = enc,
                    state => return Ok(state),
                }
            }
            Ok(RunState::Disconnect)
        };

        // Keep both futures inside the connection: a failed write or disconnect
        // drops the display stream and queued output, without a detached producer.
        tokio::pin!(prepare, send);
        tokio::select! {
            biased;
            // End of input still drains the queued update (including Resize).
            result = &mut prepare => { result?; send.await }
            result = &mut send => result,
        }
    }

    async fn dispatch_server_events(
        server: &Mutex<&mut Self>,
        events: &mut Vec<ServerEvent>,
        writer: &mut impl FramedWrite,
        user_channel_id: u16,
    ) -> Result<RunState> {
        let mut waves = 0;
        for event in events.drain(..) {
            trace!(kind = ?std::mem::discriminant(&event), "Dispatching");
            // Channel state is needed only until the message is built. Inbound
            // input and acknowledgements must keep flowing while the writer waits.
            let (event, ready) = match event {
                ServerEvent::AudioWave { data, timestamp, ready } => {
                    (ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(data, timestamp)), Some(ready))
                }
                event => (event, None),
            };
            let mut this = server.lock().await;
            match event {
                ServerEvent::Quit(reason) => {
                    debug!("Got quit event: {reason}");
                    return Ok(RunState::Disconnect);
                }
                ServerEvent::GetLocalAddr(tx) => {
                    let _ = tx.send(this.local_addr);
                }
                ServerEvent::SetCredentials(creds) => {
                    this.set_credentials(Some(creds));
                }
                ServerEvent::AudioWave { .. } => unreachable!(),
                ServerEvent::Rdpsnd(s) => {
                    let is_wave = matches!(s, RdpsndServerMessage::Wave(..));
                    let Some(rdpsnd) = this.get_svc_processor::<AudioOutputChannel>() else {
                        warn!("No rdpsnd channel, dropping event");
                        continue;
                    };
                    let msgs = match s {
                        RdpsndServerMessage::Wave(data, ts) => {
                            if !rdpsnd.accept_wave(waves) { continue; }
                            waves += 1;
                            match rdpsnd.wave(data, ts, ready) {
                                Ok(msgs) => msgs,
                                Err(e) => {
                                    // Wave before handshake complete — drop silently
                                    debug!("Dropping wave: {e}");
                                    continue;
                                }
                            }
                        }
                        RdpsndServerMessage::SetVolume { left, right } => {
                            rdpsnd.inner.set_volume(left, right).context("failed to send rdpsnd event")?
                        }
                        RdpsndServerMessage::Close => {
                            rdpsnd.inner.close().context("failed to send rdpsnd event")?
                        }
                        RdpsndServerMessage::Error(error) => {
                            error!(?error, "Handling rdpsnd event");
                            continue;
                        }
                    };
                    let channel_id = this
                        .get_channel_id_by_type::<AudioOutputChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let data = server_encode_svc_messages(msgs.into(), channel_id, user_channel_id)?;
                    drop(this);
                    let started = std::time::Instant::now();
                    writer.write_all(&data).await?;
                    let elapsed = started.elapsed();
                    let mut this = server.lock().await;
                    this.gfx_state.lock().unwrap().transport.audio_bytes += data.len() as u64;
                    if is_wave && tracing::enabled!(target: "macrdp_perf", tracing::Level::DEBUG) {
                        if let Some(channel) = this.get_svc_processor::<AudioOutputChannel>() {
                            channel.written(elapsed);
                        }
                    }
                }
                ServerEvent::Clipboard(c) => {
                    let Some(channel) = this.get_svc_processor::<ClipboardChannel>() else {
                        warn!("No clipboard channel, dropping event");
                        continue;
                    };
                    let pdu = match c {
                        ClipboardMessage::SendInitiateCopy(formats) => {
                            ClipboardPdu::FormatList(FormatList::new_unicode(&formats, channel.uses_long_names())?)
                        }
                        ClipboardMessage::Error(error) => {
                            error!(?error, "Handling clipboard event");
                            continue;
                        }
                        _ if !channel.ready() => continue,
                        ClipboardMessage::SendFormatData(data) => ClipboardPdu::FormatDataResponse(data),
                        ClipboardMessage::SendInitiatePaste(format) => {
                            ClipboardPdu::FormatDataRequest(FormatDataRequest { format })
                        }
                        ClipboardMessage::SendFileContentsRequest(r) => ClipboardPdu::FileContentsRequest(r),
                        ClipboardMessage::SendFileContentsResponse(r) => ClipboardPdu::FileContentsResponse(r),
                        ClipboardMessage::SendInitiateFileCopy(_) => {
                            warn!("File lists must be offered by the clipboard backend through SendInitiateCopy");
                            continue;
                        }
                    };
                    let channel_id = this
                        .get_channel_id_by_type::<ClipboardChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let data = server_encode_svc_messages(vec![clipboard_message(pdu)], channel_id, user_channel_id)?;
                    drop(this);
                    writer.write_all(&data).await?;
                }
                ServerEvent::ClipboardFileContents(response) => {
                    let stream = response.stream_id();
                    let bytes = response.data().len();
                    let Some(channel) = this.get_svc_processor::<ClipboardChannel>() else {
                        warn!(stream, "CLIPRDR no channel for file contents response");
                        continue;
                    };
                    if !channel.ready() {
                        continue;
                    }
                    let msg = clipboard_message(ClipboardPdu::FileContentsResponse(response));
                    let channel_id = this
                        .get_channel_id_by_type::<ClipboardChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let data = server_encode_svc_messages(vec![msg], channel_id, user_channel_id)?;
                    drop(this);
                    writer.write_all(&data).await?;
                    info!(target: "clipboard_files", stream, bytes, "CLIPRDR sent file contents response");
                }
                ServerEvent::ClipboardFileLock | ServerEvent::ClipboardFileUnlock => {
                    let Some(channel) = this.get_svc_processor::<ClipboardChannel>() else {
                        continue;
                    };
                    let message = if matches!(event, ServerEvent::ClipboardFileLock) {
                        channel.lock_files()
                    } else {
                        channel.unlock_files()
                    };
                    if let Some(message) = message {
                        let channel_id = this.get_channel_id_by_type::<ClipboardChannel>()
                            .ok_or_else(|| anyhow!("SVC channel not found"))?;
                        let data = server_encode_svc_messages(vec![message], channel_id, user_channel_id)?;
                        drop(this);
                        writer.write_all(&data).await?;
                    }
                }
                ServerEvent::ClipboardFileContentsRequest(request) => {
                    let channel_id = this
                        .get_channel_id_by_type::<ClipboardChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let stream = request.stream_id;
                    let channel = this.get_svc_processor::<ClipboardChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let id = channel.active_id;
                    let svc_msg = channel.request_contents(request);
                    let data = server_encode_svc_messages(
                        vec![svc_msg],
                        channel_id,
                        user_channel_id,
                    )?;
                    drop(this);
                    writer.write_all(&data).await?;
                    info!(target: "clipboard_files", stream, ?id, "CLIPRDR sent file contents request");
                }
            }
        }

        Ok(RunState::Continue)
    }

    async fn client_loop<R, W>(
        &mut self,
        reader: &mut Framed<R>,
        writer: &mut Framed<W>,
        io_channel_id: u16,
        user_channel_id: u16,
        encoder: UpdateEncoder,
        driver: &mut Driver,
    ) -> Result<RunState>
    where
        R: FramedRead,
        W: FramedWrite,
    {
        debug!("Starting client loop");
        let display_updates = self.display.lock().await.updates().await
            .context("failed to initialize display after authentication")?;
        let mut writer = SharedWriter::new(writer);
        let mut display_writer = writer.clone();
        let mut event_writer = writer.clone();
        let mut sound_writer = writer.clone();
        let sound_receiver = self.sound_receiver.clone()
            .filter(|_| self.get_channel_id_by_type::<AudioOutputChannel>().is_some());
        let ev_receiver = Arc::clone(&self.ev_receiver);
        let gfx_state = Arc::clone(&self.gfx_state);

        // Update GFX state with current desktop size
        {
            let size = self.display.lock().await.size().await;
            let mut gs = self.gfx_state.lock().unwrap();
            gs.width = size.width;
            gs.height = size.height;
        }

        // Get DRDYNVC channel ID for sending GFX frames
        let drdynvc_id = self.drdynvc_id();
        let can_migrate = self.video.request.is_some() && self.video.confirmed != Some(false);
        let s = Rc::new(Mutex::new(self));
        let display_server = Rc::clone(&s);
        let channel = drdynvc_id.map(|id| GfxChannel {
            id,
            server: can_migrate.then_some(&*display_server),
        });

        let this = Rc::clone(&s);
        let dispatch_pdu = async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
            let mut probe_due = true;
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        let mut server = this.lock().await;
                        let gfx = server.gfx_state.clone();
                        if server.video.stalled(&gfx.lock().unwrap()) {
                            warn!("UDP ACK progress stopped while the TCP session remained responsive");
                            return Err(udp::Lost.into());
                        }
                        let probe = probe_due;
                        probe_due = !probe_due;
                        if let Some(probes) = server.video.probes.as_mut().filter(|_| probe) {
                            let bytes = probes.tick(user_channel_id)?;
                            drop(server);
                            writer.write_all(&bytes).await?;
                        }
                    }
                    pdu = reader.read_pdu() => {
                        let (action, bytes) = pdu?;
                        let mut server = this.lock().await;
                        server.video.tcp_rx = Some(std::time::Instant::now());
                        let state = server.dispatch_pdu(action, bytes, &mut writer, io_channel_id, user_channel_id).await?;
                        if state != RunState::Continue { break Ok(state); }
                        if server.video.confirmed == Some(false) && server.video.request.take().is_some() {
                            *driver = Driver::default();
                            server.video.sender = None;
                            info!("Client declined UDP, keeping graphics on TCP");
                        }
                        if driver.early.is_some() && server.drdynvc().is_some_and(|d| d.soft_sync_response_received()) {
                            let payload = driver.early.take().unwrap();
                            server.handle_tunnel(&payload, user_channel_id, &mut writer).await?;
                        }
                    }
                    event = driver.next(), if driver.early.is_none() => {
                        let mut server = this.lock().await;
                        match event {
                            udp::Event::Ready(sender) => server.video.sender = Some(sender),
                            udp::Event::Closed if server.video.moved.is_some() => return Err(udp::Lost.into()),
                            udp::Event::Closed => {
                                *driver = Driver::default();
                                server.video.request = None;
                                server.video.sender = None;
                            }
                            udp::Event::Payload(message) => {
                                if let Some(probes) = &mut server.video.probes { probes.receive(&message); }
                                let payload = message.data;
                                if payload.is_empty() { continue; }
                                // A UDP ACK can race ahead of the TCP Soft-Sync response.
                                // Keep one and leave the rest in the bounded receive queue.
                                if server.drdynvc().is_some_and(|d| d.soft_sync_awaiting_response()) {
                                    driver.early = Some(payload);
                                } else {
                                    server.handle_tunnel(&payload, user_channel_id, &mut writer).await?;
                                }
                            }
                        }
                    }
                }
            }
        };

        let dispatch_display = Self::dispatch_display_updates(
            display_updates, &mut display_writer, user_channel_id, io_channel_id,
            encoder, &gfx_state, channel,
        );

        let this = Rc::clone(&s);
        let mut ev_receiver = ev_receiver.lock().await;
        let dispatch_events = async move {
            let mut events = Vec::with_capacity(100);
            loop {
                let nevents = ev_receiver.recv_many(&mut events, 100).await;
                if nevents == 0 {
                    debug!("No sever events.. stopping");
                    break Ok(RunState::Disconnect);
                }
                while let Ok(ev) = ev_receiver.try_recv() {
                    events.push(ev);
                }
                match Self::dispatch_server_events(&this, &mut events, &mut event_writer, user_channel_id).await? {
                    RunState::Continue => continue,
                    state => break Ok(state),
                }
            }
        };

        let dispatch_sound = async move {
            let Some(receiver) = sound_receiver else { return std::future::pending().await };
            let mut receiver = receiver.lock().await;
            let mut waves = Vec::with_capacity(8);
            while receiver.recv_many(&mut waves, 100).await != 0 {
                let state = Self::dispatch_server_events(&s, &mut waves, &mut sound_writer, user_channel_id).await?;
                if state != RunState::Continue { return Ok(state); }
            }
            std::future::pending().await
        };
        // Poll ready audio first at each video batch boundary. Keep ordinary
        // input, display and control traffic fair relative to one another.
        let state = tokio::select! {
            biased;
            state = dispatch_sound => state,
            state = async { tokio::select! {
                state = dispatch_pdu => state,
                state = dispatch_display => state,
                state = dispatch_events => state,
            }} => state,
        };

        debug!("End of client loop: {state:?}");
        state
    }

    async fn client_accepted<R, W>(
        &mut self,
        reader: &mut Framed<R>,
        writer: &mut Framed<W>,
        result: AcceptorResult,
        driver: &mut Driver,
    ) -> Result<RunState>
    where
        R: FramedRead,
        W: FramedWrite,
    {
        debug!("Client accepted");

        if !result.reactivation {
            let mut display = self.display.lock().await;
            self.gfx_state.lock().unwrap().client_name = result.client_name.clone();
            display.connection_started().await;
            display.set_client_monitor_count(result.client_monitors.len().max(1)).await?;
        }

        if !result.input_events.is_empty() {
            debug!("Handling input event backlog from acceptor sequence");
            self.handle_input_backlog(
                writer,
                result.io_channel_id,
                result.user_channel_id,
                result.input_events,
            )
            .await?;
        }

        if let Some(channels) = result.static_channels {
            self.static_channels = channels;
        }
        if !result.reactivation {
            for (_type_id, channel, channel_id) in self.static_channels.iter_mut() {
                debug!(?channel, ?channel_id, "Start");
                let Some(channel_id) = channel_id else {
                    continue;
                };
                let svc_responses = channel.start()?;
                let response = server_encode_svc_messages(svc_responses, channel_id, result.user_channel_id)?;
                writer.write_all(&response).await?;
            }
        }

        let mut update_codecs = UpdateEncoderCodecs::new();
        let mut surface_flags = CmdFlags::empty();
        // Deactivate-Reactivate re-runs this without `reset_session`: a client that no longer
        // advertises LargePointer must drop back to 32x32.
        self.gfx_state.lock().unwrap().max_pointer_size = 32;
        for c in result.capabilities {
            match c {
                CapabilitySet::General(c) => {
                    let fastpath = c.extra_flags.contains(GeneralExtraFlags::FASTPATH_OUTPUT_SUPPORTED);
                    if !fastpath {
                        bail!("Fastpath output not supported!");
                    }
                }
                CapabilitySet::Bitmap(b) => {
                    let client_size = DesktopSize {
                        width: b.desktop_width,
                        height: b.desktop_height,
                    };
                    let display_size = self.display.lock().await.size().await;

                    if client_size.width != display_size.width || client_size.height != display_size.height {
                        info!(
                            client_w = client_size.width, client_h = client_size.height,
                            server_w = display_size.width, server_h = display_size.height,
                            "Client requested different resolution"
                        );
                        // Adopt client resolution via request_resize
                        self.display.lock().await.request_resize(
                            client_size.width, client_size.height,
                        );
                    }
                }
                CapabilitySet::SurfaceCommands(c) => {
                    surface_flags = c.flags;
                }
                // Without this capset the client only takes 32x32 pointers (MS-RDPBCGR 2.2.7.2.7).
                CapabilitySet::LargePointer(lp) => {
                    self.gfx_state.lock().unwrap().set_large_pointer(lp.flags);
                }
                CapabilitySet::BitmapCodecs(BitmapCodecs(codecs)) => {
                    for codec in codecs {
                        match codec.property {
                            // FIXME: The encoder operates in image mode only.
                            //
                            // See [MS-RDPRFX] 3.1.1.1 "State Machine" for
                            // implementation of the video mode. which allows to
                            // skip sending Header for each image.
                            //
                            // We should distinguish parameters for both modes,
                            // and somehow choose the "best", instead of picking
                            // the last parsed here.
                            CodecProperty::RemoteFx(rdp::capability_sets::RemoteFxContainer::ClientContainer(c))
                                if self.opts.has_remote_fx() =>
                            {
                                for caps in c.caps_data.0 .0 {
                                    update_codecs.set_remotefx(Some((caps.entropy_bits, codec.id)));
                                }
                            }
                            CodecProperty::ImageRemoteFx(rdp::capability_sets::RemoteFxContainer::ClientContainer(
                                c,
                            )) if self.opts.has_image_remote_fx() => {
                                for caps in c.caps_data.0 .0 {
                                    update_codecs.set_remotefx(Some((caps.entropy_bits, codec.id)));
                                }
                            }
                            CodecProperty::NsCodec(_) => (),
                            #[cfg(feature = "qoi")]
                            CodecProperty::Qoi if self.opts.has_qoi() => {
                                update_codecs.set_qoi(Some(codec.id));
                            }
                            #[cfg(feature = "qoiz")]
                            CodecProperty::QoiZ if self.opts.has_qoiz() => {
                                update_codecs.set_qoiz(Some(codec.id));
                            }
                            _ => (),
                        }
                    }
                }
                _ => {}
            }
        }

        let encoder = {
            let mut display = self.display.lock().await;
            let mut encoder = UpdateEncoder::new(display.size().await, surface_flags, update_codecs)
                .context("failed to initialize update encoder")?;
            encoder.refresh_rect = display.refresh_rect_signal().map(|signal| signal.subscribe());
            encoder
        };

        let state = self
            .client_loop(reader, writer, result.io_channel_id, result.user_channel_id, encoder, driver)
            .await
            .context("client loop failure")?;

        Ok(state)
    }

    async fn handle_input_backlog(
        &mut self,
        writer: &mut impl FramedWrite,
        io_channel_id: u16,
        user_channel_id: u16,
        frames: Vec<Vec<u8>>,
    ) -> Result<()> {
        for frame in frames {
            match Action::from_fp_output_header(frame[0]) {
                Ok(Action::FastPath) => {
                    let input = decode(&frame)?;
                    self.handle_fastpath(input).await;
                }

                Ok(Action::X224) => {
                    let _ = self.handle_x224(writer, io_channel_id, user_channel_id, &frame).await;
                }

                // the frame here is always valid, because otherwise it would
                // have failed during the acceptor loop
                Err(_) => unreachable!(),
            }
        }

        Ok(())
    }

    async fn handle_fastpath(&mut self, input: FastPathInput) {
        for event in input.input_events().iter().copied() {
            let mut handler = self.handler.lock().unwrap();
            match event {
                FastPathInputEvent::KeyboardEvent(flags, key) => {
                    handler.keyboard((key, flags).into());
                }

                FastPathInputEvent::UnicodeKeyboardEvent(flags, key) => {
                    handler.keyboard((key, flags).into());
                }

                FastPathInputEvent::SyncEvent(flags) => {
                    handler.keyboard(flags.into());
                }

                FastPathInputEvent::MouseEvent(mouse) => {
                    handler.mouse_at(mouse.into(), mouse.x_position, mouse.y_position);
                }

                FastPathInputEvent::MouseEventEx(mouse) => {
                    handler.mouse_at(mouse.into(), mouse.x_position, mouse.y_position);
                }

                FastPathInputEvent::MouseEventRel(mouse) => {
                    handler.mouse_relative(mouse.into(), mouse.x_delta.into(), mouse.y_delta.into());
                }

                FastPathInputEvent::QoeEvent(quality) => {
                    warn!("Received QoE: {}", quality);
                }
            }
        }
    }

    async fn request_repaint(&self) {
        if let Some(signal) = self.display.lock().await.refresh_rect_signal() {
            signal.send_replace(());
        }
    }

    async fn handle_io_channel_data(&mut self, data: SendDataRequest<'_>) -> Result<bool> {
        let control: rdp::headers::ShareControlHeader = decode(data.user_data.as_ref())?;

        match control.share_control_pdu {
            ShareControlPdu::Data(header) => match header.share_data_pdu {
                rdp::headers::ShareDataPdu::Input(pdu) => {
                    self.handle_input_event(pdu).await;
                }

                rdp::headers::ShareDataPdu::ShutdownRequest => {
                    return Ok(true);
                }

                rdp::headers::ShareDataPdu::RefreshRectangle(pdu) => {
                    if !pdu.areas_to_refresh.is_empty() {
                        self.request_repaint().await;
                    }
                }

                // allowDisplayUpdates == SUPPRESS_DISPLAY_UPDATES carries no desktopRect.
                rdp::headers::ShareDataPdu::SuppressOutput(pdu) => {
                    let suppressed = pdu.desktop_rect.is_none();
                    let previously_suppressed = {
                        let mut gs = self.gfx_state.lock().unwrap();
                        gs.suppress_notify.notify_one();
                        std::mem::replace(&mut gs.output_suppressed, suppressed)
                    };
                    if previously_suppressed && !suppressed {
                        self.request_repaint().await;
                    }
                    info!(suppressed, "Client suppress output");
                }

                unexpected => {
                    warn!(?unexpected, "Unexpected share data pdu");
                }
            },

            unexpected => {
                warn!(?unexpected, "Unexpected share control");
            }
        }

        Ok(false)
    }

    async fn handle_x224(
        &mut self,
        writer: &mut impl FramedWrite,
        io_channel_id: u16,
        user_channel_id: u16,
        frame: &[u8],
    ) -> Result<bool> {
        let message = decode::<X224<mcs::McsMessage<'_>>>(frame)?;
        match message.0 {
            mcs::McsMessage::SendDataRequest(data) => {
                debug!(channel_id = data.channel_id, bytes = data.user_data.len(), "McsMessage::SendDataRequest");
                if data.channel_id == io_channel_id {
                    return self.handle_io_channel_data(data).await;
                }

                if self.video.on_message(data.channel_id, &data.user_data) {
                    return Ok(false);
                }
                if let Some(svc) = self.static_channels.get_by_channel_id_mut(data.channel_id) {
                    let mut response_pdus = svc.process(&data.user_data)?;
                    if Some(data.channel_id) == self.drdynvc_id() {
                        response_pdus = self.video.route_replies(response_pdus).await?;
                        let dvc = self.drdynvc().context("missing dynamic channel transport")?;
                        if let Some(mut control) = dvc.get_channel_id_by_type::<DisplayControlServer>()
                            .and_then(|id| dvc.dvc_by_id_mut::<DisplayControlServer>(id))
                        {
                            for layout in control.processor_mut().take_monitor_layouts() {
                                let display = Arc::clone(&self.display);
                                task::spawn_blocking(move || display.blocking_lock().request_layout(layout));
                            }
                        }
                    }
                    // Most input, microphone and frame ACK messages are one-way.
                    // Even an empty write takes the shared writer and flushes TLS.
                    if !response_pdus.is_empty() {
                        let response = server_encode_svc_messages(response_pdus, data.channel_id, user_channel_id)?;
                        writer.write_all(&response).await?;
                    }
                } else {
                    warn!(channel_id = data.channel_id, "Unexpected channel received: ID",);
                }
            }

            mcs::McsMessage::DisconnectProviderUltimatum(disconnect) => {
                if disconnect.reason == mcs::DisconnectReason::UserRequested {
                    return Ok(true);
                }
            }

            _ => {
                warn!(name = ironrdp_core::name(&message), "Unexpected mcs message");
            }
        }

        Ok(false)
    }

    async fn handle_input_event(&mut self, input: InputEventPdu) {
        for event in input.0 {
            let mut handler = self.handler.lock().unwrap();
            match event {
                ironrdp_pdu::input::InputEvent::ScanCode(key) => {
                    handler.keyboard((key.key_code, key.flags).into());
                }

                ironrdp_pdu::input::InputEvent::Unicode(key) => {
                    handler.keyboard((key.unicode_code, key.flags).into());
                }

                ironrdp_pdu::input::InputEvent::Sync(sync) => {
                    handler.keyboard(sync.flags.into());
                }

                ironrdp_pdu::input::InputEvent::Mouse(mouse) => {
                    handler.mouse_at(mouse.into(), mouse.x_position, mouse.y_position);
                }

                ironrdp_pdu::input::InputEvent::MouseX(mouse) => {
                    handler.mouse_at(mouse.into(), mouse.x_position, mouse.y_position);
                }

                ironrdp_pdu::input::InputEvent::MouseRel(mouse) => {
                    handler.mouse_relative(mouse.into(), mouse.x_delta.into(), mouse.y_delta.into());
                }

                ironrdp_pdu::input::InputEvent::Unused(_) => {}
            }
        }
    }

    async fn accept_finalize<S>(
        &mut self,
        mut framed: TokioFramed<S>,
        mut acceptor: Acceptor,
        mut socket: Option<(UdpSocket, TlsAcceptor)>,
    ) -> Result<TokioFramed<S>>
    where
        S: AsyncRead + AsyncWrite + Sync + Send + Unpin,
    {
        let mut driver = Driver::default();
        loop {
            let (new_framed, result) = ironrdp_acceptor::accept_finalize_with_handlers(
                framed,
                &mut acceptor,
                &mut LocalAccount(self.creds.as_ref()),
                async |request, soft_sync| {
                    if let Some((socket, tls)) = socket.take().filter(|_| soft_sync) {
                        driver.start(socket, &tls, request);
                    }
                },
            ).await.context("failed to accept client during finalize")?;
            drop(socket.take());
            if !result.reactivation {
                self.video.probes = result.message_channel_id.filter(|_| result.client_early_capability_flags
                    .contains(ironrdp_pdu::gcc::ClientEarlyCapabilityFlags::SUPPORT_NET_CHAR_AUTODETECT))
                    .map(|channel| udp::Probes::new(channel, Arc::clone(&self.gfx_state)));
                self.video.feedback = driver.feedback.clone();
                if result.auto_reconnect.as_ref().is_some_and(|retry| {
                    self.reconnect_cookie.as_ref().is_some_and(|cookie| retry.verify(cookie))
                }) {
                    driver = Driver::default();
                    info!("Authenticated auto-reconnect on TCP");
                } else if acceptor.multitransport_soft_sync_negotiated() == Some(true) {
                    if let (Some(channel), Some(request)) = (result.message_channel_id, acceptor.multitransport_request()) {
                        self.video.request = Some((channel, request.request_id));
                        self.video.can_reconnect = true;
                    }
                }
                self.reconnect_cookie = None;
                self.tcp_retry_peer = None;
            }
            if self.video.confirmed.is_none() {
                self.video.confirmed = result.multitransport_response_success;
            }
            if self.video.request.is_none() || self.video.confirmed == Some(false) {
                driver = Driver::default();
            }
            let (mut reader, mut writer) = split_tokio_framed(new_framed);
            match self.client_accepted(&mut reader, &mut writer, result, &mut driver).await? {
                RunState::Continue => {
                    unreachable!();
                }
                RunState::DeactivationReactivation { desktop_size } => {
                    // No description of such behavior was found in the
                    // specification, but apparently, we must keep the channel
                    // state as they were during reactivation. This fixes
                    // various state issues during client resize.
                    acceptor = Acceptor::new_deactivation_reactivation(
                        acceptor,
                        desktop_size,
                    )?;
                    framed = unsplit_tokio_framed(reader, writer);
                    continue;
                }
                RunState::Disconnect => {
                    let final_framed = unsplit_tokio_framed(reader, writer);
                    return Ok(final_framed);
                }
            }
        }
    }

    pub fn set_credentials(&mut self, creds: Option<Credentials>) {
        debug!("Changing credentials");
        self.reconnect_cookie = None;
        self.video.can_reconnect = false;
        self.creds = creds
    }
}

#[derive(Clone, Copy)]
struct GfxChannel<'a, 'b> {
    id: StaticChannelId,
    server: Option<&'a Mutex<&'b mut RdpServer>>,
}

struct GfxRoute {
    channel_id: u32,
    drdynvc_id: StaticChannelId,
    user_channel_id: u16,
}

/// Packetize directly from the ZGFX buffer. Each DVC fragment fits in one
/// complete static-channel PDU. Keep writes within one TLS record so a
/// pending write from another channel can run between batches.
async fn write_gfx(
    writer: &mut impl FramedWrite,
    buffer: &mut Vec<u8>,
    data: &[u8],
    route: GfxRoute,
    gfx: &std::sync::Mutex<GfxState>,
) -> Result<(usize, std::time::Duration)> {
    use dvc::pdu::{DataFirstPdu, DataPdu, DrdynvcDataPdu};
    use ironrdp_core::{encode_buf, Encode, WriteBuf};
    use ironrdp_pdu::rdp::vc::{ChannelControlFlags as Flags, ChannelPduHeader};

    const CHUNK: usize = DrdynvcDataPdu::MAX_DATA_SIZE;
    let GfxRoute { channel_id, drdynvc_id, user_channel_id } = route;
    let (audio_active, batch_bytes) = {
        let state = gfx.lock().unwrap();
        (state.audio_active, state.batch_bytes())
    };
    let mut wire_bytes = 0;
    let mut blocked = std::time::Duration::ZERO;
    let send_batch = async |writer: &mut _, bytes: &[u8]| -> std::io::Result<std::time::Duration> {
        let mut wait = std::time::Duration::ZERO;
        if audio_active {
            // Use the available TCP flight window for motion bursts. Yield to
            // sound between batches and wait only on real socket pressure.
            task::yield_now().await;
            if gfx.lock().unwrap().video_backlogged() {
                let start = std::time::Instant::now();
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    if !gfx.lock().unwrap().video_backlogged() { break; }
                }
                wait = start.elapsed();
            }
        }
        FramedWrite::write_all(writer, bytes).await?;
        Ok(wait)
    };
    let total = u32::try_from(data.len())?;
    let mut batch = WriteBuf::from_vec(std::mem::take(buffer));
    let mut packet = WriteBuf::new();
    for (i, bytes) in data.chunks(CHUNK).enumerate() {
        // Encode just the variable-width DVC header and append the borrowed
        // payload, avoiding an owned Vec and a boxed message per fragment.
        let header = if i == 0 && data.len() >= CHUNK {
            DrdynvcDataPdu::DataFirst(DataFirstPdu::new(channel_id, total, Vec::new()))
        } else {
            DrdynvcDataPdu::Data(DataPdu::new(channel_id, Vec::new()))
        };
        let length = header.size() + bytes.len();
        debug_assert!(length <= ironrdp_svc::CHANNEL_CHUNK_LENGTH);
        packet.clear();
        encode_buf(&ChannelPduHeader {
            length: length as u32,
            flags: Flags::FLAG_FIRST | Flags::FLAG_LAST | Flags::FLAG_SHOW_PROTOCOL,
        }, &mut packet)?;
        encode_buf(&header, &mut packet)?;
        packet.write_slice(bytes);

        let pdu = X224(SendDataIndication {
            initiator_id: user_channel_id,
            channel_id: drdynvc_id,
            user_data: packet.filled().into(),
        });
        if batch.filled_len() + pdu.size() > batch_bytes {
            blocked += send_batch(writer, batch.filled()).await?;
            wire_bytes += batch.filled_len();
            batch.clear();
        }
        encode_buf(&pdu, &mut batch)?;
    }
    if batch.filled_len() != 0 {
        blocked += send_batch(writer, batch.filled()).await?;
        wire_bytes += batch.filled_len();
    }
    *buffer = batch.into_inner();
    Ok((wire_bytes, blocked))
}

async fn deactivate_all(
    io_channel_id: u16,
    user_channel_id: u16,
    writer: &mut impl FramedWrite,
) -> Result<(), anyhow::Error> {
    let pdu = ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll);
    let pdu = rdp::headers::ShareControlHeader {
        share_id: 0,
        pdu_source: io_channel_id,
        share_control_pdu: pdu,
    };
    let user_data = encode_vec(&pdu)?.into();
    let pdu = SendDataIndication {
        initiator_id: user_channel_id,
        channel_id: io_channel_id,
        user_data,
    };
    let msg = encode_vec(&X224(pdu))?;
    writer.write_all(&msg).await?;
    Ok(())
}

struct SharedWriter<'w, W: FramedWrite> {
    writer: Rc<Mutex<&'w mut W>>,
}

impl<W: FramedWrite> Clone for SharedWriter<'_, W> {
    fn clone(&self) -> Self {
        Self {
            writer: Rc::clone(&self.writer),
        }
    }
}

impl<W> FramedWrite for SharedWriter<'_, W>
where
    W: FramedWrite,
{
    type WriteAllFut<'write>
        = core::pin::Pin<Box<dyn core::future::Future<Output = std::io::Result<()>> + 'write>>
    where
        Self: 'write;

    fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
        Box::pin(async {
            let mut writer = self.writer.lock().await;

            writer.write_all(buf).await?;
            Ok(())
        })
    }
}

impl<'a, W: FramedWrite> SharedWriter<'a, W> {
    fn new(writer: &'a mut W) -> Self {
        Self {
            writer: Rc::new(Mutex::new(writer)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::{NonZeroU16, NonZeroUsize};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use bytes::Bytes;
    use ironrdp_core::{decode_cursor, ReadCursor};
    use ironrdp_pdu::fast_path::{FastPathHeader, FastPathUpdatePdu};
    use ironrdp_pdu::pointer::PointerPositionAttribute;
    use crate::{BitmapUpdate, GfxFrameUpdate, GfxUncompressedUpdate, PixelFormat, UncompressedRect};

    struct TestWriter {
        fail: bool,
        bytes: usize,
    }

    impl FramedWrite for TestWriter {
        type WriteAllFut<'a> = std::future::Ready<std::io::Result<()>>;

        fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
            std::future::ready(if self.fail {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            } else {
                self.bytes += buf.len();
                Ok(())
            })
        }
    }

    struct PipelineUpdates {
        updates: mpsc::UnboundedReceiver<DisplayUpdate>,
        calls: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl RdpServerDisplayUpdates for PipelineUpdates {
        async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.updates.recv().await)
        }
    }

    impl Drop for PipelineUpdates {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    struct ControlledWriter {
        writes: mpsc::UnboundedSender<Vec<u8>>,
        results: mpsc::UnboundedReceiver<std::io::Result<()>>,
    }

    impl FramedWrite for ControlledWriter {
        type WriteAllFut<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + 'a>>;

        fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
            Box::pin(async move {
                self.writes.send(buf.to_vec()).unwrap();
                self.results.recv().await.unwrap()
            })
        }
    }

    #[tokio::test]
    async fn display_pipeline_overlaps_one_update_and_drains_in_order() {
        let (input, updates) = mpsc::unbounded_channel();
        for x in 1..=3 {
            input.send(DisplayUpdate::PointerPosition(PointerPositionAttribute {
                x, y: 0,
            })).unwrap();
        }
        drop(input);
        let calls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let updates = Box::new(PipelineUpdates {
            updates, calls: Arc::clone(&calls), dropped: Arc::clone(&dropped),
        });
        let (writes, mut wire) = mpsc::unbounded_channel();
        let (complete, results) = mpsc::unbounded_channel();
        let mut writer = ControlledWriter { writes, results };
        let gfx = Arc::new(std::sync::Mutex::new(GfxState::new(64, 48, false)));
        let encoder = UpdateEncoder::new(
            DesktopSize { width: 64, height: 48 },
            CmdFlags::empty(), UpdateEncoderCodecs::new(),
        ).unwrap();
        let pipeline = RdpServer::dispatch_display_updates(
            updates, &mut writer, 1001, 1003, encoder, &gfx, None,
        );
        let probe = async {
            for x in 1..=3 {
                let bytes = wire.recv().await.unwrap();
                let mut cursor = ReadCursor::new(&bytes);
                let _: FastPathHeader = decode_cursor(&mut cursor).unwrap();
                let update: FastPathUpdatePdu<'_> = decode_cursor(&mut cursor).unwrap();
                let position: PointerPositionAttribute = decode(update.data).unwrap();
                assert_eq!(position.x, x, "updates must retain their order");
                // Preparing the next update starts before the current write, even
                // when this test allows the write to finish immediately afterwards.
                assert_eq!(calls.load(Ordering::SeqCst), x as usize + 1);
                if x == 1 {
                    // Keep the first write blocked across scheduler turns. A full
                    // slot must stop preparation before a third next_update call.
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                    }
                    assert_eq!(calls.load(Ordering::SeqCst), 2);
                    assert!(wire.try_recv().is_err());
                }
                complete.send(Ok(())).unwrap();
            }
        };
        let (state, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(pipeline, probe)
        }).await.expect("display pipeline stalled");
        assert!(matches!(state.unwrap(), RunState::Disconnect));
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn display_pipeline_stops_preparing_at_resize() {
        let (input, updates) = mpsc::unbounded_channel();
        input.send(DisplayUpdate::Resize(DesktopSize { width: 80, height: 60 })).unwrap();
        input.send(DisplayUpdate::HidePointer).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let updates = Box::new(PipelineUpdates {
            updates, calls: Arc::clone(&calls), dropped: Arc::clone(&dropped),
        });
        let gfx = Arc::new(std::sync::Mutex::new(GfxState::new(64, 48, false)));
        let encoder = UpdateEncoder::new(
            DesktopSize { width: 64, height: 48 },
            CmdFlags::empty(), UpdateEncoderCodecs::new(),
        ).unwrap();
        let mut writer = TestWriter { fail: false, bytes: 0 };
        let state = tokio::time::timeout(Duration::from_secs(5), RdpServer::dispatch_display_updates(
            updates, &mut writer, 1001, 1003, encoder, &gfx, None,
        )).await.unwrap().unwrap();
        assert!(matches!(state, RunState::DeactivationReactivation {
            desktop_size: DesktopSize { width: 80, height: 60 },
        }));
        assert!(writer.bytes > 0, "resize must send deactivation before returning");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(dropped.load(Ordering::SeqCst));
        assert!(input.is_closed());
    }

    #[tokio::test]
    async fn display_pipeline_cancels_pending_preparation_on_write_failure() {
        let (input, updates) = mpsc::unbounded_channel();
        input.send(DisplayUpdate::PointerPosition(PointerPositionAttribute {
            x: 1, y: 0,
        })).unwrap();
        // Keep input open: the second next_update must remain pending until
        // the failed write cancels and drops the display stream.
        let calls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let updates = Box::new(PipelineUpdates {
            updates, calls: Arc::clone(&calls), dropped: Arc::clone(&dropped),
        });
        let (writes, mut wire) = mpsc::unbounded_channel();
        let (complete, results) = mpsc::unbounded_channel();
        let mut writer = ControlledWriter { writes, results };
        let gfx = Arc::new(std::sync::Mutex::new(GfxState::new(64, 48, false)));
        let encoder = UpdateEncoder::new(
            DesktopSize { width: 64, height: 48 },
            CmdFlags::empty(), UpdateEncoderCodecs::new(),
        ).unwrap();
        let pipeline = RdpServer::dispatch_display_updates(
            updates, &mut writer, 1001, 1003, encoder, &gfx, None,
        );
        let probe = async {
            wire.recv().await.unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            complete.send(Err(std::io::ErrorKind::BrokenPipe.into())).unwrap();
        };
        let (state, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(pipeline, probe)
        }).await.expect("failed writer left display preparation running");
        assert!(state.is_err());
        assert!(dropped.load(Ordering::SeqCst));
        assert!(input.is_closed());
    }

    #[tokio::test]
    async fn large_gfx_frame_allows_another_channel_between_complete_packets() {
        use ironrdp_svc::ChannelFlags;
        use tokio::io::AsyncReadExt;

        let frame = (0..100_000).map(|i| i as u8).collect::<Vec<_>>();
        let fragments = dvc::encode_dvc_messages(
            7, vec![Box::new(crate::gfx::RawGfxPdu(frame.clone()))], ChannelFlags::SHOW_PROTOCOL,
        ).unwrap();
        let expected = server_encode_svc_messages(fragments, 1004, 1001).unwrap();

        // Backpressure on the first packet makes the second writer queue behind it.
        let (tx, mut rx) = tokio::io::duplex(512);
        let marker = b"other channel";
        let write = async {
            let mut transport = TokioFramed::new(tx);
            let mut display = SharedWriter::new(&mut transport);
            let mut other = display.clone();
            let mut buffer = Vec::new();
            let state = std::sync::Mutex::new(GfxState::new(64, 48, false));
            let route = GfxRoute { channel_id: 7, drdynvc_id: 1004, user_channel_id: 1001 };
            let (gfx, event) = tokio::join!(
                biased;
                write_gfx(&mut display, &mut buffer, &frame, route, &state),
                other.write_all(marker),
            );
            gfx.unwrap();
            event.unwrap();
        };
        let mut wire = Vec::new();
        let (_, read) = tokio::join!(write, rx.read_to_end(&mut wire));
        read.unwrap();
        let pos = wire.windows(marker.len()).position(|w| w == marker).unwrap();
        assert!(pos > 0 && pos < expected.len());
        let mut cursor = ReadCursor::new(&wire[..pos]);
        while !cursor.is_empty() {
            let _: X224<SendDataIndication<'_>> = decode_cursor(&mut cursor).unwrap();
        }
        wire.drain(pos..pos + marker.len());
        assert!(wire == expected, "GFX packet bytes changed");
    }

    #[tokio::test]
    async fn output_fps_counts_sent_frames_but_not_pointers_or_failed_writes() {
        let frames = [
            DisplayUpdate::GfxFrame(GfxFrameUpdate {
                capture_ms: 0,
                h264_data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88]),
                width: 64, height: 48, enc_width: 64, enc_height: 48,
                is_keyframe: true, avc444: false, h264_aux: None,
            }),
            DisplayUpdate::GfxUncompressed(GfxUncompressedUpdate {
                capture_ms: 0,
                rects: vec![UncompressedRect {
                    x: 0, y: 0, width: 64, height: 48,
                    pixel_data: Bytes::from([10, 20, 30, 255].repeat(64 * 48)),
                }],
                width: 64, height: 48,
            }),
            DisplayUpdate::Bitmap(BitmapUpdate {
                x: 0, y: 0,
                width: NonZeroU16::new(64).unwrap(),
                height: NonZeroU16::new(48).unwrap(),
                format: PixelFormat::BgrA32,
                data: Bytes::from([10, 20, 30, 255].repeat(64 * 48)),
                stride: NonZeroUsize::new(64 * 4).unwrap(),
            }),
            DisplayUpdate::RGBAPointer(crate::RGBAPointer {
                width: 2, height: 2, hot_x: 0, hot_y: 0, data: vec![255; 16],
            }),
        ];
        for update in frames {
            let is_pointer = matches!(&update, DisplayUpdate::RGBAPointer(_));
            for fail in [false, true] {
                let mut state = GfxState::new(64, 48, false);
                state.channel_id = Some(7);
                state.caps_confirmed = true;
                state.avc420_supported = true;
                let start = Instant::now();
                state.sample_output_fps(start);
                let state = Arc::new(std::sync::Mutex::new(state));
                let encoder = UpdateEncoder::new(
                    DesktopSize { width: 64, height: 48 },
                    CmdFlags::empty(), UpdateEncoderCodecs::new(),
                ).unwrap();
                let mut writer = TestWriter { fail, bytes: 0 };
                let result = RdpServer::dispatch_display_update(
                    update.clone(), &mut writer, 1001, 1003, &mut vec![0; 4096],
                    encoder, &state, Some(GfxChannel { id: 1004, server: None }),
                ).await;
                assert_eq!(result.is_err(), fail);
                assert_eq!(writer.bytes > 0, !fail);
                assert_eq!(state.lock().unwrap().total_bytes_sent > 0, !fail && !is_pointer);
                assert_eq!(
                    state.lock().unwrap().sample_output_fps(start + Duration::from_secs(1)),
                    u32::from(!fail && !is_pointer),
                );
            }
        }
    }
}
