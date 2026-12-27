use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use device_farm_agent::{
    AgentConfig, AgentError, AgentRuntime, AgentSnapshot, DeviceBackend, DeviceDescriptor,
    DeviceSession, DeviceStatusView, FakeBackend,
    ios::{HidRequest, IosBackend, IosBattery, IosCall, IosDeviceInfo, MockTransport},
    keystore::load_or_create_keypair_with,
    secret_store::SecretStore,
};
use device_farm_protocol::{
    ControlMsg, Frame, Key, Platform, StreamInfo,
    wan::{SCOPE_CONTROL, SCOPE_VIEW, WAN_PROTOCOL_VERSION, WanControl, encode_wan_control},
};
use device_farm_security::{
    DeviceKeypair, EncryptedChannel, EphemeralSecret, HandshakeTranscript,
    agent_proof as compute_agent_proof, browser_proof as compute_browser_proof,
    canonicalize_pairing_code, decode_hex_exact, derive_session_keys, hex_encode,
    pairing_code_hash, random_bytes, transcript_hash, verify_proof,
};
use farm_relay::{RelayConfig, new_state, router};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const TOKEN: &str = "test-enrollment-token";
const STABLE_KEY: &str = "fake-0";

fn temp_data_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "device-farm-agent-runtime-{label}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config_for(relay_url: String, data_dir: PathBuf) -> AgentConfig {
    let mut config = AgentConfig::new(relay_url, TOKEN, data_dir);
    config.reconnect_initial = Duration::from_millis(25);
    config.reconnect_max = Duration::from_millis(100);
    config.secret_store = Arc::new(FileOnlyStore);
    config
}

/// Keeps integration tests on the file keystore: never touches the real OS
/// keychain of the machine running the tests.
struct FileOnlyStore;

impl SecretStore for FileOnlyStore {
    fn load(&self, _account: &str) -> Result<Option<Vec<u8>>, AgentError> {
        Err(AgentError::Internal(
            "integration tests use the file keystore".to_string(),
        ))
    }

    fn store(&self, _account: &str, _secret: &[u8]) -> Result<(), AgentError> {
        Err(AgentError::Internal(
            "integration tests use the file keystore".to_string(),
        ))
    }

    fn delete(&self, _account: &str) -> Result<(), AgentError> {
        Err(AgentError::Internal(
            "integration tests use the file keystore".to_string(),
        ))
    }
}

fn load_or_create_keypair(data_dir: &Path, stable_key: &str) -> Result<DeviceKeypair, AgentError> {
    load_or_create_keypair_with(&FileOnlyStore, data_dir, stable_key)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

async fn bind_listener(addr: SocketAddr) -> TcpListener {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4().unwrap()
        } else {
            TcpSocket::new_v6().unwrap()
        };
        socket.set_reuseaddr(true).unwrap();
        match socket.bind(addr) {
            Ok(()) => return socket.listen(1024).unwrap(),
            Err(err) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = err;
            }
            Err(err) => panic!("failed to bind {addr}: {err}"),
        }
    }
}

async fn reserve_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap()
}

struct TestRelay {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

async fn start_relay() -> TestRelay {
    start_relay_at(SocketAddr::from(([127, 0, 0, 1], 0))).await
}

async fn start_relay_at(addr: SocketAddr) -> TestRelay {
    start_relay_with(addr, RelayConfig::new(TOKEN)).await
}

async fn start_relay_with(addr: SocketAddr, config: RelayConfig) -> TestRelay {
    let listener = bind_listener(addr).await;
    let addr = listener.local_addr().unwrap();
    let state = new_state(config);
    let task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    TestRelay { addr, task }
}

impl TestRelay {
    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Controllable TCP forwarder used to simulate relay stop/restart while
/// deterministically closing live agent sockets.
struct RelayProxy {
    addr: SocketAddr,
    stop_tx: watch::Sender<bool>,
    pause_tx: watch::Sender<bool>,
    connections: Arc<std::sync::atomic::AtomicUsize>,
    task: JoinHandle<()>,
}

async fn start_proxy(addr: SocketAddr, upstream: SocketAddr) -> RelayProxy {
    let listener = bind_listener(addr).await;
    let addr = listener.local_addr().unwrap();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (pause_tx, pause_rx) = watch::channel(false);
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task_connections = connections.clone();
    let task = tokio::spawn(async move {
        let mut connection_tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                accept = listener.accept() => {
                    let Ok((client, _)) = accept else { break };
                    task_connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut conn_stop = stop_rx.clone();
                    let mut conn_pause = pause_rx.clone();
                    connection_tasks.spawn(async move {
                        let Ok(mut server) = TcpStream::connect(upstream).await else {
                            return;
                        };
                        let mut client = client;
                        loop {
                            if *conn_pause.borrow() {
                                tokio::select! {
                                    _ = conn_stop.changed() => break,
                                    changed = conn_pause.changed() => { let _ = changed; }
                                }
                            } else {
                                tokio::select! {
                                    _ = conn_stop.changed() => break,
                                    changed = conn_pause.changed() => { let _ = changed; }
                                    _ = tokio::io::copy_bidirectional(&mut client, &mut server) => break,
                                }
                            }
                        }
                        let _ = client.shutdown().await;
                    });
                }
                Some(_) = connection_tasks.join_next(), if !connection_tasks.is_empty() => {}
            }
        }
        connection_tasks.abort_all();
        while connection_tasks.join_next().await.is_some() {}
    });
    RelayProxy {
        addr,
        stop_tx,
        pause_tx,
        connections,
        task,
    }
}

impl RelayProxy {
    async fn stop(self) {
        let _ = self.stop_tx.send(true);
        let _ = self.task.await;
    }

    /// Stops forwarding on every existing connection without closing them.
    fn pause(&self) {
        let _ = self.pause_tx.send(true);
    }

    fn resume(&self) {
        let _ = self.pause_tx.send(false);
    }

    fn connection_count(&self) -> usize {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }
}

async fn connect_client(addr: SocketAddr) -> Ws {
    let (ws, _) = connect_async(format!("ws://{addr}/ws/client"))
        .await
        .unwrap();
    ws
}

async fn send_control(ws: &mut Ws, message: &WanControl) {
    let text = String::from_utf8(encode_wan_control(message).unwrap()).unwrap();
    ws.send(Message::Text(text)).await.unwrap();
}

async fn recv_control(ws: &mut Ws, timeout: Duration) -> WanControl {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(remaining > Duration::ZERO, "timed out waiting for control");
        let message = tokio::time::timeout(remaining, ws.next())
            .await
            .expect("timed out waiting for control")
            .expect("socket closed while waiting for control")
            .expect("websocket error while waiting for control");
        match message {
            Message::Text(text) => {
                return device_farm_protocol::wan::decode_wan_control(text.as_bytes())
                    .expect("valid wan control message");
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected message while waiting for control: {other:?}"),
        }
    }
}

async fn recv_frame_from(
    ws: &mut Ws,
    channel: &mut EncryptedChannel,
    timeout: Duration,
) -> Option<Frame> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let message = match tokio::time::timeout(remaining, ws.next()).await {
            Err(_) => return None,
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(err))) => panic!("websocket error while waiting for frame: {err}"),
            Ok(None) => panic!("socket closed while waiting for frame"),
        };
        match message {
            Message::Binary(bytes) => {
                let plaintext = channel.open(&bytes).expect("decrypt agent envelope");
                let frame = Frame::decode(&plaintext).expect("decode agent frame");
                return Some(frame);
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected message while waiting for frame: {other:?}"),
        }
    }
}

async fn recv_frame(ws: &mut Ws, channel: &mut EncryptedChannel) -> Frame {
    recv_frame_from(ws, channel, Duration::from_secs(2))
        .await
        .expect("timed out waiting for frame")
}

struct BrowserClient {
    ws: Ws,
    channel: EncryptedChannel,
    session_id: String,
}

impl BrowserClient {
    async fn send_frame(&mut self, frame: &Frame) {
        let envelope = self.channel.seal(&frame.encode()).unwrap();
        self.ws.send(Message::Binary(envelope)).await.unwrap();
    }

    async fn recv_frame(&mut self, timeout: Duration) -> Option<Frame> {
        recv_frame_from(&mut self.ws, &mut self.channel, timeout).await
    }
}

async fn claim_and_handshake(
    addr: SocketAddr,
    device_id: &str,
    code_display: &str,
    expected_scope: u8,
    expected_device_public_key: &str,
) -> BrowserClient {
    let canonical = canonicalize_pairing_code(code_display).expect("canonical code");
    let code_hash = pairing_code_hash(device_id, &canonical).expect("code hash");
    let mut ws = connect_client(addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.to_string(),
            code_hash: hex_encode(&code_hash),
        },
    )
    .await;

    let accepted = recv_control(&mut ws, Duration::from_secs(2)).await;
    let (session_id, permissions, device_public_key_hex) = match accepted {
        WanControl::ClaimAccepted {
            session_id,
            device_id: accepted_device_id,
            permissions,
            device_public_key,
        } => {
            assert_eq!(accepted_device_id, device_id);
            (session_id, permissions, device_public_key)
        }
        other => panic!("expected ClaimAccepted, got {other:?}"),
    };
    assert_eq!(permissions, expected_scope);
    assert_eq!(device_public_key_hex, expected_device_public_key);

    let device_public_key =
        decode_hex_exact::<32>(&device_public_key_hex).expect("device public key hex");
    let session_id_bytes = decode_hex_exact::<16>(&session_id).expect("session id hex");

    let browser_ephemeral = EphemeralSecret::generate();
    let browser_public_key = browser_ephemeral.public_key_bytes();
    let browser_nonce = random_bytes::<32>();
    send_control(
        &mut ws,
        &WanControl::BrowserHello {
            session_id: session_id.clone(),
            ephemeral_public_key: hex_encode(&browser_public_key),
            nonce: hex_encode(&browser_nonce),
        },
    )
    .await;

    let hello = recv_control(&mut ws, Duration::from_secs(2)).await;
    let (agent_public_key_hex, agent_nonce_hex, proof_hex) = match hello {
        WanControl::AgentHello {
            session_id: hello_session_id,
            ephemeral_public_key,
            nonce,
            proof,
        } => {
            assert_eq!(hello_session_id, session_id);
            (ephemeral_public_key, nonce, proof)
        }
        other => panic!("expected AgentHello, got {other:?}"),
    };
    let agent_public_key =
        decode_hex_exact::<65>(&agent_public_key_hex).expect("agent ephemeral key hex");
    let agent_nonce = decode_hex_exact::<32>(&agent_nonce_hex).expect("agent nonce hex");
    let agent_proof_bytes = decode_hex_exact::<32>(&proof_hex).expect("agent proof hex");

    let shared_secret = browser_ephemeral
        .shared_secret(&agent_public_key)
        .expect("shared secret");
    let transcript = HandshakeTranscript {
        version: WAN_PROTOCOL_VERSION,
        session_id: session_id_bytes,
        device_id: device_id.to_string(),
        permissions,
        device_public_key,
        browser_public_key,
        agent_public_key,
        browser_nonce,
        agent_nonce,
    };
    let keys = derive_session_keys(&shared_secret, &canonical, &transcript).expect("session keys");
    let hash = transcript_hash(&transcript);
    let expected_agent_proof = compute_agent_proof(&keys.auth, &hash);
    assert!(
        verify_proof(&expected_agent_proof, &agent_proof_bytes),
        "agent proof did not verify"
    );
    let browser_proof = compute_browser_proof(&keys.auth, &hash);
    send_control(
        &mut ws,
        &WanControl::BrowserFinish {
            session_id: session_id.clone(),
            proof: hex_encode(&browser_proof),
        },
    )
    .await;

    BrowserClient {
        ws,
        channel: EncryptedChannel::new_browser(&keys),
        session_id,
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration, description: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {description}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn device<'a>(snapshot: &'a AgentSnapshot, device_id: &str) -> &'a DeviceStatusView {
    snapshot
        .devices
        .iter()
        .find(|device| device.device_id == device_id)
        .expect("device in snapshot")
}

struct RecordingBackend {
    frames: Arc<std::sync::Mutex<Vec<Frame>>>,
}

impl RecordingBackend {
    fn new() -> (Self, Arc<std::sync::Mutex<Vec<Frame>>>) {
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                frames: frames.clone(),
            },
            frames,
        )
    }
}

impl DeviceBackend for RecordingBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        DeviceDescriptor {
            stable_key: "rec-0".to_string(),
            name: "Recording Phone".to_string(),
            platform: Platform::Android,
            model: None,
            os_version: None,
            capabilities: vec!["fake".to_string()],
        }
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        let (outbound_tx, outbound_rx) = mpsc::channel(16);
        let (inbound_tx, mut inbound_rx) = mpsc::channel(16);
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let frames = self.frames.clone();
        let device_id = device_id.to_string();
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let info = StreamInfo {
                device_id,
                session_id,
                screen_width: 100,
                screen_height: 200,
                codec: None,
            };
            if outbound_tx.send(Frame::StreamInfo(info)).await.is_err() {
                return;
            }
            if outbound_tx
                .send(Frame::device_log("recording started"))
                .await
                .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    incoming = inbound_rx.recv() => {
                        let Some(frame) = incoming else { break };
                        frames.lock().unwrap().push(frame);
                        if outbound_tx.send(Frame::device_log("recorded")).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        DeviceSession {
            outbound: outbound_rx,
            inbound: inbound_tx,
            cancel: cancel_tx,
        }
    }
}

#[derive(Clone)]
struct SlowBackend {
    outbound_tx: Arc<std::sync::Mutex<Option<mpsc::Sender<Frame>>>>,
}

impl SlowBackend {
    fn new() -> Self {
        Self {
            outbound_tx: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn send_outbound(&self, frame: Frame) -> Result<(), ()> {
        let sender = self.outbound_tx.lock().unwrap().clone().ok_or(())?;
        sender.try_send(frame).map_err(|_| ())
    }
}

impl DeviceBackend for SlowBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        DeviceDescriptor {
            stable_key: "slow-0".to_string(),
            name: "Slow Phone".to_string(),
            platform: Platform::Android,
            model: None,
            os_version: None,
            capabilities: vec!["fake".to_string()],
        }
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        let (outbound_tx, outbound_rx) = mpsc::channel(8);
        *self.outbound_tx.lock().unwrap() = Some(outbound_tx.clone());
        // Capacity one, and this backend never consumes inbound: browser
        // frames quickly hit backend backpressure.
        let (inbound_tx, inbound_rx) = mpsc::channel(1);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let device_id = device_id.to_string();
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let info = StreamInfo {
                device_id,
                session_id,
                screen_width: 100,
                screen_height: 200,
                codec: None,
            };
            if outbound_tx.send(Frame::StreamInfo(info)).await.is_err() {
                return;
            }
            if outbound_tx
                .send(Frame::device_log("slow started"))
                .await
                .is_err()
            {
                return;
            }
            let _held_channels = (inbound_rx, outbound_tx);
            let _ = cancel_rx.await;
        });
        DeviceSession {
            outbound: outbound_rx,
            inbound: inbound_tx,
            cancel: cancel_tx,
        }
    }
}

#[tokio::test]
async fn full_control_session_streams_input_and_revokes() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("control");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();

    wait_until(
        || {
            runtime
                .snapshot()
                .devices
                .iter()
                .any(|device| device.relay_connected)
        },
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;

    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.relay_url, format!("ws://{}", relay.addr));
    assert_eq!(snapshot.devices.len(), 1);
    let device_id = snapshot.devices[0].device_id.clone();
    assert_eq!(snapshot.devices[0].name, "Fake Phone");

    assert!(matches!(
        runtime
            .create_code("aaaaaaaaaaaaaaaa", SCOPE_CONTROL, None)
            .await,
        Err(AgentError::UnknownDevice)
    ));
    assert!(matches!(
        runtime.create_code(&device_id, 9, None).await,
        Err(AgentError::InvalidScope)
    ));
    for bad_ttl in [0u64, 301] {
        assert!(matches!(
            runtime
                .create_code(&device_id, SCOPE_CONTROL, Some(bad_ttl))
                .await,
            Err(AgentError::InvalidTtl)
        ));
    }

    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    assert_eq!(keypair.device_id(), device_id);
    let expected_public_key = hex_encode(&keypair.public_key());

    let before = now_ms();
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let after = now_ms();
    assert_eq!(issued.device_id, device_id);
    assert_eq!(issued.scope, "control");
    assert_eq!(issued.code.len(), 19);
    assert_eq!(issued.code.matches('-').count(), 3);
    assert!(issued.expires_at_ms >= before + 120_000);
    assert!(issued.expires_at_ms <= after + 120_000);
    let snapshot = runtime.snapshot();
    assert_eq!(
        device(&snapshot, &device_id).pending_offer_expires_at_ms,
        Some(issued.expires_at_ms)
    );

    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &expected_public_key,
    )
    .await;

    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::StreamInfo(info) => {
            assert_eq!(info.device_id, device_id);
            assert_eq!(info.session_id, client.session_id);
            assert_eq!(info.screen_width, 390);
            assert_eq!(info.screen_height, 844);
        }
        other => panic!("expected StreamInfo, got {other:?}"),
    }
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => assert_eq!(line, "fake session started"),
        other => panic!("expected DeviceLog, got {other:?}"),
    }
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::TelemetryFrame(telemetry) => {
            assert_eq!(telemetry.device_id, device_id);
            assert_eq!(telemetry.battery_level, Some(0.5));
            assert_eq!(telemetry.temperature_celsius, Some(25.0));
            assert_eq!(telemetry.fps_streaming, Some(0));
        }
        other => panic!("expected TelemetryFrame, got {other:?}"),
    }

    wait_until(
        || {
            let snapshot = runtime.snapshot();
            let active = device(&snapshot, &device_id).active_session.clone();
            active.is_some_and(|session| {
                session.session_id == client.session_id && session.scope == "control"
            })
        },
        Duration::from_secs(1),
        "active session in snapshot",
    )
    .await;
    assert_eq!(
        device(&runtime.snapshot(), &device_id).pending_offer_expires_at_ms,
        None
    );
    // A view-scope code is allowed while the control session runs: it is the
    // monitor role, not a second primary.
    let monitor = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .expect("monitor code while a control session runs");
    assert_eq!(monitor.scope, "view");

    client.send_frame(&Frame::tap(0.25, 0.75)).await;
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => {
            assert!(line.contains("fake input"), "echo log was {line:?}");
            assert!(line.contains("0.250"), "echo log was {line:?}");
            assert!(line.contains("0.750"), "echo log was {line:?}");
        }
        other => panic!("expected echo DeviceLog, got {other:?}"),
    }

    runtime.revoke(&device_id).await.unwrap();
    let snapshot = runtime.snapshot();
    assert!(device(&snapshot, &device_id).active_session.is_none());
    assert_eq!(
        device(&snapshot, &device_id).pending_offer_expires_at_ms,
        None
    );

    match recv_control(&mut client.ws, Duration::from_secs(2)).await {
        WanControl::SessionEnd { session_id, .. } => {
            assert_eq!(session_id, client.session_id);
        }
        other => panic!("expected SessionEnd, got {other:?}"),
    }
}

#[tokio::test]
async fn view_only_session_drops_control_frames_but_streams_logs() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("view");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;

    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let expected_public_key = hex_encode(&keypair.public_key());
    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, Some(60))
        .await
        .unwrap();
    assert_eq!(issued.scope, "view");

    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_VIEW,
        &expected_public_key,
    )
    .await;

    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::StreamInfo(info) => assert_eq!(info.device_id, device_id),
        other => panic!("expected StreamInfo, got {other:?}"),
    }
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => assert_eq!(line, "fake session started"),
        other => panic!("expected DeviceLog, got {other:?}"),
    }
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::TelemetryFrame(_) => {}
        other => panic!("expected TelemetryFrame, got {other:?}"),
    }

    wait_until(
        || {
            let snapshot = runtime.snapshot();
            device(&snapshot, &device_id)
                .active_session
                .as_ref()
                .is_some_and(|session| session.scope == "view")
        },
        Duration::from_secs(1),
        "view-only active session",
    )
    .await;

    client.send_frame(&Frame::key(Key::Back)).await;
    client.send_frame(&Frame::text_input("blocked")).await;
    client
        .send_frame(&Frame::app_launch("com.example.app"))
        .await;
    client.send_frame(&Frame::tap(0.25, 0.75)).await;
    client.send_frame(&Frame::keyframe_req()).await;

    assert!(
        client
            .recv_frame(Duration::from_millis(300))
            .await
            .is_none(),
        "view-only session must not echo dropped control input"
    );
    assert!(
        device(&runtime.snapshot(), &device_id)
            .active_session
            .is_some(),
        "view-only session should stay active"
    );
}

#[tokio::test]
async fn monitor_watches_alongside_control_with_separate_keys() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("monitor");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let expected_public_key = hex_encode(&keypair.public_key());

    // Primary control viewer owns the device capture.
    let control_code = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let mut primary = claim_and_handshake(
        relay.addr,
        &device_id,
        &control_code.code,
        SCOPE_CONTROL,
        &expected_public_key,
    )
    .await;
    for _ in 0..3 {
        recv_frame(&mut primary.ws, &mut primary.channel).await;
    }

    // A view code is accepted while the control session runs: it becomes the
    // single monitor.
    let monitor_code = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .expect("monitor code while control session is active");
    assert_eq!(monitor_code.scope, "view");
    let mut monitor = claim_and_handshake(
        relay.addr,
        &device_id,
        &monitor_code.code,
        SCOPE_VIEW,
        &expected_public_key,
    )
    .await;
    wait_until(
        || {
            device(&runtime.snapshot(), &device_id)
                .monitor_session
                .as_ref()
                .is_some_and(|session| session.session_id == monitor.session_id)
        },
        Duration::from_secs(1),
        "monitor session in snapshot",
    )
    .await;

    // The monitor missed the one-shot StreamInfo; the agent replays it with
    // the monitor's own session id.
    match recv_frame(&mut monitor.ws, &mut monitor.channel).await {
        Frame::StreamInfo(info) => {
            assert_eq!(info.device_id, device_id);
            assert_eq!(info.session_id, monitor.session_id);
            assert_ne!(info.session_id, primary.session_id);
        }
        other => panic!("expected replayed StreamInfo, got {other:?}"),
    }

    // Fan-out: one device frame is sealed separately for each viewer, and both
    // channels decrypt it (they hold different keys).
    primary.send_frame(&Frame::tap(0.25, 0.75)).await;
    let primary_echo = loop {
        match recv_frame(&mut primary.ws, &mut primary.channel).await {
            Frame::DeviceLog(line) => break line,
            Frame::StreamInfo(_) | Frame::TelemetryFrame(_) => continue,
            other => panic!("unexpected primary frame: {other:?}"),
        }
    };
    assert!(primary_echo.contains("0.250"), "echo was {primary_echo:?}");
    let monitor_echo = loop {
        match recv_frame(&mut monitor.ws, &mut monitor.channel).await {
            Frame::DeviceLog(line) => break line,
            Frame::StreamInfo(_) | Frame::TelemetryFrame(_) => continue,
            other => panic!("unexpected monitor frame: {other:?}"),
        }
    };
    assert_eq!(monitor_echo, primary_echo);

    // The monitor is view-only: its input never reaches the device, so neither
    // viewer sees an echo.
    monitor.send_frame(&Frame::tap(0.5, 0.5)).await;
    monitor.send_frame(&Frame::text_input("blocked")).await;
    assert!(
        monitor
            .recv_frame(Duration::from_millis(300))
            .await
            .is_none(),
        "monitor input must not reach the device"
    );
    assert!(
        primary
            .recv_frame(Duration::from_millis(300))
            .await
            .is_none(),
        "monitor input must not reach the device either"
    );
    assert!(
        device(&runtime.snapshot(), &device_id)
            .monitor_session
            .is_some(),
        "monitor stays active after dropped input"
    );

    // Leaving the monitor ends only its session; the primary keeps working.
    monitor.ws.close(None).await.unwrap();
    wait_until(
        || {
            let snapshot = runtime.snapshot();
            let view = device(&snapshot, &device_id);
            view.monitor_session.is_none() && view.active_session.is_some()
        },
        Duration::from_secs(3),
        "monitor cleared while primary stays",
    )
    .await;
    primary.send_frame(&Frame::tap(0.1, 0.9)).await;
    loop {
        match recv_frame(&mut primary.ws, &mut primary.channel).await {
            Frame::DeviceLog(line) => {
                assert!(line.contains("0.100"), "echo was {line:?}");
                break;
            }
            _ => continue,
        }
    }

    // Leaving the primary ends the device session.
    primary.ws.close(None).await.unwrap();
    wait_until(
        || {
            device(&runtime.snapshot(), &device_id)
                .active_session
                .is_none()
        },
        Duration::from_secs(3),
        "primary cleared",
    )
    .await;
    relay.stop().await;
}

#[tokio::test]
async fn bad_handshake_proof_ends_session_and_clears_offer() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("bad-proof");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let canonical = canonicalize_pairing_code(&issued.code).unwrap();
    let code_hash = pairing_code_hash(&device_id, &canonical).unwrap();

    let mut ws = connect_client(relay.addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: hex_encode(&code_hash),
        },
    )
    .await;
    let (session_id, permissions) = match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::ClaimAccepted {
            session_id,
            permissions,
            ..
        } => (session_id, permissions),
        other => panic!("expected ClaimAccepted, got {other:?}"),
    };

    let browser_ephemeral = EphemeralSecret::generate();
    let browser_public_key = browser_ephemeral.public_key_bytes();
    let browser_nonce = random_bytes::<32>();
    send_control(
        &mut ws,
        &WanControl::BrowserHello {
            session_id: session_id.clone(),
            ephemeral_public_key: hex_encode(&browser_public_key),
            nonce: hex_encode(&browser_nonce),
        },
    )
    .await;
    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::AgentHello {
            session_id: hello_session_id,
            ..
        } => assert_eq!(hello_session_id, session_id),
        other => panic!("expected AgentHello, got {other:?}"),
    }
    assert_eq!(permissions, SCOPE_CONTROL);

    let wrong_proof = [0xabu8; 32];
    send_control(
        &mut ws,
        &WanControl::BrowserFinish {
            session_id: session_id.clone(),
            proof: hex_encode(&wrong_proof),
        },
    )
    .await;

    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::SessionEnd {
            session_id: ended_session_id,
            ..
        } => assert_eq!(ended_session_id, session_id),
        other => panic!("expected SessionEnd after bad proof, got {other:?}"),
    }
    wait_until(
        || {
            let snapshot = runtime.snapshot();
            let view = device(&snapshot, &device_id);
            view.pending_offer_expires_at_ms.is_none() && view.active_session.is_none()
        },
        Duration::from_secs(1),
        "pending offer and session cleared",
    )
    .await;
    assert!(device(&runtime.snapshot(), &device_id).relay_connected);
}

#[tokio::test]
async fn reconnects_after_offline_start_and_relay_restart_with_same_device_id() {
    let proxy_addr = reserve_addr().await;
    let data_dir = temp_data_dir("restart");
    let config = config_for(format!("ws://{proxy_addr}"), data_dir.clone());
    let runtime = AgentRuntime::start(config, vec![Arc::new(FakeBackend::new())]).unwrap();

    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.devices.len(), 1);
    let device_id = snapshot.devices[0].device_id.clone();
    assert!(!snapshot.devices[0].relay_connected);
    assert!(matches!(
        runtime.create_code(&device_id, SCOPE_VIEW, None).await,
        Err(AgentError::RelayUnavailable)
    ));

    let relay = start_relay().await;
    let proxy = start_proxy(proxy_addr, relay.addr).await;
    assert_eq!(proxy.addr, proxy_addr);
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "registration after relay start",
    )
    .await;
    assert_eq!(runtime.snapshot().devices[0].device_id, device_id);
    assert_eq!(
        load_or_create_keypair(&data_dir, STABLE_KEY)
            .unwrap()
            .device_id(),
        device_id
    );

    proxy.stop().await;
    relay.stop().await;
    wait_until(
        || !runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "disconnect after relay stop",
    )
    .await;
    assert!(matches!(
        runtime.create_code(&device_id, SCOPE_VIEW, None).await,
        Err(AgentError::RelayUnavailable)
    ));

    let relay = start_relay().await;
    let proxy = start_proxy(proxy_addr, relay.addr).await;
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "re-registration after relay restart",
    )
    .await;
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.devices[0].device_id, device_id);

    // Prove the restarted relay accepted the persisted key and knows the same
    // device ID by creating a fresh offer and claiming it.
    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let canonical = canonicalize_pairing_code(&issued.code).unwrap();
    let code_hash = pairing_code_hash(&device_id, &canonical).unwrap();
    let mut ws = connect_client(relay.addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: hex_encode(&code_hash),
        },
    )
    .await;
    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::ClaimAccepted {
            device_id: accepted_device_id,
            device_public_key,
            permissions,
            ..
        } => {
            assert_eq!(accepted_device_id, device_id);
            assert_eq!(permissions, SCOPE_VIEW);
            assert_eq!(device_public_key, hex_encode(&keypair.public_key()));
        }
        other => panic!("expected ClaimAccepted, got {other:?}"),
    }
    proxy.stop().await;
}

#[tokio::test]
async fn view_only_forwards_keyframe_request_to_backend() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("view-keyframe");
    let (backend, received) = RecordingBackend::new();
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(backend)],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;

    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, "rec-0").unwrap();
    let expected_public_key = hex_encode(&keypair.public_key());
    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_VIEW,
        &expected_public_key,
    )
    .await;

    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::StreamInfo(info) => {
            assert_eq!(info.device_id, device_id);
            assert_eq!(info.session_id, client.session_id);
        }
        other => panic!("expected StreamInfo, got {other:?}"),
    }
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => assert_eq!(line, "recording started"),
        other => panic!("expected DeviceLog, got {other:?}"),
    }

    client.send_frame(&Frame::tap(0.1, 0.2)).await;
    client.send_frame(&Frame::key(Key::Home)).await;
    client.send_frame(&Frame::text_input("blocked")).await;
    client
        .send_frame(&Frame::app_launch("com.example.app"))
        .await;
    client.send_frame(&Frame::control(ControlMsg::Ping)).await;
    client.send_frame(&Frame::keyframe_req()).await;

    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => assert_eq!(line, "recorded"),
        other => panic!("expected recording echo, got {other:?}"),
    }
    assert!(
        client
            .recv_frame(Duration::from_millis(150))
            .await
            .is_none(),
        "only the keyframe request should reach the backend"
    );
    let frames = received.lock().unwrap();
    assert_eq!(frames.len(), 1);
    assert!(matches!(frames[0], Frame::KeyframeReq));
}

#[tokio::test]
async fn tampered_and_replayed_frames_abort_without_delivery() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("tampered");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let expected_public_key = hex_encode(&keypair.public_key());

    // Tampered envelope: authentication fails and the session aborts before
    // any plaintext frame reaches the backend.
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &expected_public_key,
    )
    .await;
    for _ in 0..3 {
        recv_frame(&mut client.ws, &mut client.channel).await;
    }
    let mut tampered = client
        .channel
        .seal(&Frame::tap(0.25, 0.75).encode())
        .unwrap();
    *tampered.last_mut().unwrap() ^= 0x01;
    client.ws.send(Message::Binary(tampered)).await.unwrap();
    match recv_control(&mut client.ws, Duration::from_secs(2)).await {
        WanControl::SessionEnd { session_id, .. } => {
            assert_eq!(session_id, client.session_id);
        }
        other => panic!("expected SessionEnd after tampered frame, got {other:?}"),
    }
    wait_until(
        || {
            device(&runtime.snapshot(), &device_id)
                .active_session
                .is_none()
        },
        Duration::from_secs(1),
        "tampered session cleared",
    )
    .await;

    // Replayed envelope: the first frame is delivered and echoed once; the
    // replay with a stale sequence number aborts the session without a second
    // delivery.
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &expected_public_key,
    )
    .await;
    for _ in 0..3 {
        recv_frame(&mut client.ws, &mut client.channel).await;
    }
    let envelope = client
        .channel
        .seal(&Frame::tap(0.125, 0.875).encode())
        .unwrap();
    client
        .ws
        .send(Message::Binary(envelope.clone()))
        .await
        .unwrap();
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => {
            assert!(line.contains("0.125"), "echo log was {line:?}");
            assert!(line.contains("0.875"), "echo log was {line:?}");
        }
        other => panic!("expected echo DeviceLog, got {other:?}"),
    }
    client.ws.send(Message::Binary(envelope)).await.unwrap();
    match recv_control(&mut client.ws, Duration::from_secs(2)).await {
        WanControl::SessionEnd { session_id, .. } => {
            assert_eq!(session_id, client.session_id);
        }
        other => panic!("expected SessionEnd after replayed frame, got {other:?}"),
    }
    wait_until(
        || {
            device(&runtime.snapshot(), &device_id)
                .active_session
                .is_none()
        },
        Duration::from_secs(1),
        "replayed session cleared",
    )
    .await;
}

#[tokio::test]
async fn revoke_pending_offer_clears_relay_offer() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("revoke-pending");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    assert!(matches!(
        runtime.revoke("aaaaaaaaaaaaaaaa").await,
        Err(AgentError::UnknownDevice)
    ));

    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    assert_eq!(
        device(&runtime.snapshot(), &device_id).pending_offer_expires_at_ms,
        Some(issued.expires_at_ms)
    );
    runtime.revoke(&device_id).await.unwrap();
    let snapshot = runtime.snapshot();
    let view = device(&snapshot, &device_id);
    assert_eq!(view.pending_offer_expires_at_ms, None);
    assert!(view.active_session.is_none());

    let canonical = canonicalize_pairing_code(&issued.code).unwrap();
    let code_hash = pairing_code_hash(&device_id, &canonical).unwrap();
    let mut ws = connect_client(relay.addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: hex_encode(&code_hash),
        },
    )
    .await;
    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::ClaimRejected { .. } => {}
        other => panic!("expected ClaimRejected, got {other:?}"),
    }
}

#[tokio::test]
async fn second_create_code_replaces_pending_offer() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("replace-offer");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let expected_public_key = hex_encode(&keypair.public_key());

    let first = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    let second = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    assert_eq!(
        device(&runtime.snapshot(), &device_id).pending_offer_expires_at_ms,
        Some(second.expires_at_ms)
    );

    // The relay keeps only the newest offer: the replaced code is rejected.
    let canonical_first = canonicalize_pairing_code(&first.code).unwrap();
    let first_hash = pairing_code_hash(&device_id, &canonical_first).unwrap();
    let mut ws = connect_client(relay.addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: hex_encode(&first_hash),
        },
    )
    .await;
    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::ClaimRejected { .. } => {}
        other => panic!("expected ClaimRejected for the replaced code, got {other:?}"),
    }

    // The second code still pairs and completes the handshake.
    let client = claim_and_handshake(
        relay.addr,
        &device_id,
        &second.code,
        SCOPE_VIEW,
        &expected_public_key,
    )
    .await;
    wait_until(
        || {
            device(&runtime.snapshot(), &device_id)
                .active_session
                .as_ref()
                .is_some_and(|session| session.session_id == client.session_id)
        },
        Duration::from_secs(1),
        "active session for the second code",
    )
    .await;
}

#[tokio::test]
async fn agent_disconnect_clears_pending_offer_and_ends_session() {
    let proxy_addr = reserve_addr().await;
    let relay = start_relay().await;
    let proxy = start_proxy(proxy_addr, relay.addr).await;
    let data_dir = temp_data_dir("disconnect-clears");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{proxy_addr}"), data_dir.clone()),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();

    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    assert_eq!(
        device(&runtime.snapshot(), &device_id).pending_offer_expires_at_ms,
        Some(issued.expires_at_ms)
    );

    proxy.stop().await;
    wait_until(
        || !runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "agent disconnect",
    )
    .await;
    let proxy = start_proxy(proxy_addr, relay.addr).await;
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "agent reconnect",
    )
    .await;
    assert_eq!(
        device(&runtime.snapshot(), &device_id).pending_offer_expires_at_ms,
        None,
        "disconnect must clear the pending offer"
    );

    // The relay also dropped the offer on disconnect, so the stale code fails.
    let canonical = canonicalize_pairing_code(&issued.code).unwrap();
    let code_hash = pairing_code_hash(&device_id, &canonical).unwrap();
    let mut ws = connect_client(relay.addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: hex_encode(&code_hash),
        },
    )
    .await;
    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::ClaimRejected { .. } => {}
        other => panic!("expected ClaimRejected for the stale code, got {other:?}"),
    }

    // A fresh session is ended when the agent disconnects again.
    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_VIEW,
        &hex_encode(&keypair.public_key()),
    )
    .await;
    let session_id = client.session_id.clone();
    wait_until(
        || {
            device(&runtime.snapshot(), &device_id)
                .active_session
                .is_some()
        },
        Duration::from_secs(1),
        "active session",
    )
    .await;

    proxy.stop().await;
    // The relay's SessionEnd races with encrypted stream frames from the
    // backend; skip those while waiting for the control message.
    let deadline = Instant::now() + Duration::from_secs(2);
    let ended = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            remaining > Duration::ZERO,
            "timed out waiting for SessionEnd"
        );
        let message = tokio::time::timeout(remaining, client.ws.next())
            .await
            .expect("timed out waiting for SessionEnd")
            .expect("socket closed while waiting for SessionEnd")
            .expect("websocket error while waiting for SessionEnd");
        match message {
            Message::Text(text) => {
                break device_farm_protocol::wan::decode_wan_control(text.as_bytes())
                    .expect("valid wan control message");
            }
            Message::Binary(bytes) => {
                let _ = client.channel.open(&bytes);
            }
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected message while waiting for SessionEnd: {other:?}"),
        }
    };
    match ended {
        WanControl::SessionEnd {
            session_id: ended, ..
        } => assert_eq!(ended, session_id),
        other => panic!("expected SessionEnd after agent disconnect, got {other:?}"),
    }
    wait_until(
        || {
            device(&runtime.snapshot(), &device_id)
                .active_session
                .is_none()
        },
        Duration::from_secs(3),
        "session cleared after disconnect",
    )
    .await;
}

#[tokio::test]
async fn slow_backend_keeps_outbound_and_revoke_responsive() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("slow-backend");
    let backend = SlowBackend::new();
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(backend.clone())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;

    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, "slow-0").unwrap();
    let expected_public_key = hex_encode(&keypair.public_key());
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &expected_public_key,
    )
    .await;
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::StreamInfo(info) => assert_eq!(info.device_id, device_id),
        other => panic!("expected StreamInfo, got {other:?}"),
    }
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => assert_eq!(line, "slow started"),
        other => panic!("expected DeviceLog, got {other:?}"),
    }

    // The backend's inbound channel has capacity one and is never drained.
    // The old select! arm blocked on inbound.send() here and froze the whole
    // session loop.
    client.send_frame(&Frame::tap(0.1, 0.2)).await;
    client.send_frame(&Frame::tap(0.3, 0.4)).await;
    client.send_frame(&Frame::tap(0.5, 0.6)).await;

    backend
        .send_outbound(Frame::device_log("backend outbound"))
        .unwrap();
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => assert_eq!(line, "backend outbound"),
        other => panic!("expected backend outbound log, got {other:?}"),
    }

    let monitor = tokio::time::timeout(
        Duration::from_secs(1),
        runtime.create_code(&device_id, SCOPE_VIEW, None),
    )
    .await
    .expect("create_code must stay responsive while backend is blocked")
    .expect("a monitor code is allowed while a control session is active");
    assert_eq!(monitor.scope, "view");

    tokio::time::timeout(Duration::from_secs(1), runtime.revoke(&device_id))
        .await
        .expect("revoke must not deadlock while backend is blocked")
        .unwrap();
    assert!(
        device(&runtime.snapshot(), &device_id)
            .active_session
            .is_none()
    );
    match recv_control(&mut client.ws, Duration::from_secs(2)).await {
        WanControl::SessionEnd { session_id, .. } => {
            assert_eq!(session_id, client.session_id);
        }
        other => panic!("expected SessionEnd after revoke, got {other:?}"),
    }
}

#[tokio::test]
async fn snapshot_hides_expired_pending_offer_and_relay_rejects_claim() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("expired");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, Some(1))
        .await
        .unwrap();
    assert_eq!(
        device(&runtime.snapshot(), &device_id).pending_offer_expires_at_ms,
        Some(issued.expires_at_ms)
    );

    let now = now_ms();
    if issued.expires_at_ms >= now {
        tokio::time::sleep(Duration::from_millis(issued.expires_at_ms - now + 50)).await;
    }
    let snapshot = runtime.snapshot();
    let view = device(&snapshot, &device_id);
    assert_eq!(view.pending_offer_expires_at_ms, None);
    assert!(view.active_session.is_none());

    let canonical = canonicalize_pairing_code(&issued.code).unwrap();
    let code_hash = pairing_code_hash(&device_id, &canonical).unwrap();
    let mut ws = connect_client(relay.addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: hex_encode(&code_hash),
        },
    )
    .await;
    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::ClaimRejected { .. } => {}
        other => panic!("expected ClaimRejected for expired offer, got {other:?}"),
    }
}

/// Backend that floods large video frames as soon as a session starts, so a
/// stalled outbound socket fills up quickly.
struct FloodBackend;

impl DeviceBackend for FloodBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        DeviceDescriptor {
            stable_key: "flood-0".to_string(),
            name: "Flood Phone".to_string(),
            platform: Platform::Android,
            model: None,
            os_version: None,
            capabilities: vec!["fake".to_string()],
        }
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        let (outbound_tx, outbound_rx) = mpsc::channel(8);
        let (inbound_tx, _inbound_rx) = mpsc::channel(8);
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let device_id = device_id.to_string();
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let info = StreamInfo {
                device_id,
                session_id,
                screen_width: 100,
                screen_height: 200,
                codec: None,
            };
            if outbound_tx.send(Frame::StreamInfo(info)).await.is_err() {
                return;
            }
            let payload = vec![0x41u8; 64 * 1024];
            let mut pts = 0u64;
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    result = outbound_tx.send(Frame::video(payload.clone(), pts, false)) => {
                        if result.is_err() {
                            break;
                        }
                        pts += 1000;
                    }
                }
            }
        });
        DeviceSession {
            outbound: outbound_rx,
            inbound: inbound_tx,
            cancel: cancel_tx,
        }
    }
}

#[tokio::test]
async fn idle_socket_reconnects_and_clears_pending_offer() {
    let proxy_addr = reserve_addr().await;
    let relay = start_relay().await;
    let proxy = start_proxy(proxy_addr, relay.addr).await;
    let data_dir = temp_data_dir("idle-timeout");
    let config = config_for(format!("ws://{proxy_addr}"), data_dir).with_timeouts(
        Duration::from_millis(200),
        Duration::from_secs(5),
        Duration::from_secs(5),
    );
    let runtime = AgentRuntime::start(config, vec![Arc::new(FakeBackend::new())]).unwrap();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "initial relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    assert_eq!(
        device(&runtime.snapshot(), &device_id).pending_offer_expires_at_ms,
        Some(issued.expires_at_ms)
    );

    let before = proxy.connection_count();
    proxy.pause();
    // With no inbound traffic the agent hits its idle deadline, drops the
    // socket, and reconnects (the new TCP connection shows up at the proxy).
    wait_until(
        || proxy.connection_count() > before,
        Duration::from_secs(5),
        "reconnect after idle timeout",
    )
    .await;
    proxy.resume();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(5),
        "re-registration after idle reconnect",
    )
    .await;
    // The reconnect cleared the pending offer.
    assert_eq!(
        device(&runtime.snapshot(), &device_id).pending_offer_expires_at_ms,
        None
    );
    proxy.stop().await;
}

#[tokio::test]
async fn browser_that_claims_without_hello_ends_after_handshake_timeout() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("handshake-timeout");
    let config = config_for(format!("ws://{}", relay.addr), data_dir).with_timeouts(
        Duration::from_secs(30),
        Duration::from_millis(300),
        Duration::from_secs(5),
    );
    let runtime = AgentRuntime::start(config, vec![Arc::new(FakeBackend::new())]).unwrap();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let issued = runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    let canonical = canonicalize_pairing_code(&issued.code).unwrap();
    let code_hash = pairing_code_hash(&device_id, &canonical).unwrap();

    let mut ws = connect_client(relay.addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: hex_encode(&code_hash),
        },
    )
    .await;
    let session_id = match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::ClaimAccepted { session_id, .. } => session_id,
        other => panic!("expected ClaimAccepted, got {other:?}"),
    };

    // Never send BrowserHello: the agent must end the handshake itself.
    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::SessionEnd {
            session_id: ended, ..
        } => assert_eq!(ended, session_id),
        other => panic!("expected SessionEnd after handshake timeout, got {other:?}"),
    }
    wait_until(
        || {
            let snapshot = runtime.snapshot();
            let view = device(&snapshot, &device_id);
            view.pending_offer_expires_at_ms.is_none() && view.active_session.is_none()
        },
        Duration::from_secs(1),
        "pending offer cleared after handshake timeout",
    )
    .await;
    assert!(device(&runtime.snapshot(), &device_id).relay_connected);
    // Back to Idle: a fresh code can be issued.
    runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn stalled_outbound_send_reconnects_after_send_timeout() {
    let proxy_addr = reserve_addr().await;
    let relay = start_relay().await;
    let proxy = start_proxy(proxy_addr, relay.addr).await;
    let data_dir = temp_data_dir("send-timeout");
    let config = config_for(format!("ws://{proxy_addr}"), data_dir.clone()).with_timeouts(
        // Long idle timeout: only a blocked send can explain the reconnect.
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_millis(300),
    );
    let runtime = AgentRuntime::start(config, vec![Arc::new(FloodBackend)]).unwrap();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, "flood-0").unwrap();
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &hex_encode(&keypair.public_key()),
    )
    .await;
    // Drain the flooded frames so the relay's browser queue never fills.
    let BrowserClient { ws, .. } = client;
    let mut drain = ws;
    tokio::spawn(async move { while let Some(Ok(_)) = drain.next().await {} });
    wait_until(
        || {
            runtime.snapshot().devices[0]
                .active_session
                .as_ref()
                .is_some()
        },
        Duration::from_secs(3),
        "active flooding session",
    )
    .await;

    let before = proxy.connection_count();
    proxy.pause();
    // Outbound sends now block; the send timeout drops the socket and the
    // agent reconnects well before the 10s idle timeout.
    wait_until(
        || proxy.connection_count() > before,
        Duration::from_secs(5),
        "reconnect after send timeout",
    )
    .await;
    proxy.resume();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(5),
        "re-registration after send timeout",
    )
    .await;
    proxy.stop().await;
}

#[tokio::test]
async fn active_session_outliving_idle_timeout_keeps_connection() {
    let proxy_addr = reserve_addr().await;
    // Ping faster than the agent's idle timeout so a healthy socket stays up.
    let relay = start_relay_with(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        RelayConfig::new(TOKEN).with_ping_interval(Duration::from_millis(100)),
    )
    .await;
    let proxy = start_proxy(proxy_addr, relay.addr).await;
    let data_dir = temp_data_dir("session-idle");
    let config = config_for(format!("ws://{proxy_addr}"), data_dir.clone()).with_timeouts(
        Duration::from_millis(300),
        Duration::from_secs(5),
        Duration::from_secs(5),
    );
    let runtime = AgentRuntime::start(config, vec![Arc::new(FakeBackend::new())]).unwrap();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &hex_encode(&keypair.public_key()),
    )
    .await;
    for _ in 0..3 {
        recv_frame(&mut client.ws, &mut client.channel).await;
    }

    // Keep the session alive for longer than the idle timeout using its own
    // inbound traffic.
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(900) {
        client.send_frame(&Frame::tap(0.1, 0.2)).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        device(&runtime.snapshot(), &device_id)
            .active_session
            .is_some()
    );

    let connections_before = proxy.connection_count();
    // Ending the session must not leave a stale idle deadline behind: the
    // agent should stay connected instead of reconnecting immediately.
    client.ws.close(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        proxy.connection_count(),
        connections_before,
        "agent reconnected right after the session ended"
    );
    assert!(runtime.snapshot().devices[0].relay_connected);
    runtime
        .create_code(&device_id, SCOPE_VIEW, None)
        .await
        .unwrap();
    proxy.stop().await;
}

#[tokio::test]
async fn revoke_on_stalled_socket_reconnects() {
    let proxy_addr = reserve_addr().await;
    let relay = start_relay().await;
    let proxy = start_proxy(proxy_addr, relay.addr).await;
    let data_dir = temp_data_dir("revoke-stalled");
    let config = config_for(format!("ws://{proxy_addr}"), data_dir.clone()).with_timeouts(
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_millis(300),
    );
    let runtime = AgentRuntime::start(config, vec![Arc::new(FloodBackend)]).unwrap();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, "flood-0").unwrap();
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &hex_encode(&keypair.public_key()),
    )
    .await;
    let BrowserClient { ws, .. } = client;
    let mut drain = ws;
    tokio::spawn(async move { while let Some(Ok(_)) = drain.next().await {} });
    wait_until(
        || runtime.snapshot().devices[0].active_session.is_some(),
        Duration::from_secs(3),
        "active flooding session",
    )
    .await;

    proxy.pause();
    // Let the flood fill the socket so the revoke's SessionEnd send stalls.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = proxy.connection_count();
    runtime.revoke(&device_id).await.unwrap();
    wait_until(
        || proxy.connection_count() > before,
        Duration::from_secs(5),
        "reconnect after stalled revoke",
    )
    .await;
    proxy.resume();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(5),
        "re-registration after stalled revoke",
    )
    .await;
    proxy.stop().await;
}

/// Transparent TCP proxy that records every byte in both directions, used to
/// prove the relay hop only carries control JSON and encrypted envelopes.
struct RecordingProxy {
    agent_to_relay: Arc<Mutex<Vec<u8>>>,
    relay_to_agent: Arc<Mutex<Vec<u8>>>,
    stop_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl RecordingProxy {
    fn captured_agent_to_relay(&self) -> Vec<u8> {
        self.agent_to_relay.lock().unwrap().clone()
    }

    fn captured_relay_to_agent(&self) -> Vec<u8> {
        self.relay_to_agent.lock().unwrap().clone()
    }

    async fn stop(self) {
        let _ = self.stop_tx.send(true);
        let _ = self.task.await;
    }
}

async fn record_pipe(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    record: Arc<Mutex<Vec<u8>>>,
) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                record.lock().unwrap().extend_from_slice(&buf[..n]);
                if to.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn start_recording_proxy(addr: SocketAddr, upstream: SocketAddr) -> RecordingProxy {
    let listener = bind_listener(addr).await;
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let agent_to_relay = Arc::new(Mutex::new(Vec::new()));
    let relay_to_agent = Arc::new(Mutex::new(Vec::new()));
    let task_a2r = agent_to_relay.clone();
    let task_r2a = relay_to_agent.clone();
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                accept = listener.accept() => {
                    let Ok((client, _)) = accept else { break };
                    let Ok(server) = TcpStream::connect(upstream).await else { continue };
                    let a2r = task_a2r.clone();
                    let r2a = task_r2a.clone();
                    connections.spawn(async move {
                        let (client_read, client_write) = client.into_split();
                        let (server_read, server_write) = server.into_split();
                        let up = record_pipe(client_read, server_write, a2r);
                        let down = record_pipe(server_read, client_write, r2a);
                        let _ = tokio::join!(up, down);
                    });
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    });
    RecordingProxy {
        agent_to_relay,
        relay_to_agent,
        stop_tx,
        task,
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[tokio::test]
async fn end_to_end_encrypted_session_carries_no_plaintext() {
    let relay = start_relay().await;
    let proxy_addr = reserve_addr().await;
    let proxy = start_recording_proxy(proxy_addr, relay.addr).await;
    let data_dir = temp_data_dir("e2e");
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{proxy_addr}"), data_dir.clone()),
        vec![Arc::new(FakeBackend::new())],
    )
    .unwrap();
    wait_until(
        || runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let canonical_code = canonicalize_pairing_code(&issued.code).unwrap();
    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &hex_encode(&keypair.public_key()),
    )
    .await;

    // Media/metadata stream: StreamInfo, a device log, telemetry.
    let stream_info = match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::StreamInfo(info) => {
            assert_eq!(info.device_id, device_id);
            assert_eq!(info.session_id, client.session_id);
            info
        }
        other => panic!("expected StreamInfo, got {other:?}"),
    };
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => assert_eq!(line, "fake session started"),
        other => panic!("expected DeviceLog, got {other:?}"),
    }
    let telemetry = match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::TelemetryFrame(telemetry) => telemetry,
        other => panic!("expected TelemetryFrame, got {other:?}"),
    };

    // Input round-trip: tap in, echo log out with exact coordinates.
    client.send_frame(&Frame::tap(0.25, 0.75)).await;
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => assert_eq!(line, "fake input Tap x=0.250 y=0.750"),
        other => panic!("expected echo DeviceLog, got {other:?}"),
    }

    // Revoke ends the session with a SessionEnd control.
    runtime.revoke(&device_id).await.unwrap();
    match recv_control(&mut client.ws, Duration::from_secs(2)).await {
        WanControl::SessionEnd { session_id, .. } => {
            assert_eq!(session_id, client.session_id);
        }
        other => panic!("expected SessionEnd, got {other:?}"),
    }

    let agent_bytes = proxy.captured_agent_to_relay();
    let relay_bytes = proxy.captured_relay_to_agent();
    proxy.stop().await;
    assert!(!agent_bytes.is_empty(), "no agent traffic captured");
    assert!(!relay_bytes.is_empty(), "no relay traffic captured");

    // After the handshake the relay hop carries only control JSON and opaque
    // envelopes: none of the media/log/input plaintext may appear in it.
    let plaintext_frames = [
        ("StreamInfo frame", Frame::StreamInfo(stream_info).encode()),
        (
            "device log frame",
            Frame::device_log("fake session started").encode(),
        ),
        ("tap input frame", Frame::tap(0.25, 0.75).encode()),
        ("telemetry frame", Frame::TelemetryFrame(telemetry).encode()),
    ];
    for (label, needle) in &plaintext_frames {
        assert!(
            !contains_bytes(&agent_bytes, needle),
            "{label} crossed the relay in plaintext (agent -> relay)"
        );
        assert!(
            !contains_bytes(&relay_bytes, needle),
            "{label} crossed the relay in plaintext (relay -> agent)"
        );
    }
    let text_needles: [(&str, &[u8]); 3] = [
        ("device log", b"fake session started"),
        ("tap echo log", b"fake input Tap x=0.250 y=0.750"),
        ("canonical pairing code", canonical_code.as_bytes()),
    ];
    for (label, needle) in text_needles {
        assert!(
            !contains_bytes(&agent_bytes, needle) && !contains_bytes(&relay_bytes, needle),
            "{label} crossed the relay in plaintext"
        );
    }

    relay.stop().await;
}

/// iOS end-to-end over the real relay: register -> code -> claim -> handshake
/// -> StreamInfo -> log -> telemetry -> tap -> app launch -> revoke.
///
/// The iOS backend runs over [`MockTransport`] (no hardware), so this covers
/// the full remote path for the CoreDevice backend; the legacy runner path is
/// covered separately in `tests/ios_legacy.rs`.
#[tokio::test]
async fn ios_backend_end_to_end_over_relay_streams_and_controls() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("ios-e2e");
    let udid = "00008101-0000000000000001";
    let transport = MockTransport::new()
        .with_device_info(IosDeviceInfo {
            udid: udid.to_string(),
            name: "Test iPhone".to_string(),
            model: Some("iPhone13,2".to_string()),
            os_version: Some("27.2.1".to_string()),
        })
        .with_screen_size(1170, 2532)
        .with_syslog_lines(vec!["ios syslog line".to_string()])
        .with_battery(IosBattery {
            level: Some(0.5),
            temperature_celsius: Some(25.0),
            charging: Some(true),
        })
        .with_launch_pid(4242);
    let backend = IosBackend::new(Arc::new(transport.clone())).await.unwrap();
    let runtime = AgentRuntime::start(
        config_for(format!("ws://{}", relay.addr), data_dir.clone()),
        vec![Arc::new(backend)],
    )
    .unwrap();
    wait_until(
        || {
            runtime
                .snapshot()
                .devices
                .iter()
                .any(|device| device.relay_connected)
        },
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;

    let device_id = runtime.snapshot().devices[0].device_id.clone();
    let keypair = load_or_create_keypair(&data_dir, udid).unwrap();
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, None)
        .await
        .unwrap();
    let mut client = claim_and_handshake(
        relay.addr,
        &device_id,
        &issued.code,
        SCOPE_CONTROL,
        &hex_encode(&keypair.public_key()),
    )
    .await;

    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::StreamInfo(info) => {
            assert_eq!(info.device_id, device_id);
            assert_eq!(info.session_id, client.session_id);
            assert_eq!((info.screen_width, info.screen_height), (1170, 2532));
        }
        other => panic!("expected StreamInfo, got {other:?}"),
    }

    // Syslog and battery telemetry arrive in either order.
    let mut saw_log = false;
    let mut saw_telemetry = false;
    while !(saw_log && saw_telemetry) {
        match recv_frame(&mut client.ws, &mut client.channel).await {
            Frame::DeviceLog(line) => {
                assert_eq!(line, "ios syslog line");
                saw_log = true;
            }
            Frame::TelemetryFrame(telemetry) => {
                assert_eq!(telemetry.device_id, device_id);
                assert_eq!(telemetry.battery_level, Some(0.5));
                assert_eq!(telemetry.temperature_celsius, Some(25.0));
                saw_telemetry = true;
            }
            other => panic!("unexpected frame before log + telemetry: {other:?}"),
        }
    }

    // Tap is translated to a HID tap in the touchscreen's 16-bit space.
    client.send_frame(&Frame::tap(0.5, 0.5)).await;
    wait_until(
        || {
            transport
                .calls()
                .contains(&IosCall::Hid(HidRequest::Tap { x: 32768, y: 32768 }))
        },
        Duration::from_secs(3),
        "HID tap on the iOS transport",
    )
    .await;

    // App launch reaches the CoreDevice app service and is acked to the viewer.
    client
        .send_frame(&Frame::app_launch("com.apple.mobilesafari"))
        .await;
    wait_until(
        || {
            transport.calls().contains(&IosCall::LaunchApp {
                bundle_id: "com.apple.mobilesafari".to_string(),
                terminate_existing: true,
            })
        },
        Duration::from_secs(3),
        "app launch on the iOS transport",
    )
    .await;
    match recv_frame(&mut client.ws, &mut client.channel).await {
        Frame::DeviceLog(line) => {
            assert!(line.contains("app launched"), "{line}");
            assert!(line.contains("com.apple.mobilesafari"), "{line}");
            assert!(line.contains("pid 4242"), "{line}");
        }
        other => panic!("expected launch DeviceLog, got {other:?}"),
    }

    // Revoke ends the session and the viewer is told.
    runtime.revoke(&device_id).await.unwrap();
    assert!(
        device(&runtime.snapshot(), &device_id)
            .active_session
            .is_none()
    );
    match recv_control(&mut client.ws, Duration::from_secs(2)).await {
        WanControl::SessionEnd { session_id, .. } => {
            assert_eq!(session_id, client.session_id);
        }
        other => panic!("expected SessionEnd, got {other:?}"),
    }
    relay.stop().await;
}
