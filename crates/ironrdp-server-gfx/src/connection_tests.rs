//! Protocol tests with an in-process client, synthetic pixels and recorded input.
//! No screen capture, power assertions, OS input injection or external hosts.

use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use ironrdp_connector::sspi::{self, credssp, generator::GeneratorState};
use ironrdp_connector::{ClientConnector, ClientConnectorState, Config, Credentials as ClientCredentials, Sequence};
use ironrdp_pdu::gcc::KeyboardType;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::rdp::{headers::ShareDataPdu, refresh_rectangle::RefreshRectanglePdu};
use ironrdp_pdu::Action;
use ironrdp_tokio::{
    connect_begin, connect_finalize, mark_as_upgraded, FramedWrite, NetworkClient, TokioFramed,
};
use tokio::net::TcpStream;
use tokio_rustls::{rustls, TlsAcceptor, TlsConnector};

use crate::{
    BitmapUpdate, Credentials, DesktopSize, DisplayUpdate, KeyboardEvent, MouseEvent, PixelFormat,
    RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, ServerEvent,
};

#[derive(Default)]
struct Observations {
    display_attempts: AtomicUsize,
    live_displays: AtomicUsize,
    keys: AtomicUsize,
    click: std::sync::Mutex<Option<(u16, u16)>>,
    side_drag: std::sync::Mutex<Vec<MouseEvent>>,
    fail_next_display: AtomicBool,
    end_display: tokio::sync::Notify,
    sessions_started: AtomicUsize,
    sessions_finished: AtomicUsize,
    keys_held: AtomicBool,
    client_monitor_count: AtomicUsize,
}

struct TestDisplay {
    observations: Arc<Observations>,
    refresh: tokio::sync::watch::Sender<()>,
    size: DesktopSize,
    session_active: bool,
}

#[async_trait::async_trait]
impl RdpServerDisplay for TestDisplay {
    fn refresh_rect_signal(&self) -> Option<&tokio::sync::watch::Sender<()>> {
        Some(&self.refresh)
    }

    async fn connection_started(&mut self) {
        assert!(!self.session_active);
        self.session_active = true;
        self.observations.sessions_started.fetch_add(1, Ordering::SeqCst);
    }

    async fn set_client_monitor_count(&mut self, count: usize) -> Result<()> {
        assert!(self.session_active, "monitor policy requires an authenticated session");
        assert_eq!(self.observations.live_displays.load(Ordering::SeqCst), 0);
        self.observations.client_monitor_count.store(count, Ordering::SeqCst);
        Ok(())
    }

    async fn connection_closed(&mut self) {
        if self.session_active {
            // End actions must run after capture teardown and all key releases.
            assert_eq!(self.observations.live_displays.load(Ordering::SeqCst), 0);
            assert!(!self.observations.keys_held.load(Ordering::SeqCst));
            self.session_active = false;
            self.observations.sessions_finished.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn size(&mut self) -> DesktopSize {
        self.size
    }

    fn set_resolution(&mut self, resolution: &str) {
        self.size = match resolution {
            "80x60" => DesktopSize {
                width: 80,
                height: 60,
            },
            "auto" => DesktopSize {
                width: 64,
                height: 48,
            },
            _ => panic!("unexpected test resolution: {resolution}"),
        };
    }

    async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
        self.observations
            .display_attempts
            .fetch_add(1, Ordering::SeqCst);
        if self
            .observations
            .fail_next_display
            .swap(false, Ordering::SeqCst)
        {
            anyhow::bail!("No display found");
        }
        self.observations
            .live_displays
            .fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(TestUpdates {
            observations: Arc::clone(&self.observations),
            refresh: self.refresh.subscribe(),
            sent: false,
        }))
    }
}

struct TestUpdates {
    observations: Arc<Observations>,
    refresh: tokio::sync::watch::Receiver<()>,
    sent: bool,
}

impl Drop for TestUpdates {
    fn drop(&mut self) {
        self.observations
            .live_displays
            .fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for TestUpdates {
    async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
        if std::mem::replace(&mut self.sent, true) {
            tokio::select! {
                result = self.refresh.changed() => result?,
                _ = self.observations.end_display.notified() => anyhow::bail!("display source closed"),
            }
        }
        Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width: NonZeroU16::new(64).unwrap(),
            height: NonZeroU16::new(48).unwrap(),
            format: PixelFormat::BgrA32,
            data: Bytes::from([10, 20, 30, 255].repeat(64 * 48)),
            stride: NonZeroUsize::new(64 * 4).unwrap(),
        })))
    }
}

struct TestInput(Arc<Observations>);

impl RdpServerInputHandler for TestInput {
    fn keyboard(&mut self, event: KeyboardEvent) {
        if matches!(event, KeyboardEvent::Pressed { code: 0x1e, .. }) {
            self.0.keys.fetch_add(1, Ordering::SeqCst);
            self.0.keys_held.store(true, Ordering::SeqCst);
        }
    }
    fn mouse(&mut self, event: MouseEvent) {
        self.0.side_drag.lock().unwrap().push(event);
    }
    fn mouse_at(&mut self, event: MouseEvent, x: u16, y: u16) {
        if matches!(event, MouseEvent::LeftPressed) {
            *self.0.click.lock().unwrap() = Some((x, y));
        } else {
            assert_eq!((x, y), (31, 18));
            self.mouse(event);
        }
    }
    fn release_all(&mut self) {
        self.0.keys_held.store(false, Ordering::SeqCst);
    }
}

struct NoExternalNetwork;

impl NetworkClient for NoExternalNetwork {
    async fn send(
        &mut self,
        _: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> ironrdp_connector::ConnectorResult<Vec<u8>> {
        panic!("local NTLM test unexpectedly requested an external authentication service");
    }
}

#[allow(deprecated)]
fn client_config(nla: bool, username: &str, password: &str) -> Config {
    Config {
        desktop_size: ironrdp_connector::DesktopSize {
            width: 64,
            height: 48,
        },
        desktop_scale_factor: 100,
        monitor_layout: None,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: true,
        enable_standard_rdp_security: false,
        connection_type: ironrdp_pdu::gcc::ConnectionType::Lan,
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::empty(),
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        dynamic_time_zone: None,
        compression_type: None,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: ironrdp_pdu::gcc::RdpVersion::V10_7,
        enable_tls: true,
        enable_credssp: nla,
        credentials: ClientCredentials::UsernamePassword {
            username: username.into(),
            password: password.into(),
        },
        // Windows clients may qualify the configured local account with their PC name.
        domain: Some("CLIENT-PC".into()),
        client_build: 19045,
        client_name: "connection-test".into(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        platform: MajorPlatformType::WINDOWS,
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: false,
        performance_flags: Default::default(),
        license_cache: None,
        timezone_info: Default::default(),
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
}

#[derive(Debug)]
struct CredsspMessage;

impl ironrdp_pdu::PduHint for CredsspMessage {
    fn find_size(&self, bytes: &[u8]) -> ironrdp_core::DecodeResult<Option<(bool, usize)>> {
        match credssp::TsRequest::read_length(bytes) {
            Ok(length) => Ok(Some((true, length))),
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
            Err(error) => Err(ironrdp_core::other_err!("test CredSSP message", source: error)),
        }
    }
}

/// The generic connector uses Negotiate, which probes DNS even for local accounts.
/// Drive the same CredSSP exchange with NTLM explicitly to keep this test self-contained.
async fn authenticate_local_account(
    framed: &mut TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>,
    connector: &mut ClientConnector,
    public_key: Vec<u8>,
    username: &str,
    password: &str,
) -> Result<()> {
    let credentials = sspi::AuthIdentity {
        username: sspi::Username::new(username, Some("CLIENT-PC"))?,
        password: password.to_owned().into(),
    };
    let mut client = credssp::CredSspClient::new(
        public_key,
        credentials.into(),
        credssp::CredSspMode::WithCredentials,
        // The original domain-qualified local account case uses bare NTLM.
        // Negotiate now adds a SPNEGO envelope and matches fully qualified principals.
        credssp::ClientMode::Ntlm(sspi::ntlm::NtlmConfig::new("localhost".into())),
        "TERMSRV/localhost".into(),
    )?;
    let mut request = credssp::TsRequest::default();
    loop {
        let state = match client.process(request).start() {
            GeneratorState::Completed(result) => result?,
            GeneratorState::Suspended(_) => anyhow::bail!("NTLM requested external authentication"),
        };
        let (message, finished) = match state {
            credssp::ClientState::ReplyNeeded(message) => (message, false),
            credssp::ClientState::FinalMessage(message) => (message, true),
        };
        let mut bytes = vec![0; usize::from(message.buffer_len()?)];
        message.encode_ts_request(bytes.as_mut_slice())?;
        framed.write_all(&bytes).await?;
        if finished {
            break;
        }
        request = credssp::TsRequest::from_buffer(&framed.read_by_hint(&CredsspMessage).await?)?;
    }
    // The server selects HYBRID_EX, which sends an explicit result before MCS setup.
    #[derive(Debug)]
    struct EarlyAuth;
    impl ironrdp_pdu::PduHint for EarlyAuth {
        fn find_size(&self, _: &[u8]) -> ironrdp_core::DecodeResult<Option<(bool, usize)>> {
            Ok(Some((true, credssp::EARLY_USER_AUTH_RESULT_PDU_SIZE)))
        }
    }
    let bytes = framed.read_by_hint(&EarlyAuth).await?;
    anyhow::ensure!(
        matches!(
            credssp::EarlyUserAuthResult::from_buffer(&bytes[..])?,
            credssp::EarlyUserAuthResult::Success
        ),
        "NLA authentication rejected"
    );
    connector.mark_credssp_as_done();
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Expected {
    AuthenticationRejected,
    DisplayRejected,
    Frame,
}

fn test_tls() -> (TlsAcceptor, Arc<rustls::ClientConfig>, Vec<u8>) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = certified.cert.der().clone();
    let public_key = certified.key_pair.public_key_raw().to_vec();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server_tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()).into(),
        )
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let client_tls = Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );

    (TlsAcceptor::from(Arc::new(server_tls)), client_tls, public_key)
}

#[tokio::test]
async fn authenticated_sessions_deliver_frames_and_input_and_survive_failed_reconnects() {
    let (server_tls, client_tls, public_key) = test_tls();
    let observations = Arc::new(Observations::default());
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(server_tls, public_key.clone())
        .with_input_handler(TestInput(Arc::clone(&observations)))
        .with_display_handler(TestDisplay {
            observations: Arc::clone(&observations),
            refresh: tokio::sync::watch::Sender::new(()),
            session_active: false,
            size: DesktopSize {
                width: 64,
                height: 48,
            },
        })
        .build();
    let gfx_state = Arc::new(std::sync::Mutex::new(crate::gfx::GfxState::new(
        64, 48, false,
    )));
    server.set_gfx_state(Arc::clone(&gfx_state));
    server.set_credentials(Some(Credentials {
        username: "viewer".into(),
        password: "test-password".into(),
        domain: None,
    }));
    let events = server.event_sender().clone();
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

    let clients = async {
        let mut cancel_tx = Some(cancel_tx);
        let (tx, rx) = tokio::sync::oneshot::channel();
        events.send(ServerEvent::GetLocalAddr(tx)).unwrap();
        let address = rx.await.unwrap().unwrap();
        // A client closing halfway through the TPKT header must not prevent the next
        // real RDP connection from reaching authentication and display initialization.
        let mut probe = TcpStream::connect(address).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut probe, &[0x03, 0x00])
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut probe)
            .await
            .unwrap();
        drop(probe);
        let cases = [
            (false, "viewer", "", Expected::AuthenticationRejected),
            (
                false,
                "viewer",
                "incorrect",
                Expected::AuthenticationRejected,
            ),
            (
                true,
                "viewer",
                "incorrect",
                Expected::AuthenticationRejected,
            ),
            (true, "viewer", "test-password", Expected::DisplayRejected),
            (true, "viewer", "test-password", Expected::Frame),
            (true, "viewer", "test-password", Expected::Frame),
            (false, "viewer", "test-password", Expected::Frame),
            (
                true,
                "different-user",
                "test-password",
                Expected::AuthenticationRejected,
            ),
            (true, "viewer", "test-password", Expected::Frame),
        ];
        let mut successful_connections = 0;
        for (nla, username, password, expected) in cases {
            eprintln!("Starting protocol case: NLA={nla}, {expected:?}");
            let expected_size = if matches!(expected, Expected::Frame) {
                successful_connections += 1;
                let (mode, size) = match successful_connections {
                    1 => (None, (64, 48)),
                    2 => (Some("80x60"), (80, 60)),
                    3 => (Some("auto"), (64, 48)),
                    4 => (None, (64, 48)),
                    _ => unreachable!(),
                };
                gfx_state.lock().unwrap().resolution = mode.map(str::to_owned);
                size
            } else {
                (64, 48)
            };
            let attempts_before = observations.display_attempts.load(Ordering::SeqCst);
            let monitors_before = observations.client_monitor_count.load(Ordering::SeqCst);
            let client_monitor_count = match successful_connections {
                2 => Some(1),
                3 => Some(2),
                _ => None,
            };
            observations.fail_next_display.store(
                matches!(expected, Expected::DisplayRejected),
                Ordering::SeqCst,
            );
            let stream = TcpStream::connect(address).await.unwrap();
            let mut config = client_config(nla, username, password);
            if successful_connections == 1 && matches!(expected, Expected::Frame) {
                // Raw surface bits let us compare the actual pixels across both redraws.
                config.bitmap = Some(ironrdp_connector::BitmapConfig {
                    lossy_compression: false, color_depth: 32, drawing_orders: false,
                    codecs: ironrdp_pdu::rdp::capability_sets::BitmapCodecs(Vec::new()),
                });
            }
            let mut connector = ClientConnector::new(config, stream.local_addr().unwrap());
            let mut framed = TokioFramed::new(stream);
            let mut negotiation = ironrdp_core::WriteBuf::new();
            connector.step_no_input(&mut negotiation).unwrap();
            framed.write_all(negotiation.filled()).await.unwrap();
            let (_, reply) = framed.read_pdu().await.unwrap();
            let ironrdp_pdu::x224::X224(ironrdp_pdu::nego::ConnectionConfirm::Response { flags, .. }) =
                ironrdp_core::decode(&reply).unwrap() else { panic!("negotiation rejected") };
            assert!(flags.contains(ironrdp_pdu::nego::ResponseFlags::EXTENDED_CLIENT_DATA_SUPPORTED),
                "clients need this flag before they can send their monitor layout");
            negotiation.clear();
            connector.step(&reply, None, &mut negotiation).unwrap();
            let upgrade = connect_begin(&mut framed, &mut connector).await.unwrap();
            let stream = framed.into_inner_no_leftover();
            let tls = TlsConnector::from(Arc::clone(&client_tls))
                .connect("localhost".try_into().unwrap(), stream)
                .await
                .unwrap();
            let mut framed = TokioFramed::new(tls);
            let upgraded = mark_as_upgraded(upgrade, &mut connector);
            let result: Result<_> = async {
                if nla {
                    authenticate_local_account(
                        &mut framed,
                        &mut connector,
                        public_key.clone(),
                        username,
                        password,
                    )
                    .await?;
                }
                // Exercise CS_MONITOR through the real TLS handshake. The stock
                // connector only emits a single-screen request without this block.
                let mut initial = ironrdp_core::WriteBuf::new();
                connector.step_no_input(&mut initial)?;
                if let Some(count) = client_monitor_count {
                    let ClientConnectorState::BasicSettingsExchangeWaitResponse { connect_initial } =
                        &mut connector.state else { panic!("expected the initial GCC request") };
                    let mut blocks = connect_initial.conference_create_request.gcc_blocks().clone();
                    blocks.monitor = Some(ironrdp_pdu::gcc::ClientMonitorData {
                        monitors: (0..count).map(|index| ironrdp_pdu::gcc::Monitor {
                            left: index * 1024, top: 0, right: (index + 1) * 1024 - 1, bottom: 767,
                            flags: if index == 0 { ironrdp_pdu::gcc::MonitorFlags::PRIMARY }
                                else { ironrdp_pdu::gcc::MonitorFlags::empty() },
                        }).collect(),
                    });
                    *connect_initial = ironrdp_pdu::mcs::ConnectInitial::with_gcc_blocks(blocks)?;
                    initial.clear();
                    ironrdp_connector::encode_x224_packet(connect_initial, &mut initial)?;
                }
                framed.write_all(initial.filled()).await?;
                Ok(connect_finalize(
                    upgraded,
                    connector,
                    &mut framed,
                    &mut NoExternalNetwork,
                    "localhost".to_owned().into(),
                    public_key.clone(),
                    None,
                )
                .await?.into_connected()?)
            }
            .await;

            if matches!(expected, Expected::AuthenticationRejected) {
                assert_eq!(observations.client_monitor_count.load(Ordering::SeqCst), monitors_before);
                assert!(
                    result.is_err(),
                    "unauthenticated session accepted (NLA={nla})"
                );
                assert_eq!(
                    observations.display_attempts.load(Ordering::SeqCst),
                    attempts_before
                );
                assert_eq!(
                    observations.sessions_started.load(Ordering::SeqCst),
                    observations.sessions_finished.load(Ordering::SeqCst),
                );
            } else {
                let result = result.unwrap_or_else(|error| {
                    panic!("valid credentials rejected (NLA={nla}): {error:?}")
                });
                assert_eq!(
                    (result.desktop_size.width, result.desktop_size.height),
                    expected_size
                );
                {
                    let gfx = gfx_state.lock().unwrap();
                    assert_eq!((gfx.width, gfx.height), expected_size);
                }
                let received_frame = loop {
                    match framed.read_pdu().await {
                        Ok((Action::FastPath, bytes)) => break Some(bytes),
                        Ok(_) => continue,
                        Err(_) => break None,
                    }
                };
                assert_eq!(observations.client_monitor_count.load(Ordering::SeqCst),
                    client_monitor_count.unwrap_or(1) as usize);
                assert_eq!(
                    received_frame.is_some(),
                    matches!(expected, Expected::Frame),
                    "{expected:?}, NLA={nla}"
                );
                assert_eq!(
                    observations.display_attempts.load(Ordering::SeqCst),
                    attempts_before + 1
                );
                if let Some(first_frame) = received_frame {
                    if successful_connections == 1 {
                        // The desktop is static. Only the client's request can produce a second bitmap.
                        let mut request = ironrdp_core::WriteBuf::new();
                        let refresh = ShareDataPdu::RefreshRectangle(RefreshRectanglePdu {
                            areas_to_refresh: vec![InclusiveRectangle { left: 0, top: 0, right: 63, bottom: 47 }],
                        });
                        ironrdp_pdu::rdp::headers::encode_share_data(result.user_channel_id, result.io_channel_id,
                            0, refresh, &mut request).unwrap();
                        framed.write_all(request.filled()).await.unwrap();
                        loop {
                            let pdu = tokio::time::timeout(Duration::from_secs(3), framed.read_pdu())
                                .await.expect("client redraw request was not answered").unwrap();
                            if let (Action::FastPath, repaint) = pdu {
                                assert_eq!(repaint, first_frame, "the static bitmap must be redrawn");
                                break;
                            }
                        }
                    }
                    assert_eq!(gfx_state.lock().unwrap().client_name, "connection-test");
                    use ironrdp_pdu::input::{mouse::PointerFlags, MousePdu};
                    let click = FastPathInput::single(FastPathInputEvent::MouseEvent(MousePdu {
                        flags: PointerFlags::LEFT_BUTTON | PointerFlags::DOWN,
                        x_position: 25, y_position: 17, number_of_wheel_rotation_units: 0,
                    }));
                    framed.write_all(&ironrdp_core::encode_vec(&click).unwrap()).await.unwrap();
                    use ironrdp_pdu::input::{mouse_x::PointerXFlags, MouseXPdu};
                    let side = FastPathInput::single(FastPathInputEvent::MouseEventEx(MouseXPdu {
                        flags: PointerXFlags::BUTTON1 | PointerXFlags::DOWN,
                        x_position: 31, y_position: 18,
                    }));
                    framed.write_all(&ironrdp_core::encode_vec(&side).unwrap()).await.unwrap();
                    // Single fast-path MouseRel event, MOVE | XBUTTON1 up, dx=-4, dy=2.
                    // The client encoder emits only the header for this event type.
                    framed.write_all(&[0x04, 9, 0xa0, 1, 8, 0xfc, 0xff, 2, 0]).await.unwrap();
                    // This client receives bitmap updates without GFX frame ACKs.
                    #[cfg(target_os = "macos")]
                    assert!(gfx_state.lock().unwrap().tcp_rtt_ms().is_some());
                    let keys_before = observations.keys.load(Ordering::SeqCst);
                    let key = FastPathInput::single(FastPathInputEvent::KeyboardEvent(
                        KeyboardFlags::empty(),
                        0x1e,
                    ));
                    framed
                        .write_all(&ironrdp_core::encode_vec(&key).unwrap())
                        .await
                        .unwrap();
                    while observations.keys.load(Ordering::SeqCst) == keys_before {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    assert_eq!(observations.click.lock().unwrap().take(), Some((25, 17)));
                    let drag = std::mem::take(&mut *observations.side_drag.lock().unwrap());
                    assert!(matches!(drag.as_slice(), [MouseEvent::Button4Pressed,
                        MouseEvent::RelMove { x: -4, y: 2 }, MouseEvent::Button4Released]));
                    if successful_connections == 1 {
                        // Keep the peer open. A terminal display error must release this session
                        // (including the held key) so the following client can connect.
                        observations.end_display.notify_one();
                        tokio::time::timeout(Duration::from_secs(3), async {
                            while framed.read_pdu().await.is_ok() {}
                        }).await.expect("failed display kept the client connected");
                    }
                    if successful_connections == 4 {
                        // Match the core's stop-service path: cancel the server future
                        // while a client is still connected, then finish its session.
                        cancel_tx.take().unwrap().send(()).unwrap();
                        while observations.sessions_finished.load(Ordering::SeqCst)
                            != observations.sessions_started.load(Ordering::SeqCst)
                        {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    }
                }
            }
            drop(framed);
            while observations.sessions_finished.load(Ordering::SeqCst)
                != observations.sessions_started.load(Ordering::SeqCst)
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        let serve = async {
            tokio::select! {
                result = server.run() => result.unwrap(),
                _ = cancel_rx => {}
            }
            server.finish_connection().await;
        };
        tokio::join!(serve, clients);
    })
    .await
    .expect("RDP protocol test stalled");
    #[cfg(target_os = "macos")]
    assert_eq!(gfx_state.lock().unwrap().tcp_rtt_ms(), None);
    assert_eq!(observations.keys.load(Ordering::SeqCst), 4);
    assert_eq!(observations.live_displays.load(Ordering::SeqCst), 0);
    assert_eq!(observations.sessions_started.load(Ordering::SeqCst), 5);
    assert_eq!(observations.sessions_finished.load(Ordering::SeqCst), 5);
}

// A real client must still get graphics when UDP is declined or its port
// is occupied. On a successful switch, the ACK must return on the tunnel.
#[tokio::test]
async fn reliable_graphics_and_tcp_fallback() -> Result<()> {
    use ironrdp_connector::MultitransportResult;
    use ironrdp_dvc::{pdu::SoftSyncTunnelType, DrdynvcClient};
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_pdu::gcc::MultiTransportFlags as Mt;
    use ironrdp_rdpeudp_tokio::{connect_udp, TunnelConfig, UdpTransportConfig};
    use tokio::sync::mpsc;

    struct Source(Option<mpsc::Receiver<DisplayUpdate>>);
    #[async_trait::async_trait]
    impl RdpServerDisplay for Source {
        async fn size(&mut self) -> DesktopSize { DesktopSize { width: 64, height: 48 } }
        async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
            Ok(Box::new(Source(self.0.take())))
        }
    }
    #[async_trait::async_trait]
    impl RdpServerDisplayUpdates for Source {
        async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
            Ok(self.0.as_mut().unwrap().recv().await)
        }
    }
    struct Viewer(mpsc::Sender<DisplayUpdate>);
    impl GraphicsPipelineHandler for Viewer {
        fn on_capabilities_confirmed(&mut self, _: &ironrdp_egfx::pdu::CapabilitySet) {
            self.0.try_send(DisplayUpdate::GfxUncompressed(crate::GfxUncompressedUpdate {
                capture_ms: 0, width: 64, height: 48,
                rects: vec![crate::UncompressedRect {
                    x: 0, y: 0, width: 64, height: 48,
                    pixel_data: Bytes::from((0..64*48*4).map(|x| (x % 251) as u8).collect::<Vec<_>>()),
                }],
            })).unwrap();
        }
    }

    let (tls, client_tls, public_key) = test_tls();
    #[derive(Clone, Copy, PartialEq)]
    enum Path { Auto, Udp, Declined, NoTunnel, Occupied, Disabled }
    for path in [Path::Auto, Path::Udp, Path::Declined, Path::NoTunnel, Path::Occupied, Path::Disabled] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let _block = if path == Path::Occupied { Some(tokio::net::UdpSocket::bind(address).await?) } else { None };
        let (tx, rx) = mpsc::channel(1);
        let mut server = RdpServer::builder()
            .with_addr(address)
            .with_hybrid(tls.clone(), public_key.clone())
            .with_no_input()
            .with_display_handler(Source(Some(rx)))
            .build();
        server.set_udp_enabled(path != Path::Disabled);
        // Auto must deliver the first frame immediately on TCP even when
        // both negotiations have succeeded.
        server.set_prefer_udp(path != Path::Auto);
        server.set_credentials(Some(Credentials {
            username: "viewer".into(), password: "test-password".into(), domain: None,
        }));
        let gfx = server.gfx_state().clone();
        let client = async {
            let stream = TcpStream::connect(address).await?;
            let mut config = client_config(true, "viewer", "test-password");
            config.domain = None;
            config.multitransport_flags = Some(Mt::TRANSPORT_TYPE_UDP_FECR | Mt::SOFT_SYNC_TCP_TO_UDP);
            config.support_dyn_vc_gfx_protocol = true;
            let mut dvc = DrdynvcClient::new().with_dynamic_channel(
                GraphicsPipelineClient::new(Box::new(Viewer(tx)), None),
            );
            let tunnel = SoftSyncTunnelType::RELIABLE_UDP;
            dvc.enable_soft_sync_tunnel(tunnel);
            let mut connector = ClientConnector::new(config, stream.local_addr()?).with_static_channel(dvc);
            let mut framed = TokioFramed::new(stream);
            let upgrade = connect_begin(&mut framed, &mut connector).await?;
            let tls = TlsConnector::from(Arc::clone(&client_tls))
                .connect("localhost".try_into()?, framed.into_inner_no_leftover()).await?;
            let mut framed = TokioFramed::new(tls);
            let upgraded = mark_as_upgraded(upgrade, &mut connector);
            let mut udp = None;
            let mut offered = false;
            let mut result = ironrdp_async::connect_finalize_with_multitransport(
                upgraded, connector, &mut framed, &mut NoExternalNetwork,
                "localhost".to_owned().into(), public_key.clone(), None,
                async |request, soft_sync| {
                    offered = true;
                    assert!(soft_sync);
                    // A positive response alone must never move the channel.
                    if path == Path::NoTunnel {
                        return Ok(MultitransportResult::Success);
                    }
                    if path == Path::Declined {
                        return Ok(MultitransportResult::Failure(
                            ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT,
                        ));
                    }
                    let tunnel = TunnelConfig {
                        request_id: request.request_id, security_cookie: request.security_cookie,
                    };
                    udp = Some(connect_udp(UdpTransportConfig::new(address, "localhost".into(), tunnel)).await.unwrap());
                    Ok(MultitransportResult::Success)
                },
            ).await?.into_connected()?;
            assert_eq!(offered, !matches!(path, Path::Occupied | Path::Disabled));
            let mut received_cookie = false;
            let id = result.static_channels.get_channel_id_by_type::<DrdynvcClient>().unwrap();
            let svc = result.static_channels.get_by_channel_id_mut(id).unwrap();
            loop {
                let dvc = svc.channel_processor_downcast_mut::<DrdynvcClient>().unwrap();
                if dvc.switched_to_tunnel(tunnel) {
                    let udp = udp.as_mut().unwrap();
                    let response = dvc.process_tunnel(tunnel, &udp.recv().await.unwrap())?;
                    for message in response.messages() {
                        udp.send(message.encode_unframed_pdu()?).await?;
                    }
                } else {
                    let (action, pdu) = framed.read_pdu().await?;
                    if action != Action::X224 { continue; }
                    let data = ironrdp_pdu::mcs::decode_send_data_indication(&pdu)?;
                    if data.channel_id != id {
                        if let Ok(header) = ironrdp_pdu::rdp::headers::decode_share_data(data) {
                            if let ShareDataPdu::SaveSessionInfo(info) = header.pdu {
                                if let ironrdp_pdu::rdp::session_info::InfoData::LogonExtended(logon) = info.info_data {
                                    received_cookie = logon.auto_reconnect.is_some();
                                }
                            }
                        }
                        continue;
                    }
                    let response = svc.process(data.user_data)?;
                    if !response.is_empty() {
                        let bytes = ironrdp_svc::client_encode_svc_messages(response, id, result.user_channel_id)?;
                        framed.write_all(&bytes).await?;
                    }
                }
                let dvc = svc.channel_processor_downcast_mut::<DrdynvcClient>().unwrap();
                if dvc.get_dvc::<GraphicsPipelineClient>().is_some_and(|v| v.processor().total_frames_decoded() > 0) {
                    assert_eq!(dvc.switched_to_tunnel(tunnel), path == Path::Udp);
                    assert_eq!(received_cookie, path == Path::Udp);
                    break;
                }
            }
            while gfx.lock().unwrap().last_ack_frame == 0 { tokio::task::yield_now().await; }
            Ok::<_, anyhow::Error>(())
        };
        let serve = async { server.run_connection(listener.accept().await?.0).await };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                r = client => r,
                r = serve => anyhow::bail!("server stopped early: {r:?}"),
            }
        }).await??;
    }
    Ok(())
}
