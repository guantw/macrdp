use core::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context as _, Result};
use ironrdp_acceptor::{Acceptor, AcceptorResult, BeginResult, DesktopSize};
use ironrdp_async::Framed;
use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_cliprdr::pdu::{FileContentsRequest, OwnedFileContentsResponse};
use ironrdp_core::{decode, encode_vec, impl_as_any};
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_displaycontrol::server::{DisplayControlHandler, DisplayControlServer};
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent};
use ironrdp_pdu::input::InputEventPdu;
use ironrdp_pdu::mcs::{SendDataIndication, SendDataRequest};
use ironrdp_pdu::rdp::capability_sets::{BitmapCodecs, CapabilitySet, CmdFlags, CodecProperty, GeneralExtraFlags};
pub use ironrdp_pdu::rdp::client_info::Credentials;
use ironrdp_pdu::rdp::headers::{ServerDeactivateAll, ShareControlPdu};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{decode_err, mcs, nego, rdp, Action, PduResult};
use ironrdp_svc::{server_encode_svc_messages, ChannelFlags, StaticChannelId, StaticChannelSet, SvcProcessor};
use ironrdp_tokio::{split_tokio_framed, unsplit_tokio_framed, FramedRead, FramedWrite, TokioFramed};
use rdpsnd::server::{RdpsndServer, RdpsndServerMessage};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, trace, warn};
use {ironrdp_dvc as dvc, ironrdp_rdpsnd as rdpsnd};

use crate::audio_input::AudioInputDvc;
use crate::clipboard::{ClipboardChannel, CliprdrServerFactory};
use crate::display::{DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates};
use crate::encoder::{UpdateEncoder, UpdateEncoderCodecs};
use crate::gfx::{GfxHandler, GfxState};
use crate::handler::RdpServerInputHandler;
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

struct DisplayControlBackend {
    display: Arc<Mutex<Box<dyn RdpServerDisplay>>>,
}

impl DisplayControlBackend {
    fn new(display: Arc<Mutex<Box<dyn RdpServerDisplay>>>) -> Self {
        Self { display }
    }
}

impl DisplayControlHandler for DisplayControlBackend {
    fn monitor_layout(&self, layout: DisplayControlMonitorLayout) {
        let display = Arc::clone(&self.display);
        task::spawn_blocking(move || display.blocking_lock().request_layout(layout));
    }
}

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
    ev_sender: mpsc::UnboundedSender<ServerEvent>,
    ev_receiver: Arc<Mutex<mpsc::UnboundedReceiver<ServerEvent>>>,
    creds: Option<Credentials>,
    local_addr: Option<SocketAddr>,
    gfx_state: Arc<std::sync::Mutex<GfxState>>,
    gfx_enabled: bool,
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
        mut sound_factory: Option<Box<dyn SoundServerFactory>>,
        mut cliprdr_factory: Option<Box<dyn CliprdrServerFactory>>,
    ) -> Self {
        let (ev_sender, ev_receiver) = ServerEvent::create_channel();
        if let Some(cliprdr) = cliprdr_factory.as_mut() {
            cliprdr.set_sender(ev_sender.clone());
        }
        if let Some(snd) = sound_factory.as_mut() {
            snd.set_sender(ev_sender.clone());
        }
        Self {
            opts,
            handler: Arc::new(std::sync::Mutex::new(handler)),
            display: Arc::new(Mutex::new(display)),
            static_channels: StaticChannelSet::new(),
            sound_factory,
            cliprdr_factory,
            ev_sender,
            ev_receiver: Arc::new(Mutex::new(ev_receiver)),
            creds: None,
            local_addr: None,
            gfx_state: Arc::new(std::sync::Mutex::new(GfxState::new(0, 0, false))),
            gfx_enabled: true,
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

        if let Some(factory) = self.sound_factory.as_deref() {
            let backend = factory.build_backend();

            acceptor.attach_static_channel(RdpsndServer::new(backend));
        }

        let dcs_backend = DisplayControlBackend::new(Arc::clone(&self.display));
        let mut dvc = dvc::DrdynvcServer::new()
            .with_dynamic_channel(AInputHandler {
                handler: Arc::clone(&self.handler),
            })
            .with_dynamic_channel(DisplayControlServer::new(Box::new(dcs_backend)));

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
        let result = self.run_connection_inner(stream).await;
        self.finish_connection().await;
        result
    }

    /// Finish cleanup after a connection ends or the owner cancels `run()`.
    /// The connection future must be dropped before calling this method.
    pub async fn finish_connection(&self) {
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
        let capabilities = capabilities::capabilities(&self.opts, size, refresh_rect);
        let mut acceptor = Acceptor::new(self.opts.security.flag(), size, capabilities, self.creds.clone());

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

                let framed = self.accept_finalize(framed, acceptor).await?;
                debug!("Shutting down TLS connection");
                let (mut tls_stream, _) = framed.into_inner();
                if let Err(e) = tls_stream.shutdown().await {
                    debug!(?e, "TLS shutdown error");
                }
            }

            BeginResult::Continue(framed) => {
                self.accept_finalize(framed, acceptor).await?;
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
        drdynvc_channel_id: Option<StaticChannelId>,
    ) -> Result<(RunState, UpdateEncoder)> {
        if let DisplayUpdate::Resize(desktop_size) = update {
            debug!(?desktop_size, "Display resize");
            encoder.set_desktop_size(desktop_size);
            deactivate_all(io_channel_id, user_channel_id, writer).await?;
            return Ok((RunState::DeactivationReactivation { desktop_size }, encoder));
        }

        // Handle GFX frames through the DVC channel
        if let DisplayUpdate::GfxFrame(ref gfx_frame) = update {
            let mut state = gfx_state.lock().unwrap();
            if state.is_ready() {
                if let Some(drdynvc_id) = drdynvc_channel_id {
                    let channel_id = state.channel_id.unwrap();
                    // All frame PDUs combined into a single ZGFX-wrapped buffer
                    let pdu_data = match GfxHandler::create_frame_pdu(&mut state, gfx_frame) {
                        Ok(data) => data,
                        Err(e) => {
                            drop(state);
                            // Client negotiated GFX without AVC420: the display layer should be
                            // sending GfxUncompressed instead. Warn once per ~5 s, drop the frame.
                            static LAST_WARN: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
                            let mut last = LAST_WARN.lock().unwrap();
                            if last.is_none_or(|t| t.elapsed() >= core::time::Duration::from_secs(5)) {
                                warn!("Dropping GfxFrame: {e}");
                                *last = Some(std::time::Instant::now());
                            }
                            return Ok((RunState::Continue, encoder));
                        }
                    };
                    drop(state); // release lock before async

                    // Send as a single DVC message (auto-fragmented by encode_dvc_messages)
                    let dvc_messages: Vec<dvc::DvcMessage> = vec![Box::new(crate::gfx::RawGfxPdu(pdu_data))];
                    let svc_messages = dvc::encode_dvc_messages(
                        channel_id,
                        dvc_messages,
                        ChannelFlags::SHOW_PROTOCOL,
                    ).context("Failed to encode DVC messages")?;

                    let data = server_encode_svc_messages(
                        svc_messages,
                        drdynvc_id,
                        user_channel_id,
                    )?;
                    writer.write_all(&data).await
                        .context("failed to write GFX frame")?;
                    gfx_state.lock().unwrap().record_frame_sent();

                    return Ok((RunState::Continue, encoder));
                }
            } else {
                drop(state);
                // GFX not ready yet, fall through to bitmap encoding
                trace!("GFX not ready, falling back to bitmap path");
            }
        }

        // Handle GFX uncompressed dirty rect updates through the DVC channel
        if let DisplayUpdate::GfxUncompressed(ref uncompressed) = update {
            let mut state = gfx_state.lock().unwrap();
            if state.is_ready() {
                if let Some(drdynvc_id) = drdynvc_channel_id {
                    let channel_id = state.channel_id.unwrap();
                    let pdu_data = GfxHandler::create_uncompressed_pdu(&mut state, uncompressed);
                    let has_frame = !pdu_data.is_empty();
                    drop(state);

                    let dvc_messages: Vec<dvc::DvcMessage> = vec![Box::new(crate::gfx::RawGfxPdu(pdu_data))];
                    let svc_messages = dvc::encode_dvc_messages(
                        channel_id,
                        dvc_messages,
                        ChannelFlags::SHOW_PROTOCOL,
                    ).context("Failed to encode DVC messages")?;

                    let data = server_encode_svc_messages(
                        svc_messages,
                        drdynvc_id,
                        user_channel_id,
                    )?;
                    writer.write_all(&data).await
                        .context("failed to write GFX uncompressed frame")?;
                    if has_frame {
                        gfx_state.lock().unwrap().record_frame_sent();
                    }

                    return Ok((RunState::Continue, encoder));
                }
            } else {
                drop(state);
                trace!("GFX not ready for uncompressed, falling back to bitmap path");
            }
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
        drdynvc_channel_id: Option<StaticChannelId>,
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
                    &mut buffer, encoder, gfx_state, drdynvc_channel_id,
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
        &mut self,
        events: &mut Vec<ServerEvent>,
        writer: &mut impl FramedWrite,
        user_channel_id: u16,
    ) -> Result<RunState> {
        // Avoid wave message queuing up and causing extra delays.
        // This is a naive solution, better solutions should compute the actual delay, add IO priority, encode audio, use UDP etc.
        // 4 frames should roughly corresponds to hundreds of ms in regular setups.
        let mut wave_limit = 4;
        for event in events.drain(..) {
            trace!(kind = ?std::mem::discriminant(&event), "Dispatching");
            match event {
                ServerEvent::Quit(reason) => {
                    debug!("Got quit event: {reason}");
                    return Ok(RunState::Disconnect);
                }
                ServerEvent::GetLocalAddr(tx) => {
                    let _ = tx.send(self.local_addr);
                }
                ServerEvent::SetCredentials(creds) => {
                    self.set_credentials(Some(creds));
                }
                ServerEvent::Rdpsnd(s) => {
                    let Some(rdpsnd) = self.get_svc_processor::<RdpsndServer>() else {
                        warn!("No rdpsnd channel, dropping event");
                        continue;
                    };
                    let msgs = match s {
                        RdpsndServerMessage::Wave(data, ts) => {
                            if wave_limit == 0 {
                                debug!("Dropping wave");
                                continue;
                            }
                            wave_limit -= 1;
                            match rdpsnd.wave(data, ts) {
                                Ok(msgs) => msgs,
                                Err(e) => {
                                    // Wave before handshake complete — drop silently
                                    debug!("Dropping wave: {e}");
                                    continue;
                                }
                            }
                        }
                        RdpsndServerMessage::SetVolume { left, right } => {
                            rdpsnd.set_volume(left, right).context("failed to send rdpsnd event")?
                        }
                        RdpsndServerMessage::Close => {
                            rdpsnd.close().context("failed to send rdpsnd event")?
                        }
                        RdpsndServerMessage::Error(error) => {
                            error!(?error, "Handling rdpsnd event");
                            continue;
                        }
                    };
                    let channel_id = self
                        .get_channel_id_by_type::<RdpsndServer>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let data = server_encode_svc_messages(msgs.into(), channel_id, user_channel_id)?;
                    writer.write_all(&data).await?;
                }
                ServerEvent::Clipboard(c) => {
                    let Some(channel) = self.get_svc_processor::<ClipboardChannel>() else {
                        warn!("No clipboard channel, dropping event");
                        continue;
                    };
                    let cliprdr = &channel.inner;
                    let msgs = match c {
                        ClipboardMessage::SendInitiateCopy(formats) => cliprdr.initiate_copy(&formats),
                        ClipboardMessage::SendFormatData(data) => cliprdr.submit_format_data(data),
                        ClipboardMessage::SendInitiatePaste(format) => cliprdr.initiate_paste(format),
                        ClipboardMessage::Error(error) => {
                            error!(?error, "Handling clipboard event");
                            continue;
                        }
                    }
                    .context("failed to send clipboard event")?;
                    let channel_id = self
                        .get_channel_id_by_type::<ClipboardChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let data = server_encode_svc_messages(msgs.into(), channel_id, user_channel_id)?;
                    writer.write_all(&data).await?;
                }
                ServerEvent::ClipboardFileContents(response) => {
                    let stream = response.stream_id();
                    let bytes = response.data().len();
                    let Some(channel) = self.get_svc_processor::<ClipboardChannel>() else {
                        warn!(stream, "CLIPRDR no channel for file contents response");
                        continue;
                    };
                    let msgs = channel.inner
                        .submit_file_contents(response)
                        .context("failed to submit file contents")?;
                    let channel_id = self
                        .get_channel_id_by_type::<ClipboardChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let data = server_encode_svc_messages(msgs.into(), channel_id, user_channel_id)?;
                    writer.write_all(&data).await?;
                    info!(target: "clipboard_files", stream, bytes, "CLIPRDR sent file contents response");
                }
                ServerEvent::ClipboardFileLock | ServerEvent::ClipboardFileUnlock => {
                    let Some(channel) = self.get_svc_processor::<ClipboardChannel>() else {
                        continue;
                    };
                    let message = if matches!(event, ServerEvent::ClipboardFileLock) {
                        channel.lock_files()
                    } else {
                        channel.unlock_files()
                    };
                    if let Some(message) = message {
                        let channel_id = self.get_channel_id_by_type::<ClipboardChannel>()
                            .ok_or_else(|| anyhow!("SVC channel not found"))?;
                        let data = server_encode_svc_messages(vec![message], channel_id, user_channel_id)?;
                        writer.write_all(&data).await?;
                    }
                }
                ServerEvent::ClipboardFileContentsRequest(request) => {
                    let channel_id = self
                        .get_channel_id_by_type::<ClipboardChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let stream = request.stream_id;
                    let channel = self.get_svc_processor::<ClipboardChannel>()
                        .ok_or_else(|| anyhow!("SVC channel not found"))?;
                    let id = channel.active_id;
                    let svc_msg = channel.request_contents(request);
                    let data = server_encode_svc_messages(
                        vec![svc_msg],
                        channel_id,
                        user_channel_id,
                    )?;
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
        let drdynvc_channel_id = self.get_channel_id_by_type::<dvc::DrdynvcServer>()
            .or_else(|| self.get_channel_id_by_type::<AudioInputDvc>());

        let s = Rc::new(Mutex::new(self));

        let this = Rc::clone(&s);
        let dispatch_pdu = async move {
            loop {
                let (action, bytes) = reader.read_pdu().await?;
                let mut this = this.lock().await;
                match this
                    .dispatch_pdu(action, bytes, &mut writer, io_channel_id, user_channel_id)
                    .await?
                {
                    RunState::Continue => continue,
                    state => break Ok(state),
                }
            }
        };

        let dispatch_display = Self::dispatch_display_updates(
            display_updates, &mut display_writer, user_channel_id, io_channel_id,
            encoder, &gfx_state, drdynvc_channel_id,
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
                let mut this = this.lock().await;
                match this
                    .dispatch_server_events(&mut events, &mut event_writer, user_channel_id)
                    .await?
                {
                    RunState::Continue => continue,
                    state => break Ok(state),
                }
            }
        };

        let state = tokio::select!(
            state = dispatch_pdu => state,
            state = dispatch_display => state,
            state = dispatch_events => state,
        );

        debug!("End of client loop: {state:?}");
        state
    }

    async fn client_accepted<R, W>(
        &mut self,
        reader: &mut Framed<R>,
        writer: &mut Framed<W>,
        result: AcceptorResult,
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
            display.set_client_monitor_count(result.client_monitor_count).await?;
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

        self.static_channels = result.static_channels;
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
            .client_loop(reader, writer, result.io_channel_id, result.user_channel_id, encoder)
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

                if let Some(svc) = self.static_channels.get_by_channel_id_mut(data.channel_id) {
                    let response_pdus = svc.process(&data.user_data)?;
                    let response = server_encode_svc_messages(response_pdus, data.channel_id, user_channel_id)?;
                    writer.write_all(&response).await?;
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

    async fn accept_finalize<S>(&mut self, mut framed: TokioFramed<S>, mut acceptor: Acceptor) -> Result<TokioFramed<S>>
    where
        S: AsyncRead + AsyncWrite + Sync + Send + Unpin,
    {
        loop {
            let (new_framed, result) = ironrdp_acceptor::accept_finalize(framed, &mut acceptor)
                .await
                .context("failed to accept client during finalize")?;

            let (mut reader, mut writer) = split_tokio_framed(new_framed);

            match self.client_accepted(&mut reader, &mut writer, result).await? {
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
                        core::mem::take(&mut self.static_channels),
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
        self.creds = creds
    }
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
    async fn output_fps_counts_sent_frames_but_not_pointers_or_failed_writes() {
        let frames = [
            DisplayUpdate::GfxFrame(GfxFrameUpdate {
                h264_data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88]),
                width: 64, height: 48, enc_width: 64, enc_height: 48,
                is_keyframe: true, avc444: false, h264_aux: None,
            }),
            DisplayUpdate::GfxUncompressed(GfxUncompressedUpdate {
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
                    encoder, &state, Some(1004),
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
