//! Relay load and capacity tests.
//!
//! `relay_handles_small_load` runs with the normal suite. The v1 capacity
//! tests are `#[ignore]`d because they hold 50 concurrent sessions open; run
//! them with:
//!
//! ```text
//! cargo test -p farm-relay --test load -- --ignored --nocapture
//! ```
//!
//! One session per device is a relay invariant (`claim` rejects a device that
//! already has an active session), so 50 concurrent sessions need 50 devices
//! on one relay. The v1 "16 devices per host" target is an agent-side
//! discovery cap, not a relay session cap: these tests register more devices
//! than one host would discover to prove the relay's 50-session target.

use std::{
    net::SocketAddr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use device_farm_protocol::{
    Platform,
    wan::{SCOPE_CONTROL, SCOPE_VIEW, WanControl, decode_wan_control, encode_wan_control},
};
use device_farm_security::{
    DeviceKeypair, RegistrationClaims, decode_hex_exact, device_id_from_public_key, hex_encode,
    pairing_code_hash, registration_payload,
};
use farm_relay::{RelayConfig, new_state, router};
use futures_util::{Sink, SinkExt, Stream, StreamExt, future::join_all};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const TOKEN: &str = "test-enrollment-token";
const CODE: &str = "ABCDEFGHIJKLMNOP";
const GENERIC_CLAIM_REASON: &str = "invalid device or code";
const RECV_TIMEOUT: Duration = Duration::from_secs(10);
/// v1 relay session target (the relay default is also 50).
const CAPACITY_SESSIONS: usize = 50;
const BROWSER_TO_AGENT: u8 = 1;
const AGENT_TO_BROWSER: u8 = 2;

async fn spawn_relay(config: RelayConfig) -> SocketAddr {
    let state = new_state(config);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    addr
}

/// Config with capacity limits raised so the load tests exercise the relay,
/// not its rate limiters. `max_concurrent_sessions` keeps the production
/// default (50).
fn load_config(devices: usize) -> RelayConfig {
    let mut config = RelayConfig::new(TOKEN);
    // One agent and one browser socket per device, plus the boundary-check
    // device/browser and sockets that were just closed but still hold a slot.
    config.max_connections_per_ip = devices * 2 + 64;
    // Every device registers and is claimed once per wave; the dedicated
    // rate-limit tests cover the limiter itself.
    config.register_limit = 256;
    config.claim_limit = 256;
    config.global_claim_limit = 256;
    config.device_claim_limit = 16;
    config
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

async fn connect(port: u16, path: &str) -> Ws {
    let (ws, _) = connect_async(format!("ws://127.0.0.1:{port}{path}"))
        .await
        .unwrap();
    ws
}

async fn send_msg<S>(sink: &mut S, msg: &WanControl)
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Debug,
{
    let text = String::from_utf8(encode_wan_control(msg).unwrap()).unwrap();
    sink.send(Message::Text(text)).await.unwrap();
}

async fn recv_control<S>(stream: &mut S, dur: Duration) -> WanControl
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            remaining > Duration::ZERO,
            "timed out waiting for control message"
        );
        let msg = tokio::time::timeout(remaining, stream.next())
            .await
            .expect("timed out waiting for control message")
            .expect("socket closed while waiting for control message")
            .expect("websocket error while waiting for control message");
        match msg {
            Message::Text(text) => {
                return decode_wan_control(text.as_bytes()).expect("valid wan control JSON");
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => panic!("socket closed while waiting for control message"),
            other => panic!("unexpected message waiting for control: {other:?}"),
        }
    }
}

async fn recv_binary<S>(stream: &mut S, dur: Duration) -> Vec<u8>
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(remaining > Duration::ZERO, "timed out waiting for binary");
        let msg = tokio::time::timeout(remaining, stream.next())
            .await
            .expect("timed out waiting for binary")
            .expect("socket closed while waiting for binary")
            .expect("websocket error while waiting for binary");
        match msg {
            Message::Binary(bytes) => return bytes.to_vec(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected message waiting for binary: {other:?}"),
        }
    }
}

async fn expect_no_message<S>(stream: &mut S, dur: Duration)
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    match tokio::time::timeout(dur, stream.next()).await {
        Err(_) => {}
        Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => {}
        other => panic!("unexpected traffic on idle socket: {other:?}"),
    }
}

fn registration_message(challenge_hex: &str, keypair: &DeviceKeypair) -> WanControl {
    let challenge = decode_hex_exact::<32>(challenge_hex).expect("challenge hex");
    let public_key = keypair.public_key();
    let device_id = device_id_from_public_key(&public_key);
    let capabilities = ["screen".to_string(), "input".to_string()];
    let claims = RegistrationClaims {
        device_id: &device_id,
        public_key: &public_key,
        name: "Load Test Device",
        platform: Platform::Android,
        model: Some("Pixel 8"),
        os_version: Some("14"),
        capabilities: &capabilities,
    };
    let payload = registration_payload(&challenge, &claims);
    let signature = keypair.sign(&payload);
    WanControl::AgentRegister {
        enrollment_token: TOKEN.to_string(),
        device_id,
        public_key: hex_encode(&public_key),
        name: "Load Test Device".to_string(),
        platform: Platform::Android,
        model: Some("Pixel 8".to_string()),
        os_version: Some("14".to_string()),
        capabilities: capabilities.to_vec(),
        signature: hex_encode(&signature),
    }
}

struct RegisteredDevice {
    ws: Ws,
    device_id: String,
    public_key: String,
    keypair: DeviceKeypair,
}

/// Registers a fresh device identity over a real Ed25519 challenge handshake.
/// `device_id` pins the expected ID: registration only accepts IDs derived
/// from the device public key, so `Some(id)` is asserted against the derived
/// ID and `None` accepts it.
async fn register_device(port: u16, device_id: Option<String>) -> RegisteredDevice {
    let keypair = DeviceKeypair::generate();
    let derived = keypair.device_id();
    if let Some(expected) = device_id {
        assert_eq!(
            expected, derived,
            "registration only accepts ids derived from the device key"
        );
    }

    let mut ws = connect(port, "/ws/agent").await;
    let challenge = match recv_control(&mut ws, RECV_TIMEOUT).await {
        WanControl::RelayChallenge { challenge } => challenge,
        other => panic!("expected RelayChallenge, got {other:?}"),
    };
    send_msg(&mut ws, &registration_message(&challenge, &keypair)).await;
    match recv_control(&mut ws, RECV_TIMEOUT).await {
        WanControl::AgentRegistered { device_id } => assert_eq!(device_id, derived),
        other => panic!("expected AgentRegistered, got {other:?}"),
    }

    RegisteredDevice {
        ws,
        device_id: derived,
        public_key: hex_encode(&keypair.public_key()),
        keypair,
    }
}

async fn register_devices(port: u16, count: usize) -> Vec<RegisteredDevice> {
    // Sequential on purpose: registration is setup, not the load under test.
    let mut devices = Vec::with_capacity(count);
    for _ in 0..count {
        devices.push(register_device(port, None).await);
    }
    devices
}

async fn create_offer(agent: &mut Ws, device_id: &str, code: &str, scope: u8) -> String {
    let code_hash = hex_encode(&pairing_code_hash(device_id, code).expect("pairing code hash"));
    send_msg(
        agent,
        &WanControl::OfferRegister {
            device_id: device_id.to_string(),
            code_hash: code_hash.clone(),
            permissions: scope,
            expires_at_ms: now_ms() + 60_000,
        },
    )
    .await;
    match recv_control(agent, RECV_TIMEOUT).await {
        WanControl::OfferRegistered {
            device_id: got_id,
            code_hash: got_hash,
        } => {
            assert_eq!(got_id, device_id);
            assert_eq!(got_hash, code_hash);
        }
        other => panic!("expected OfferRegistered, got {other:?}"),
    }
    code_hash
}

struct PairedClient {
    ws: Ws,
    session_id: String,
    device_id: String,
    permissions: u8,
    device_public_key: String,
}

async fn claim_session(port: u16, device_id: &str, code: &str) -> PairedClient {
    let code_hash = hex_encode(&pairing_code_hash(device_id, code).expect("pairing code hash"));
    let mut ws = connect(port, "/ws/client").await;
    send_msg(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.to_string(),
            code_hash,
        },
    )
    .await;
    match recv_control(&mut ws, RECV_TIMEOUT).await {
        WanControl::ClaimAccepted {
            session_id,
            device_id: accepted_device,
            permissions,
            device_public_key,
        } => PairedClient {
            ws,
            session_id,
            device_id: accepted_device,
            permissions,
            device_public_key,
        },
        other => panic!("expected ClaimAccepted, got {other:?}"),
    }
}

/// Pairs one browser session with every device and holds them all open.
async fn pair_devices(port: u16, devices: &mut [RegisteredDevice], scope: u8) -> Vec<PairedClient> {
    let mut clients = Vec::with_capacity(devices.len());
    for device in devices.iter_mut() {
        assert_eq!(device.public_key, hex_encode(&device.keypair.public_key()));
        create_offer(&mut device.ws, &device.device_id, CODE, scope).await;
        let client = claim_session(port, &device.device_id, CODE).await;
        assert_eq!(client.device_id, device.device_id);
        assert_eq!(client.permissions, scope);
        assert_eq!(client.device_public_key, device.public_key);
        assert!(decode_hex_exact::<16>(&client.session_id).is_some());
        match recv_control(&mut device.ws, RECV_TIMEOUT).await {
            WanControl::SessionInvite {
                session_id,
                permissions,
            } => {
                assert_eq!(session_id, client.session_id);
                assert_eq!(permissions, scope);
            }
            other => panic!("expected SessionInvite, got {other:?}"),
        }
        clients.push(client);
    }
    clients
}

async fn assert_claim_rejected(port: u16, device: &mut RegisteredDevice) {
    let code_hash = create_offer(&mut device.ws, &device.device_id, CODE, SCOPE_VIEW).await;
    let mut ws = connect(port, "/ws/client").await;
    send_msg(
        &mut ws,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut ws, RECV_TIMEOUT).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    // The capped claim never reached the agent as an invite.
    expect_no_message(&mut device.ws, Duration::from_millis(100)).await;
}

async fn drain_session_ends(devices: &mut [RegisteredDevice]) {
    let futures = devices.iter_mut().map(|device| async move {
        match recv_control(&mut device.ws, RECV_TIMEOUT).await {
            WanControl::SessionEnd { .. } => {}
            other => panic!("expected SessionEnd, got {other:?}"),
        }
    });
    join_all(futures).await;
}

/// Deterministic payload with a sequence header plus a pseudo-random body, so
/// corruption, loss and reordering are all caught by the byte-identical
/// comparison on the other side.
fn frame_payload(session: usize, direction: u8, seq: usize, len: usize) -> Vec<u8> {
    assert!(len >= 9, "frame must carry its header");
    let mut payload = vec![0u8; len];
    payload[0..4].copy_from_slice(&(seq as u32).to_le_bytes());
    payload[4] = direction;
    payload[5..9].copy_from_slice(&(session as u32).to_le_bytes());
    let mut x = (session as u64).rotate_left(32)
        ^ (seq as u64).rotate_left(8)
        ^ u64::from(direction)
        ^ 0x9e37_79b9_7f4a_7c15;
    for byte in &mut payload[9..] {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *byte = x as u8;
    }
    payload
}

#[derive(Default)]
struct ForwardMetrics {
    sessions: usize,
    frames_per_direction: usize,
    frame_bytes: usize,
    bytes_forwarded: u64,
    elapsed: Duration,
}

impl ForwardMetrics {
    fn mib_per_sec(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs == 0.0 {
            return 0.0;
        }
        self.bytes_forwarded as f64 / (1024.0 * 1024.0) / secs
    }

    fn merge(&mut self, other: ForwardMetrics) {
        self.sessions += other.sessions;
        self.bytes_forwarded += other.bytes_forwarded;
        self.elapsed += other.elapsed;
        self.frames_per_direction = other.frames_per_direction;
        self.frame_bytes = other.frame_bytes;
    }
}

fn print_metrics(label: &str, metrics: &ForwardMetrics) {
    let mib = metrics.bytes_forwarded as f64 / (1024.0 * 1024.0);
    println!(
        "{label}: {} sessions, {} frames/direction/session, {} KiB frames, {} bytes ({mib:.2} MiB) \
         forwarded in {:.3}s => {:.2} MiB/s; errors: 0; max in-flight frames per socket: {} \
         (relay outbound queue capacity: 64)",
        metrics.sessions,
        metrics.frames_per_direction,
        metrics.frame_bytes / 1024,
        metrics.bytes_forwarded,
        metrics.elapsed.as_secs_f64(),
        metrics.mib_per_sec(),
        metrics.frames_per_direction,
    );
}

/// Forwards `frames` frames of `frame_bytes` in both directions over one
/// paired session, verifies byte-identical ordered delivery, then closes the
/// browser and waits for the agent's `SessionEnd`. Every send is unwrapped:
/// enqueue failures must fail the test, not be ignored.
async fn forward_session(
    device: &mut RegisteredDevice,
    client: &mut PairedClient,
    session: usize,
    frames: usize,
    frame_bytes: usize,
) -> u64 {
    let (mut agent_tx, mut agent_rx) = (&mut device.ws).split();
    let (mut browser_tx, mut browser_rx) = (&mut client.ws).split();

    let browser_to_agent = async {
        for seq in 0..frames {
            let payload = frame_payload(session, BROWSER_TO_AGENT, seq, frame_bytes);
            browser_tx
                .send(Message::Binary(payload))
                .await
                .expect("browser -> relay send failed");
        }
        for seq in 0..frames {
            let expected = frame_payload(session, BROWSER_TO_AGENT, seq, frame_bytes);
            let got = recv_binary(&mut agent_rx, RECV_TIMEOUT).await;
            assert_eq!(
                got, expected,
                "browser->agent frame {seq} of session {session} was corrupted, dropped or reordered"
            );
        }
    };
    let agent_to_browser = async {
        for seq in 0..frames {
            let payload = frame_payload(session, AGENT_TO_BROWSER, seq, frame_bytes);
            agent_tx
                .send(Message::Binary(payload))
                .await
                .expect("agent -> relay send failed");
        }
        for seq in 0..frames {
            let expected = frame_payload(session, AGENT_TO_BROWSER, seq, frame_bytes);
            let got = recv_binary(&mut browser_rx, RECV_TIMEOUT).await;
            assert_eq!(
                got, expected,
                "agent->browser frame {seq} of session {session} was corrupted, dropped or reordered"
            );
        }
    };
    tokio::join!(browser_to_agent, agent_to_browser);

    // Teardown: closing the browser ends only this session; the agent stays
    // connected and is told why.
    browser_tx
        .send(Message::Close(None))
        .await
        .expect("browser close failed");
    match recv_control(&mut agent_rx, RECV_TIMEOUT).await {
        WanControl::SessionEnd { session_id, reason } => {
            assert_eq!(session_id, client.session_id);
            assert_eq!(reason, "browser disconnected");
        }
        other => panic!("expected SessionEnd, got {other:?}"),
    }

    (frames * 2 * frame_bytes) as u64
}

async fn forward_all(
    devices: &mut [RegisteredDevice],
    clients: &mut [PairedClient],
    frames: usize,
    frame_bytes: usize,
) -> ForwardMetrics {
    assert_eq!(devices.len(), clients.len(), "one session per device");
    let started = Instant::now();
    let futures = devices.iter_mut().zip(clients.iter_mut()).enumerate().map(
        |(session, (device, client))| async move {
            forward_session(device, client, session, frames, frame_bytes).await
        },
    );
    let session_bytes: Vec<u64> = join_all(futures).await;
    let elapsed = started.elapsed();
    ForwardMetrics {
        sessions: session_bytes.len(),
        frames_per_direction: frames,
        frame_bytes,
        bytes_forwarded: session_bytes.iter().sum(),
        elapsed,
    }
}

#[tokio::test]
async fn relay_handles_small_load() {
    // CI variant: 4 devices, 2 waves of 4 concurrent sessions (a device can
    // hold only one session at a time), 4 frames of 16 KiB per direction.
    let addr = spawn_relay(load_config(4)).await;
    let mut devices = register_devices(addr.port(), 4).await;
    let mut metrics = ForwardMetrics::default();

    for wave in 0..2 {
        let mut clients = pair_devices(addr.port(), &mut devices, SCOPE_CONTROL).await;
        assert_eq!(clients.len(), 4, "wave {wave} should pair every device");
        metrics.merge(forward_all(&mut devices, &mut clients, 4, 16 * 1024).await);
    }

    assert_eq!(metrics.sessions, 8);
    assert!(metrics.bytes_forwarded > 0);
    print_metrics("relay small load", &metrics);
}

#[tokio::test]
#[ignore = "capacity load test: 50 devices / 50 concurrent sessions; run with --ignored"]
async fn relay_handles_v1_capacity() {
    let addr = spawn_relay(load_config(CAPACITY_SESSIONS)).await;
    let mut devices = register_devices(addr.port(), CAPACITY_SESSIONS).await;

    // Hold all 50 sessions open simultaneously. One session per device is a
    // relay invariant, so this needs 50 devices; the 16-device per-host
    // target is an agent-side discovery cap, not a relay session cap.
    let mut clients = pair_devices(addr.port(), &mut devices, SCOPE_CONTROL).await;
    assert_eq!(clients.len(), CAPACITY_SESSIONS);

    // The relay's session cap is 50 and all 50 are held, so the 51st claim
    // must be rejected. This also proves the 50 sessions are concurrent.
    let mut fifty_first = register_device(addr.port(), None).await;
    assert_claim_rejected(addr.port(), &mut fifty_first).await;

    let metrics = forward_all(&mut devices, &mut clients, 8, 64 * 1024).await;
    assert_eq!(metrics.sessions, CAPACITY_SESSIONS);
    assert_eq!(
        metrics.bytes_forwarded,
        (CAPACITY_SESSIONS * 8 * 2 * 64 * 1024) as u64
    );
    print_metrics("relay v1 capacity", &metrics);
}

#[tokio::test]
#[ignore = "needs the 50 held sessions of the capacity test; run with --ignored"]
async fn relay_rejects_the_51st_session() {
    let addr = spawn_relay(load_config(CAPACITY_SESSIONS)).await;
    let mut devices = register_devices(addr.port(), CAPACITY_SESSIONS).await;
    let clients = pair_devices(addr.port(), &mut devices, SCOPE_VIEW).await;
    assert_eq!(clients.len(), CAPACITY_SESSIONS);

    let mut fifty_first = register_device(addr.port(), None).await;
    assert_claim_rejected(addr.port(), &mut fifty_first).await;

    drop(clients);
    drain_session_ends(&mut devices).await;
}
