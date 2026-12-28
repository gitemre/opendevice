//! Relay client tests.

use super::*;

use device_farm_agent::{AgentConfig, AgentError, AgentRuntime, FakeBackend, SecretStore};
use device_farm_security::SessionKeys;
use farm_relay::{RelayConfig, new_state, router};
use std::net::SocketAddr;

#[path = "p2p_lab.rs"]
mod p2p_lab;

/// Keeps the E2E on the file keystore: never touches the real OS keychain.
struct FileOnlyStore;

impl SecretStore for FileOnlyStore {
    fn load(&self, _account: &str) -> Result<Option<Vec<u8>>, AgentError> {
        Err(AgentError::Internal(
            "farm-wall tests use the file keystore".to_string(),
        ))
    }

    fn store(&self, _account: &str, _secret: &[u8]) -> Result<(), AgentError> {
        Err(AgentError::Internal(
            "farm-wall tests use the file keystore".to_string(),
        ))
    }

    fn delete(&self, _account: &str) -> Result<(), AgentError> {
        Err(AgentError::Internal(
            "farm-wall tests use the file keystore".to_string(),
        ))
    }
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "farm-wall-relay-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp data dir");
    dir
}

async fn wait_for(timeout: Duration, what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A real `farm-relay` served in-process on an ephemeral loopback port.
async fn start_test_relay() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind relay");
    let addr = listener.local_addr().expect("relay addr");
    let state = new_state(RelayConfig::new("test-enrollment-token"));
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    addr
}

/// A real agent with the fake device, connected to the test relay.
async fn start_agent(relay: SocketAddr) -> AgentRuntime {
    let mut config = AgentConfig::new(
        format!("ws://{relay}"),
        "test-enrollment-token",
        temp_dir("agent"),
    );
    config.reconnect_initial = Duration::from_millis(25);
    config.reconnect_max = Duration::from_millis(100);
    config.secret_store = Arc::new(FileOnlyStore);
    let runtime =
        AgentRuntime::start(config, vec![Arc::new(FakeBackend::new())]).expect("agent starts");
    wait_for(Duration::from_secs(5), "agent relay connection", || {
        runtime.snapshot().devices.iter().any(|d| d.relay_connected)
    })
    .await;
    runtime
}

/// Waits for the session to become active and returns its granted scope.
async fn wait_active(events: &mut mpsc::Receiver<RelayEvent>) -> RelayScope {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "relay session never became active");
        match tokio::time::timeout(remaining, events.recv())
            .await
            .expect("active timeout")
        {
            Some(RelayEvent::Status(RelayStatus::Active(scope))) => return scope,
            Some(RelayEvent::Status(RelayStatus::Ended(reason))) => {
                panic!("relay ended before it was active: {reason}")
            }
            Some(_) => {}
            None => panic!("relay events closed before the session was active"),
        }
    }
}

/// Pair the wall's relay session through the real relay and agent; returns
/// the input sender, event receiver and shared stats.
fn start_viewer(
    relay: SocketAddr,
    device_id: &str,
    code: &str,
) -> (
    mpsc::Sender<Frame>,
    mpsc::Receiver<RelayEvent>,
    RelayStats,
    tokio::task::JoinHandle<()>,
) {
    let target = RelayTarget {
        relay_url: format!("ws://{relay}"),
        device_id: device_id.to_string(),
        code: code.to_string(),
    };
    let (events_tx, events) = mpsc::channel(EVENT_QUEUE);
    let (input, input_rx) = mpsc::channel(8);
    let stats = RelayStats::default();
    let task = tokio::spawn(run(
        target,
        events_tx,
        input_rx,
        stats.clone(),
        MediaMetrics::default(),
    ));
    (input, events, stats, task)
}

#[tokio::test]
async fn sealed_input_reaches_a_real_agent_and_view_scope_drops_it() {
    let relay = start_test_relay().await;
    let runtime = start_agent(relay).await;
    let device_id = runtime.snapshot().devices[0].device_id.clone();

    // Control code: sealed tap and text envelopes reach the agent and the
    // fake device echoes them back through the encrypted channel.
    let issued = runtime
        .create_code(&device_id, SCOPE_CONTROL, Some(60))
        .await
        .expect("control code");
    let (input, mut events, stats, session) = start_viewer(relay, &device_id, &issued.code);
    assert_eq!(wait_active(&mut events).await, RelayScope::Control);
    input.send(Frame::tap(0.25, 0.75)).await.expect("queue tap");
    input
        .send(Frame::text_input("hello"))
        .await
        .expect("queue text");

    let (mut tap_echo, mut text_echo) = (false, false);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !(tap_echo && text_echo) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "input echo timeout");
        match tokio::time::timeout(remaining, events.recv())
            .await
            .expect("echo timeout")
        {
            Some(RelayEvent::Frame(Frame::DeviceLog(line))) => {
                if line.contains("fake input Tap") {
                    assert!(line.contains("0.250") && line.contains("0.750"), "{line}");
                    tap_echo = true;
                }
                if line == "fake text hello" {
                    text_echo = true;
                }
            }
            Some(_) => {}
            None => panic!("relay events closed before the echoes"),
        }
    }
    assert_eq!(stats.dropped_input(), 0, "control input is never dropped");
    session.abort();
    wait_for(Duration::from_secs(5), "agent session teardown", || {
        runtime
            .snapshot()
            .devices
            .first()
            .is_some_and(|device| device.active_session.is_none())
    })
    .await;

    // View code: the wall still drains the input queue but seals nothing
    // and counts the drops; no echo can come back.
    let issued = runtime
        .create_code(&device_id, device_farm_protocol::wan::SCOPE_VIEW, Some(60))
        .await
        .expect("view code");
    let (input, mut events, stats, session) = start_viewer(relay, &device_id, &issued.code);
    assert_eq!(wait_active(&mut events).await, RelayScope::View);
    input.send(Frame::tap(0.5, 0.5)).await.expect("queue tap");
    input
        .send(Frame::text_input("blocked"))
        .await
        .expect("queue text");
    wait_for(Duration::from_secs(2), "dropped view input", || {
        stats.dropped_input() == 2
    })
    .await;
    let echo = tokio::time::timeout(Duration::from_millis(300), async {
        while let Some(event) = events.recv().await {
            if let RelayEvent::Frame(Frame::DeviceLog(line)) = event
                && (line.contains("fake input") || line.contains("fake text"))
            {
                return line;
            }
        }
        panic!("relay events closed while watching for an echo");
    })
    .await;
    assert!(
        echo.is_err(),
        "view input must not reach the agent: {echo:?}"
    );
    session.abort();
}

fn test_keys() -> SessionKeys {
    SessionKeys {
        auth: [1; 32],
        b2a: [2; 32],
        a2b: [3; 32],
    }
}

fn sealer(scope: RelayScope, stats: &RelayStats) -> (InputSealer, EncryptedChannel) {
    let keys = test_keys();
    let channel = Arc::new(Mutex::new(EncryptedChannel::new_browser(&keys)));
    (
        InputSealer::new(channel, scope, stats.clone()),
        EncryptedChannel::new_agent(&keys),
    )
}

#[test]
fn scope_follows_the_claimed_permissions() {
    assert_eq!(
        RelayScope::from_permissions(device_farm_protocol::wan::SCOPE_VIEW),
        RelayScope::View
    );
    assert_eq!(
        RelayScope::from_permissions(SCOPE_CONTROL),
        RelayScope::Control
    );
    // Anything that is not the control scope never gets input.
    assert_eq!(RelayScope::from_permissions(0), RelayScope::View);
    assert!(!RelayScope::View.allows_input());
    assert!(RelayScope::Control.allows_input());
}

#[test]
fn view_scope_drops_and_counts_input_without_sealing() {
    let keys = test_keys();
    let channel = Arc::new(Mutex::new(EncryptedChannel::new_browser(&keys)));
    let stats = RelayStats::default();
    let view = InputSealer::new(Arc::clone(&channel), RelayScope::View, stats.clone());
    assert!(view.seal(&Frame::tap(0.5, 0.5)).is_none());
    assert!(view.seal(&Frame::text_input("hello")).is_none());
    assert_eq!(stats.dropped_input(), 2);

    // Nothing was sealed, so the send sequence never advanced: the first
    // frame a control sealer sends on the same channel is sequence 0.
    let control = InputSealer::new(channel, RelayScope::Control, stats.clone());
    let envelope = control.seal(&Frame::tap(0.1, 0.2)).expect("control seals");
    assert_eq!(envelope[2..10], 0u64.to_be_bytes());
    let mut agent = EncryptedChannel::new_agent(&keys);
    assert!(matches!(
        Frame::decode(&agent.open(&envelope).unwrap()),
        Some(Frame::InputEvent(_))
    ));
    assert_eq!(stats.dropped_input(), 2);
}

#[test]
fn control_scope_seals_input_in_order() {
    let stats = RelayStats::default();
    let (sealer, mut agent) = sealer(RelayScope::Control, &stats);
    let tap = sealer.seal(&Frame::tap(0.25, 0.75)).expect("sealed tap");
    let text = sealer
        .seal(&Frame::text_input("hello"))
        .expect("sealed text");
    assert_eq!(stats.dropped_input(), 0);
    // Sequence numbers follow the send order, not the read loop.
    assert_eq!(tap[2..10], 0u64.to_be_bytes());
    assert_eq!(text[2..10], 1u64.to_be_bytes());
    // The agent opens them in the same order and sees the exact frames.
    assert!(matches!(
        Frame::decode(&agent.open(&tap).unwrap()),
        Some(Frame::InputEvent(_))
    ));
    assert!(matches!(
        Frame::decode(&agent.open(&text).unwrap()),
        Some(Frame::TextInput(ref text)) if text == "hello"
    ));
}

#[test]
fn parse_requires_a_relay_and_a_pair() {
    assert_eq!(RelayTarget::parse(None, None).unwrap(), None);
    assert_eq!(RelayTarget::parse(Some(""), Some("abc")).unwrap(), None);
    assert!(RelayTarget::parse(Some("ws://r"), None).is_err());
    assert!(RelayTarget::parse(Some("ws://r"), Some("no-colon")).is_err());
    assert!(RelayTarget::parse(Some("ws://r"), Some("short:code")).is_err());
}

#[test]
fn an_empty_relay_url_means_the_default() {
    let target =
        RelayTarget::from_fields("", "abcdefghijklmnop", "ABCD-EFGH-IJKL-MNOP").expect("a target");
    assert_eq!(target.relay_url, DEFAULT_RELAY_URL);
}

#[test]
fn parse_reads_a_target() {
    let target = RelayTarget::parse(
        Some("ws://127.0.0.1:8080/"),
        Some("ABCDEFGHIJKLMNOP:ABCD-EFGH-IJKL-MNOP"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(target.relay_url, "ws://127.0.0.1:8080/");
    assert_eq!(target.device_id, "abcdefghijklmnop");
    assert_eq!(target.code, "ABCD-EFGH-IJKL-MNOP");
}

#[test]
fn fields_are_validated_and_normalized() {
    let target = RelayTarget::from_fields(
        " http://127.0.0.1:8091/ ",
        " ABCDEFGHIJKLMNOP ",
        " abcd-efgh-ijkl-mnop ",
    )
    .unwrap();
    assert_eq!(target.relay_url, "ws://127.0.0.1:8091");
    assert_eq!(target.device_id, "abcdefghijklmnop");
    assert_eq!(target.code, "abcd-efgh-ijkl-mnop");

    assert_eq!(
        RelayTarget::from_fields("", "abcdefghijklmnop", "AAAABBBBCCCCDDDD")
            .expect("the URL defaults")
            .relay_url,
        DEFAULT_RELAY_URL
    );
    assert!(
        RelayTarget::from_fields("ftp://relay", "abcdefghijklmnop", "AAAABBBBCCCCDDDD").is_err()
    );
    assert!(RelayTarget::from_fields("ws://r", "short", "AAAABBBBCCCCDDDD").is_err());
    assert!(RelayTarget::from_fields("ws://r", "abcdefghijklmnop", "AAAA0000BBBB1111").is_err());
}

#[test]
fn debug_redacts_the_pairing_code() {
    let target = RelayTarget {
        relay_url: "ws://r".into(),
        device_id: "abcdefghijklmnop".into(),
        code: "AAAABBBBCCCCDDDD".into(),
    };
    let debug = format!("{target:?}");
    assert!(!debug.contains("AAAABBBBCCCCDDDD"), "{debug}");
    assert!(debug.contains("redacted"), "{debug}");
}

#[test]
fn a_wrong_agent_proof_is_rejected() {
    // The proof check is the gate that keeps an impostor relay from man-in-the-middling.
    let auth = [7u8; 32];
    let hash = [9u8; 32];
    let expected = device_farm_security::agent_proof(&auth, &hash);
    assert!(verify_proof(&expected, &expected));
    let mut tampered = expected;
    tampered[0] ^= 1;
    assert!(!verify_proof(&expected, &tampered));
}

#[tokio::test]
async fn farm_wall_guest_upgrades_to_direct_p2p_against_real_farm_server() {
    use device_farm_protocol::{DeviceInfo, DeviceStatus, InputKind, Platform};
    use farm_server::{
        remote_share::{RemoteShareStatus, StartRemoteShareRequest},
        state::{DeviceEntry, Hub, ServerCmd},
    };
    use std::sync::atomic::AtomicU64;

    // Start a real farm-relay + real RFC 5389 UDP STUN responder.
    let relay = start_test_relay().await;
    let (stun_addr, stun_task) = device_farm_p2p::spawn_stun_server("127.0.0.1:0".parse().unwrap())
        .await
        .expect("spawn STUN responder");
    let stun_probe = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let observed =
        device_farm_p2p::stun::query_stun_on_socket(&stun_probe, stun_addr, Duration::from_secs(2))
            .await
            .expect("STUN responder returns reflexive addr");
    assert_eq!(observed, stun_probe.local_addr().unwrap());

    // Register a device on a real farm-server Hub.
    let hub = Arc::new(Hub::new());
    let (control_tx, mut control_rx) = mpsc::channel::<ServerCmd>(32);
    let entry = DeviceEntry::with_control(
        DeviceInfo {
            id: "ios-live-p2p".to_string(),
            name: "Test iPhone".to_string(),
            platform: Platform::Ios,
            model: Some("iPhone13,2".to_string()),
            os_version: Some("27.3".to_string()),
            serial: "00008101-live".to_string(),
            status: DeviceStatus::Idle,
            screen_width: 1170,
            screen_height: 2532,
            density_dpi: None,
            battery_level: Some(0.98),
            temperature_celsius: None,
            connected_at: 0,
            last_seen: 0,
        },
        control_tx,
    );
    let video_bus = Arc::clone(&entry.video);
    hub.register_device(entry);

    // Start a real Host remote share and obtain a 9-digit AnyDesk-style code.
    let relay_url = format!("ws://{relay}");
    let share_status = hub
        .remote_shares()
        .start(
            Arc::clone(&hub),
            "ios-live-p2p".to_string(),
            StartRemoteShareRequest {
                relay_url: relay_url.clone(),
                enrollment_token: "test-enrollment-token".to_string(),
                scope: "control".to_string(),
                ttl_secs: 120,
                require_approval: true,
            },
        )
        .await
        .expect("start remote share");
    let code = match share_status {
        RemoteShareStatus::Waiting { code, .. } => code,
        other => panic!("expected Waiting status, got {other:?}"),
    };

    // Connect the REAL farm-wall Guest viewer using ONLY the 9-digit code.
    let target = RelayTarget::from_short_code(&relay_url, &code).expect("9-digit target");
    let (events_tx, mut events) = mpsc::channel(EVENT_QUEUE);
    let (input_tx, input_rx) = mpsc::channel(16);
    let stats = RelayStats::default();
    let decoded_nals = Arc::new(AtomicU64::new(0));
    let decoded_counter = Arc::clone(&decoded_nals);
    let video_sink = VideoSink::new(
        |_info| {},
        move |_nal| {
            decoded_counter.fetch_add(1, Ordering::SeqCst);
            true
        },
    );
    let viewer_task = tokio::spawn(run_with_video_sink(
        target,
        events_tx,
        input_rx,
        stats,
        MediaMetrics::default(),
        Some(video_sink),
    ));

    // 1. Wait for Host PendingApproval, click Accept, then wait for E2EE session active + mTLS Direct P2P upgrade.
    let approval_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        if matches!(
            hub.remote_shares().status("ios-live-p2p"),
            RemoteShareStatus::PendingApproval { .. }
        ) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < approval_deadline,
            "timed out waiting for Host PendingApproval, got {:?}",
            hub.remote_shares().status("ios-live-p2p")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    hub.remote_shares()
        .decide("ios-live-p2p", true)
        .expect("host accepts incoming connection");
    assert!(matches!(
        hub.remote_shares().status("ios-live-p2p"),
        RemoteShareStatus::ConnectingPeer | RemoteShareStatus::Active { .. }
    ));
    assert!(hub.remote_shares().decide("ios-live-p2p", true).is_err());

    let t0 = Instant::now();
    let mut active = false;
    let mut p2p_active = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while !(active && p2p_active) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for Active ({active}) + DirectP2p ({p2p_active})"
        );
        match tokio::time::timeout(remaining, events.recv())
            .await
            .expect("event timeout")
        {
            Some(RelayEvent::Status(RelayStatus::Active(RelayScope::Control))) => active = true,
            Some(RelayEvent::Transport(RelayTransport::DirectP2p)) => p2p_active = true,
            Some(RelayEvent::Status(RelayStatus::Ended(reason))) => {
                panic!("session ended unexpectedly: {reason}")
            }
            Some(_) => {}
            None => panic!("events channel closed"),
        }
    }
    let upgrade_ms = t0.elapsed().as_millis();
    assert!(matches!(
        hub.remote_shares().status("ios-live-p2p"),
        RemoteShareStatus::Active { ref transport, .. } if transport == "p2p"
    ));

    // 2. Stream live video NALs over Direct P2P QUIC into farm-wall's VideoSink.
    let before_nals = decoded_nals.load(Ordering::SeqCst);
    for seq in 0u64..5 {
        video_bus.lock().unwrap().publish(Frame::VideoNal(VideoNal {
            pts_us: 16_666 * (seq + 1),
            is_keyframe: seq == 0,
            data: vec![0, 0, 0, 1, 0x65, seq as u8],
        }));
    }
    wait_for(Duration::from_secs(3), "Direct P2P video NALs", || {
        decoded_nals.load(Ordering::SeqCst) >= before_nals + 5
    })
    .await;

    // 3. Send a touch tap from farm-wall over Direct P2P QUIC and measure latency.
    let tap_start = Instant::now();
    input_tx
        .send(Frame::input(0.5, 0.5, InputKind::Tap))
        .await
        .expect("send tap");
    let mut saw_tap = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(cmd)) =
            tokio::time::timeout(Duration::from_millis(500), control_rx.recv()).await
            && matches!(cmd, ServerCmd::Raw(Frame::InputEvent(ev)) if ev.kind == InputKind::Tap)
        {
            saw_tap = true;
            break;
        }
    }
    assert!(saw_tap, "farm-wall Direct P2P tap must reach farm-server");
    let tap_ms = tap_start.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "LIVE E2E Direct P2P OK: handshake+upgrade={upgrade_ms} ms, tap latency={tap_ms:.2} ms, 5/5 video NALs delivered"
    );

    // 4. Host stops sharing -> Guest ends cleanly.
    assert!(hub.remote_shares().stop("ios-live-p2p"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut ended = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(RelayEvent::Status(RelayStatus::Ended(_)))) =
            tokio::time::timeout(Duration::from_millis(500), events.recv()).await
        {
            ended = true;
            break;
        }
    }
    assert!(ended, "Guest must receive Ended when Host stops sharing");

    viewer_task.abort();
    stun_task.abort();
}
