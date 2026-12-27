use std::{
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use device_farm_protocol::{
    Platform,
    wan::{
        MAX_WAN_CONTROL_BYTES, MAX_WAN_MESSAGE_BYTES, SCOPE_CONTROL, SCOPE_VIEW, WanControl,
        decode_wan_control, encode_wan_control,
    },
};
use device_farm_security::{
    DeviceKeypair, RegistrationClaims, decode_hex_exact, device_id_from_public_key, hex_encode,
    pairing_code_hash, registration_payload,
};
use farm_relay::{RelayConfig, new_state, router};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const TOKEN: &str = "test-enrollment-token";
const CODE: &str = "ABCDEFGHIJKLMNOP";
const GENERIC_CLAIM_REASON: &str = "invalid device or code";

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

fn default_config() -> RelayConfig {
    RelayConfig::new(TOKEN)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

async fn connect(addr: SocketAddr, path: &str) -> Ws {
    let (ws, _) = connect_async(format!("ws://{addr}{path}")).await.unwrap();
    ws
}

async fn send_msg(ws: &mut Ws, msg: &WanControl) {
    let text = String::from_utf8(encode_wan_control(msg).unwrap()).unwrap();
    ws.send(Message::Text(text)).await.unwrap();
}

async fn recv_control(ws: &mut Ws, dur: Duration) -> WanControl {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            remaining > Duration::ZERO,
            "timed out waiting for control message"
        );
        let msg = tokio::time::timeout(remaining, ws.next())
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

async fn recv_text(ws: &mut Ws, dur: Duration) -> String {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(remaining > Duration::ZERO, "timed out waiting for text");
        let msg = tokio::time::timeout(remaining, ws.next())
            .await
            .expect("timed out waiting for text")
            .expect("socket closed while waiting for text")
            .expect("websocket error while waiting for text");
        match msg {
            Message::Text(text) => return text,
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected message waiting for text: {other:?}"),
        }
    }
}

async fn recv_binary(ws: &mut Ws, dur: Duration) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(remaining > Duration::ZERO, "timed out waiting for binary");
        let msg = tokio::time::timeout(remaining, ws.next())
            .await
            .expect("timed out waiting for binary")
            .expect("socket closed while waiting for binary")
            .expect("websocket error while waiting for binary");
        match msg {
            Message::Binary(bytes) => return bytes,
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected message waiting for binary: {other:?}"),
        }
    }
}

async fn expect_closed(ws: &mut Ws, dur: Duration) {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(remaining > Duration::ZERO, "socket did not close");
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => return,
            Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => continue,
            Ok(Some(Ok(other))) => panic!("expected socket close, got {other:?}"),
            Err(_) => panic!("socket did not close"),
        }
    }
}

async fn expect_no_message(ws: &mut Ws, dur: Duration) {
    match tokio::time::timeout(dur, ws.next()).await {
        Err(_) => {}
        Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => {}
        Ok(other) => panic!("unexpected traffic on idle socket: {other:?}"),
    }
}

struct RegisterFields<'a> {
    device_id: Option<&'a str>,
    name: &'a str,
    model: Option<&'a str>,
    os_version: Option<&'a str>,
    capabilities: &'a [String],
}

fn default_register_fields<'a>(name: &'a str, capabilities: &'a [String]) -> RegisterFields<'a> {
    RegisterFields {
        device_id: None,
        name,
        model: Some("Pixel 8"),
        os_version: Some("14"),
        capabilities,
    }
}

fn agent_register_message(
    challenge_hex: &str,
    token: &str,
    keypair: &DeviceKeypair,
    fields: RegisterFields<'_>,
) -> WanControl {
    let challenge = decode_hex_exact::<32>(challenge_hex).expect("challenge hex");
    let public_key = keypair.public_key();
    let derived_device_id = device_id_from_public_key(&public_key);
    let device_id = fields.device_id.unwrap_or(&derived_device_id);
    let claims = RegistrationClaims {
        device_id,
        public_key: &public_key,
        name: fields.name,
        platform: Platform::Android,
        model: fields.model,
        os_version: fields.os_version,
        capabilities: fields.capabilities,
    };
    let payload = registration_payload(&challenge, &claims);
    let signature = keypair.sign(&payload);
    WanControl::AgentRegister {
        enrollment_token: token.to_string(),
        device_id: device_id.to_string(),
        public_key: hex_encode(&public_key),
        name: fields.name.to_string(),
        platform: Platform::Android,
        model: fields.model.map(str::to_string),
        os_version: fields.os_version.map(str::to_string),
        capabilities: fields.capabilities.to_vec(),
        signature: hex_encode(&signature),
    }
}

async fn connect_agent_with_challenge(addr: SocketAddr) -> (Ws, String) {
    let mut ws = connect(addr, "/ws/agent").await;
    let challenge = match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::RelayChallenge { challenge } => challenge,
        other => panic!("expected RelayChallenge, got {other:?}"),
    };
    (ws, challenge)
}

async fn complete_registration(
    ws: &mut Ws,
    challenge: &str,
    keypair: &DeviceKeypair,
    token: &str,
    name: &str,
) -> String {
    let capabilities = vec!["screen".to_string(), "input".to_string()];
    let msg = agent_register_message(
        challenge,
        token,
        keypair,
        default_register_fields(name, &capabilities),
    );
    send_msg(ws, &msg).await;
    match recv_control(ws, Duration::from_secs(2)).await {
        WanControl::AgentRegistered { device_id } => {
            assert_eq!(device_id, device_id_from_public_key(&keypair.public_key()));
            device_id
        }
        other => panic!("expected AgentRegistered, got {other:?}"),
    }
}

struct TestDevice {
    ws: Ws,
    device_id: String,
    public_key: String,
}

async fn register_device(addr: SocketAddr, keypair: &DeviceKeypair) -> TestDevice {
    let (mut ws, challenge) = connect_agent_with_challenge(addr).await;
    let device_id = complete_registration(&mut ws, &challenge, keypair, TOKEN, "Pixel 8").await;
    TestDevice {
        ws,
        device_id,
        public_key: hex_encode(&keypair.public_key()),
    }
}

fn code_hash_hex(device_id: &str, code: &str) -> String {
    hex_encode(&pairing_code_hash(device_id, code).unwrap())
}

async fn register_offer(
    ws: &mut Ws,
    device_id: &str,
    code_hash: &str,
    permissions: u8,
    expires_at_ms: u64,
) {
    send_msg(
        ws,
        &WanControl::OfferRegister {
            device_id: device_id.to_string(),
            code_hash: code_hash.to_string(),
            permissions,
            expires_at_ms,
        },
    )
    .await;
    match recv_control(ws, Duration::from_secs(2)).await {
        WanControl::OfferRegistered {
            device_id: got_id,
            code_hash: got_hash,
        } => {
            assert_eq!(got_id, device_id);
            assert_eq!(got_hash, code_hash);
        }
        other => panic!("expected OfferRegistered, got {other:?}"),
    }
}

async fn offer_code(device: &mut TestDevice, code: &str, permissions: u8) -> String {
    let hash = code_hash_hex(&device.device_id, code);
    register_offer(
        &mut device.ws,
        &device.device_id,
        &hash,
        permissions,
        now_ms() + 60_000,
    )
    .await;
    hash
}

async fn pair_session(addr: SocketAddr, device: &mut TestDevice, permissions: u8) -> (Ws, String) {
    let hash = offer_code(device, CODE, permissions).await;
    let mut client = connect(addr, "/ws/client").await;
    send_msg(
        &mut client,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: hash,
        },
    )
    .await;
    let accepted = recv_control(&mut client, Duration::from_secs(2)).await;
    let (session_id, device_id, perms, public_key) = match accepted {
        WanControl::ClaimAccepted {
            session_id,
            device_id,
            permissions,
            device_public_key,
        } => (session_id, device_id, permissions, device_public_key),
        other => panic!("expected ClaimAccepted, got {other:?}"),
    };
    assert_eq!(device_id, device.device_id);
    assert_eq!(perms, permissions);
    assert_eq!(public_key, device.public_key);
    assert!(decode_hex_exact::<16>(&session_id).is_some());
    let invite = recv_control(&mut device.ws, Duration::from_secs(2)).await;
    assert_eq!(
        invite,
        WanControl::SessionInvite {
            session_id: session_id.clone(),
            permissions,
        }
    );
    (client, session_id)
}

async fn reject_registration(addr: SocketAddr, build: impl FnOnce(&str) -> WanControl) {
    let (mut ws, challenge) = connect_agent_with_challenge(addr).await;
    let msg = build(&challenge);
    send_msg(&mut ws, &msg).await;
    let reply = recv_control(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(
        reply,
        WanControl::Error {
            reason: "registration rejected".to_string()
        }
    );
    expect_closed(&mut ws, Duration::from_secs(2)).await;
}

#[tokio::test]
async fn health_endpoint_returns_ok() {
    let addr = spawn_relay(default_config()).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let response = String::from_utf8_lossy(&buf);
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "response was {response}"
    );
    assert!(response.ends_with("ok"), "response was {response}");
}

#[tokio::test]
async fn agent_registration_challenge_and_valid_signature_accepted() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();

    let (mut ws, challenge) = connect_agent_with_challenge(addr).await;
    assert_eq!(challenge.len(), 64);
    assert!(decode_hex_exact::<32>(&challenge).is_some());

    let (second_ws, second_challenge) = connect_agent_with_challenge(addr).await;
    assert_ne!(challenge, second_challenge);
    drop(second_ws);

    let capabilities = vec!["screen".to_string(), "input".to_string()];
    let msg = agent_register_message(
        &challenge,
        TOKEN,
        &keypair,
        default_register_fields("Pixel 8", &capabilities),
    );
    send_msg(&mut ws, &msg).await;
    match recv_control(&mut ws, Duration::from_secs(2)).await {
        WanControl::AgentRegistered { device_id } => {
            assert_eq!(device_id, keypair.device_id());
        }
        other => panic!("expected AgentRegistered, got {other:?}"),
    }
}

#[tokio::test]
async fn registration_rejects_wrong_token_tampered_signature_and_bounds() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let capabilities = vec!["screen".to_string(), "input".to_string()];

    reject_registration(addr, |challenge| {
        agent_register_message(
            challenge,
            "wrong-token",
            &keypair,
            default_register_fields("Pixel 8", &capabilities),
        )
    })
    .await;

    reject_registration(addr, |challenge| {
        let mut msg = agent_register_message(
            challenge,
            TOKEN,
            &keypair,
            default_register_fields("Pixel 8", &capabilities),
        );
        if let WanControl::AgentRegister { signature, .. } = &mut msg {
            *signature = "00".repeat(64);
        }
        msg
    })
    .await;

    // Device ID must be derived from the public key.
    reject_registration(addr, |challenge| {
        let mut fields = default_register_fields("Pixel 8", &capabilities);
        fields.device_id = Some("aaaaaaaaaaaaaaaa");
        agent_register_message(challenge, TOKEN, &keypair, fields)
    })
    .await;

    // Malformed public key and signature shapes.
    reject_registration(addr, |challenge| {
        let mut msg = agent_register_message(
            challenge,
            TOKEN,
            &keypair,
            default_register_fields("Pixel 8", &capabilities),
        );
        if let WanControl::AgentRegister { public_key, .. } = &mut msg {
            *public_key = "not-hex".to_string();
        }
        msg
    })
    .await;

    // Empty name is outside the 1..=128 byte bounds.
    reject_registration(addr, |challenge| {
        agent_register_message(
            challenge,
            TOKEN,
            &keypair,
            default_register_fields("", &capabilities),
        )
    })
    .await;

    let long_name = "a".repeat(129);
    reject_registration(addr, |challenge| {
        agent_register_message(
            challenge,
            TOKEN,
            &keypair,
            default_register_fields(&long_name, &capabilities),
        )
    })
    .await;

    let long_model = "m".repeat(129);
    reject_registration(addr, |challenge| {
        let fields = RegisterFields {
            device_id: None,
            name: "Pixel 8",
            model: Some(&long_model),
            os_version: Some("14"),
            capabilities: &capabilities,
        };
        agent_register_message(challenge, TOKEN, &keypair, fields)
    })
    .await;

    let too_many_caps: Vec<String> = (0..33).map(|i| format!("cap{i}")).collect();
    reject_registration(addr, |challenge| {
        agent_register_message(
            challenge,
            TOKEN,
            &keypair,
            default_register_fields("Pixel 8", &too_many_caps),
        )
    })
    .await;

    let long_cap = vec!["c".repeat(65)];
    reject_registration(addr, |challenge| {
        agent_register_message(
            challenge,
            TOKEN,
            &keypair,
            default_register_fields("Pixel 8", &long_cap),
        )
    })
    .await;
}

#[tokio::test]
async fn duplicate_registration_closes_old_socket_and_clears_offers() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();

    let (mut old_ws, old_challenge) = connect_agent_with_challenge(addr).await;
    let device_id =
        complete_registration(&mut old_ws, &old_challenge, &keypair, TOKEN, "Old").await;
    let hash = code_hash_hex(&device_id, CODE);
    register_offer(
        &mut old_ws,
        &device_id,
        &hash,
        SCOPE_VIEW,
        now_ms() + 60_000,
    )
    .await;

    let (mut new_ws, new_challenge) = connect_agent_with_challenge(addr).await;
    let new_device_id =
        complete_registration(&mut new_ws, &new_challenge, &keypair, TOKEN, "New").await;
    assert_eq!(new_device_id, device_id);
    expect_closed(&mut old_ws, Duration::from_secs(2)).await;

    // The old socket's pending offer was cleared.
    let mut client = connect(addr, "/ws/client").await;
    send_msg(
        &mut client,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut client, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    // The new device socket remains usable.
    let new_hash = code_hash_hex(&device_id, "QRSTUVWXYZ234567");
    register_offer(
        &mut new_ws,
        &device_id,
        &new_hash,
        SCOPE_CONTROL,
        now_ms() + 60_000,
    )
    .await;
    send_msg(
        &mut client,
        &WanControl::Claim {
            device_id: device_id.clone(),
            code_hash: new_hash,
        },
    )
    .await;
    assert!(matches!(
        recv_control(&mut client, Duration::from_secs(2)).await,
        WanControl::ClaimAccepted { .. }
    ));
    assert!(matches!(
        recv_control(&mut new_ws, Duration::from_secs(2)).await,
        WanControl::SessionInvite { .. }
    ));
}

#[tokio::test]
async fn duplicate_registration_with_active_session_closes_old_browser() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let (mut browser, session_id) = pair_session(addr, &mut device, SCOPE_VIEW).await;

    // Re-register the same device from a new agent socket while the browser
    // still holds the old session.
    let (mut new_ws, new_challenge) = connect_agent_with_challenge(addr).await;
    let new_device_id =
        complete_registration(&mut new_ws, &new_challenge, &keypair, TOKEN, "New").await;
    assert_eq!(new_device_id, device.device_id);

    match recv_control(&mut browser, Duration::from_secs(2)).await {
        WanControl::SessionEnd {
            session_id: ended,
            reason,
        } => {
            assert_eq!(ended, session_id);
            assert_eq!(reason, "agent disconnected");
        }
        other => panic!("expected SessionEnd for the old browser, got {other:?}"),
    }
    expect_closed(&mut browser, Duration::from_secs(2)).await;
    expect_closed(&mut device.ws, Duration::from_secs(2)).await;
}

#[tokio::test]
async fn offers_reject_invalid_scope_hash_expiry_and_wrong_device() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let valid_hash = code_hash_hex(&device.device_id, CODE);
    let now = now_ms();

    let bad_offers = [
        WanControl::OfferRegister {
            device_id: device.device_id.clone(),
            code_hash: valid_hash.clone(),
            permissions: 3,
            expires_at_ms: now + 60_000,
        },
        WanControl::OfferRegister {
            device_id: device.device_id.clone(),
            code_hash: "abc".to_string(),
            permissions: SCOPE_VIEW,
            expires_at_ms: now + 60_000,
        },
        WanControl::OfferRegister {
            device_id: device.device_id.clone(),
            code_hash: "g".repeat(64),
            permissions: SCOPE_VIEW,
            expires_at_ms: now + 60_000,
        },
        WanControl::OfferRegister {
            device_id: device.device_id.clone(),
            code_hash: valid_hash.clone(),
            permissions: SCOPE_VIEW,
            expires_at_ms: now,
        },
        WanControl::OfferRegister {
            device_id: device.device_id.clone(),
            code_hash: valid_hash.clone(),
            permissions: SCOPE_VIEW,
            expires_at_ms: now + 300_000 + 10_000,
        },
        WanControl::OfferRegister {
            device_id: "aaaaaaaaaaaaaaaa".to_string(),
            code_hash: valid_hash.clone(),
            permissions: SCOPE_VIEW,
            expires_at_ms: now + 60_000,
        },
    ];
    for offer in bad_offers {
        send_msg(&mut device.ws, &offer).await;
        match recv_control(&mut device.ws, Duration::from_secs(2)).await {
            WanControl::Error { reason } => {
                assert!(!reason.is_empty());
            }
            other => panic!("expected generic Error, got {other:?}"),
        }
    }

    // Invalid revoke shape is rejected.
    send_msg(
        &mut device.ws,
        &WanControl::OfferRevoke {
            device_id: device.device_id.clone(),
            code_hash: "bad".to_string(),
        },
    )
    .await;
    assert!(matches!(
        recv_control(&mut device.ws, Duration::from_secs(2)).await,
        WanControl::Error { .. }
    ));

    // Valid offer at the exact upper TTL bound is accepted.
    register_offer(
        &mut device.ws,
        &device.device_id,
        &valid_hash,
        SCOPE_CONTROL,
        now_ms() + 300_000,
    )
    .await;
}

#[tokio::test]
async fn claims_reject_unknown_wrong_hash_expired_replaced_and_revoked_generically() {
    let addr = spawn_relay(default_config()).await;

    // Unknown device and invalid shapes.
    let mut client = connect(addr, "/ws/client").await;
    let bad_hash = "ab".repeat(32);
    for claim in [
        WanControl::Claim {
            device_id: "aaaaaaaaaaaaaaaa".to_string(),
            code_hash: bad_hash.clone(),
        },
        WanControl::Claim {
            device_id: "UPPERCASE1234567".to_string(),
            code_hash: bad_hash.clone(),
        },
        WanControl::Claim {
            device_id: "aaaaaaaaaaaaaaaa".to_string(),
            code_hash: "not-64-hex".to_string(),
        },
    ] {
        send_msg(&mut client, &claim).await;
        assert_eq!(
            recv_control(&mut client, Duration::from_secs(2)).await,
            WanControl::ClaimRejected {
                reason: GENERIC_CLAIM_REASON.to_string()
            }
        );
    }

    // Wrong hash, replaced offer, expired offer, revoked offer.
    let keypair_a = DeviceKeypair::generate();
    let mut device_a = register_device(addr, &keypair_a).await;
    let good_hash = code_hash_hex(&device_a.device_id, CODE);
    let wrong_hash = code_hash_hex(&device_a.device_id, "QRSTUVWXYZ234567");
    register_offer(
        &mut device_a.ws,
        &device_a.device_id,
        &good_hash,
        SCOPE_VIEW,
        now_ms() + 60_000,
    )
    .await;

    let mut wrong_client = connect(addr, "/ws/client").await;
    send_msg(
        &mut wrong_client,
        &WanControl::Claim {
            device_id: device_a.device_id.clone(),
            code_hash: wrong_hash.clone(),
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut wrong_client, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    // The wrong-hash claim did not consume the valid offer.
    pair_session(addr, &mut device_a, SCOPE_VIEW).await;

    // Replacement: registering a second offer replaces the first.
    let keypair_b = DeviceKeypair::generate();
    let mut device_b = register_device(addr, &keypair_b).await;
    let first_hash = code_hash_hex(&device_b.device_id, CODE);
    let second_hash = code_hash_hex(&device_b.device_id, "QRSTUVWXYZ234567");
    register_offer(
        &mut device_b.ws,
        &device_b.device_id,
        &first_hash,
        SCOPE_VIEW,
        now_ms() + 60_000,
    )
    .await;
    register_offer(
        &mut device_b.ws,
        &device_b.device_id,
        &second_hash,
        SCOPE_CONTROL,
        now_ms() + 60_000,
    )
    .await;
    let mut replaced_client = connect(addr, "/ws/client").await;
    send_msg(
        &mut replaced_client,
        &WanControl::Claim {
            device_id: device_b.device_id.clone(),
            code_hash: first_hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut replaced_client, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    send_msg(
        &mut replaced_client,
        &WanControl::Claim {
            device_id: device_b.device_id.clone(),
            code_hash: second_hash,
        },
    )
    .await;
    assert!(matches!(
        recv_control(&mut replaced_client, Duration::from_secs(2)).await,
        WanControl::ClaimAccepted { .. }
    ));
    assert!(matches!(
        recv_control(&mut device_b.ws, Duration::from_secs(2)).await,
        WanControl::SessionInvite { .. }
    ));

    // Expired offer.
    let keypair_c = DeviceKeypair::generate();
    let mut device_c = register_device(addr, &keypair_c).await;
    let expiring_hash = code_hash_hex(&device_c.device_id, CODE);
    register_offer(
        &mut device_c.ws,
        &device_c.device_id,
        &expiring_hash,
        SCOPE_VIEW,
        now_ms() + 150,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut expired_client = connect(addr, "/ws/client").await;
    send_msg(
        &mut expired_client,
        &WanControl::Claim {
            device_id: device_c.device_id.clone(),
            code_hash: expiring_hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut expired_client, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    // Revoked offer.
    let keypair_d = DeviceKeypair::generate();
    let mut device_d = register_device(addr, &keypair_d).await;
    let revoked_hash = code_hash_hex(&device_d.device_id, CODE);
    register_offer(
        &mut device_d.ws,
        &device_d.device_id,
        &revoked_hash,
        SCOPE_VIEW,
        now_ms() + 60_000,
    )
    .await;
    send_msg(
        &mut device_d.ws,
        &WanControl::OfferRevoke {
            device_id: device_d.device_id.clone(),
            code_hash: revoked_hash.clone(),
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut device_d.ws, Duration::from_secs(2)).await,
        WanControl::OfferRevoked {
            device_id: device_d.device_id.clone(),
            code_hash: revoked_hash.clone(),
        }
    );
    let mut revoked_client = connect(addr, "/ws/client").await;
    send_msg(
        &mut revoked_client,
        &WanControl::Claim {
            device_id: device_d.device_id.clone(),
            code_hash: revoked_hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut revoked_client, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
}

#[tokio::test]
async fn claim_accepts_and_pairs_with_ordered_invite_and_opaque_forwarding() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let hash = offer_code(&mut device, CODE, SCOPE_CONTROL).await;

    let mut client = connect(addr, "/ws/client").await;
    send_msg(
        &mut client,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: hash,
        },
    )
    .await;

    let accepted = recv_control(&mut client, Duration::from_secs(2)).await;
    let (session_id, permissions, device_public_key) = match accepted {
        WanControl::ClaimAccepted {
            session_id,
            device_id,
            permissions,
            device_public_key,
        } => {
            assert_eq!(device_id, device.device_id);
            (session_id, permissions, device_public_key)
        }
        other => panic!("expected ClaimAccepted, got {other:?}"),
    };
    assert_eq!(permissions, SCOPE_CONTROL);
    assert_eq!(device_public_key, device.public_key);
    assert_eq!(session_id.len(), 32);
    assert!(decode_hex_exact::<16>(&session_id).is_some());

    let invite = recv_control(&mut device.ws, Duration::from_secs(2)).await;
    assert_eq!(
        invite,
        WanControl::SessionInvite {
            session_id: session_id.clone(),
            permissions: SCOPE_CONTROL,
        }
    );

    // Handshake JSON forward in the browser -> agent direction. A browser may
    // only speak for its own session.
    let hello = WanControl::BrowserHello {
        session_id: session_id.clone(),
        ephemeral_public_key: "04abcd".to_string(),
        nonce: "00".to_string(),
    };
    let hello_text = String::from_utf8(encode_wan_control(&hello).unwrap()).unwrap();
    client
        .send(Message::Text(hello_text.clone()))
        .await
        .unwrap();
    assert_eq!(
        recv_text(&mut device.ws, Duration::from_secs(2)).await,
        hello_text
    );

    // A hello naming another session is dropped instead of disturbing it.
    let foreign_hello = WanControl::BrowserHello {
        session_id: "ff".repeat(16),
        ephemeral_public_key: "04abcd".to_string(),
        nonce: "00".to_string(),
    };
    client
        .send(Message::Text(
            String::from_utf8(encode_wan_control(&foreign_hello).unwrap()).unwrap(),
        ))
        .await
        .unwrap();
    expect_no_message(&mut device.ws, Duration::from_millis(150)).await;

    // Handshake JSON forwarded verbatim in the agent -> browser direction.
    let agent_hello = WanControl::AgentHello {
        session_id: session_id.clone(),
        ephemeral_public_key: "04cafe".to_string(),
        nonce: "11".to_string(),
        proof: "22".to_string(),
    };
    let agent_hello_text = String::from_utf8(encode_wan_control(&agent_hello).unwrap()).unwrap();
    device
        .ws
        .send(Message::Text(agent_hello_text.clone()))
        .await
        .unwrap();
    assert_eq!(
        recv_text(&mut client, Duration::from_secs(2)).await,
        agent_hello_text
    );

    // Opaque binary envelopes are forwarded byte-for-byte both ways.
    let browser_envelope = vec![
        0x01, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0xde, 0xad, 0xbe, 0xef, 0x99,
    ];
    client
        .send(Message::Binary(browser_envelope.clone()))
        .await
        .unwrap();
    assert_eq!(
        recv_binary(&mut device.ws, Duration::from_secs(2)).await,
        browser_envelope
    );

    let agent_envelope = vec![
        0x01, 0x01, 0, 0, 0, 0, 0, 0, 0, 1, 0xca, 0xfe, 0xba, 0xbe, 0x42,
    ];
    device
        .ws
        .send(Message::Binary(agent_envelope.clone()))
        .await
        .unwrap();
    assert_eq!(
        recv_binary(&mut client, Duration::from_secs(2)).await,
        agent_envelope
    );
}

#[tokio::test]
async fn second_view_claim_is_a_monitor_and_further_claims_are_rejected() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let (mut primary, primary_session) = pair_session(addr, &mut device, SCOPE_CONTROL).await;

    // One view offer claims the device's single monitor slot.
    let (mut monitor, monitor_session) = pair_session(addr, &mut device, SCOPE_VIEW).await;
    assert_ne!(primary_session, monitor_session);

    // A second monitor is rejected even though its offer is registered.
    let second_view_hash = offer_code(&mut device, "QRSTUVWXYZ234567", SCOPE_VIEW).await;
    let mut second_monitor = connect(addr, "/ws/client").await;
    send_msg(
        &mut second_monitor,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: second_view_hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut second_monitor, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    expect_no_message(&mut device.ws, Duration::from_millis(150)).await;

    // A second primary (control) is rejected while any session exists.
    let control_hash = offer_code(&mut device, "KLMNOPQRSTUVWXYZ", SCOPE_CONTROL).await;
    let mut second_primary = connect(addr, "/ws/client").await;
    send_msg(
        &mut second_primary,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: control_hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut second_primary, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    // Agent -> browser binary is routed by the session tag, and the tag is
    // stripped before the viewer sees the envelope.
    let primary_envelope = vec![1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0xaa];
    let mut tagged = vec![0x02];
    tagged.extend_from_slice(primary_session.as_bytes());
    tagged.extend_from_slice(&primary_envelope);
    device.ws.send(Message::Binary(tagged)).await.unwrap();
    assert_eq!(
        recv_binary(&mut primary, Duration::from_secs(2)).await,
        primary_envelope
    );

    let monitor_envelope = vec![1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xbb];
    let mut tagged = vec![0x02];
    tagged.extend_from_slice(monitor_session.as_bytes());
    tagged.extend_from_slice(&monitor_envelope);
    device.ws.send(Message::Binary(tagged)).await.unwrap();
    assert_eq!(
        recv_binary(&mut monitor, Duration::from_secs(2)).await,
        monitor_envelope
    );

    // Browser -> agent binary is tagged with the browser's session id so the
    // agent can pick the right keys.
    let browser_envelope = vec![1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0xcc];
    monitor
        .send(Message::Binary(browser_envelope.clone()))
        .await
        .unwrap();
    let forwarded = recv_binary(&mut device.ws, Duration::from_secs(2)).await;
    assert_eq!(forwarded[0], 0x02);
    assert_eq!(&forwarded[1..33], monitor_session.as_bytes());
    assert_eq!(&forwarded[33..], browser_envelope.as_slice());

    // The primary's browser leaving ends both sessions.
    primary.close(None).await.unwrap();
    let mut agent_ends = Vec::new();
    for _ in 0..2 {
        match recv_control(&mut device.ws, Duration::from_secs(2)).await {
            WanControl::SessionEnd { session_id, .. } => agent_ends.push(session_id),
            other => panic!("expected SessionEnd, got {other:?}"),
        }
    }
    agent_ends.sort();
    let mut expected = vec![primary_session, monitor_session];
    expected.sort();
    assert_eq!(agent_ends, expected);
    match recv_control(&mut monitor, Duration::from_secs(2)).await {
        WanControl::SessionEnd { .. } => {}
        other => panic!("expected SessionEnd for the monitor, got {other:?}"),
    }
    expect_closed(&mut monitor, Duration::from_secs(2)).await;
}

#[tokio::test]
async fn max_concurrent_sessions_is_enforced_and_freed_on_teardown() {
    let mut config = default_config();
    config.max_concurrent_sessions = 1;
    let addr = spawn_relay(config).await;

    let keypair_a = DeviceKeypair::generate();
    let keypair_b = DeviceKeypair::generate();
    let mut device_a = register_device(addr, &keypair_a).await;
    let mut device_b = register_device(addr, &keypair_b).await;
    let (first_client, first_session_id) = pair_session(addr, &mut device_a, SCOPE_VIEW).await;

    let hash_b = offer_code(&mut device_b, CODE, SCOPE_CONTROL).await;
    let mut second_client = connect(addr, "/ws/client").await;
    send_msg(
        &mut second_client,
        &WanControl::Claim {
            device_id: device_b.device_id.clone(),
            code_hash: hash_b.clone(),
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut second_client, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    expect_no_message(&mut device_b.ws, Duration::from_millis(150)).await;

    // End the first session by closing its browser; the cap is now free.
    drop(first_client);
    assert_eq!(
        recv_control(&mut device_a.ws, Duration::from_secs(2)).await,
        WanControl::SessionEnd {
            session_id: first_session_id,
            reason: "browser disconnected".to_string(),
        }
    );

    let mut third_client = connect(addr, "/ws/client").await;
    send_msg(
        &mut third_client,
        &WanControl::Claim {
            device_id: device_b.device_id.clone(),
            code_hash: hash_b,
        },
    )
    .await;
    assert!(matches!(
        recv_control(&mut third_client, Duration::from_secs(2)).await,
        WanControl::ClaimAccepted { .. }
    ));
    assert!(matches!(
        recv_control(&mut device_b.ws, Duration::from_secs(2)).await,
        WanControl::SessionInvite { .. }
    ));
}

#[tokio::test]
async fn browser_close_sends_session_end_to_agent_and_agent_stays_open() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let (mut client, session_id) = pair_session(addr, &mut device, SCOPE_CONTROL).await;

    client.close(None).await.unwrap();
    assert_eq!(
        recv_control(&mut device.ws, Duration::from_secs(2)).await,
        WanControl::SessionEnd {
            session_id,
            reason: "browser disconnected".to_string(),
        }
    );

    // Agent keeps its device socket and can offer a new session.
    let new_hash = offer_code(&mut device, "QRSTUVWXYZ234567", SCOPE_VIEW).await;
    let mut next_client = connect(addr, "/ws/client").await;
    send_msg(
        &mut next_client,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: new_hash,
        },
    )
    .await;
    assert!(matches!(
        recv_control(&mut next_client, Duration::from_secs(2)).await,
        WanControl::ClaimAccepted { .. }
    ));
    assert!(matches!(
        recv_control(&mut device.ws, Duration::from_secs(2)).await,
        WanControl::SessionInvite { .. }
    ));
}

#[tokio::test]
async fn agent_disconnect_sends_session_end_and_closes_browser() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let (mut client, session_id) = pair_session(addr, &mut device, SCOPE_VIEW).await;

    device.ws.close(None).await.unwrap();
    assert_eq!(
        recv_control(&mut client, Duration::from_secs(2)).await,
        WanControl::SessionEnd {
            session_id,
            reason: "agent disconnected".to_string(),
        }
    );
    expect_closed(&mut client, Duration::from_secs(2)).await;
}

#[tokio::test]
async fn agent_session_end_forwards_to_browser_and_closes_it() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let (mut client, session_id) = pair_session(addr, &mut device, SCOPE_CONTROL).await;

    // SessionActive is accepted when paired (no Error is sent back).
    send_msg(
        &mut device.ws,
        &WanControl::SessionActive {
            session_id: session_id.clone(),
        },
    )
    .await;
    expect_no_message(&mut device.ws, Duration::from_millis(150)).await;

    send_msg(
        &mut device.ws,
        &WanControl::SessionEnd {
            session_id: session_id.clone(),
            reason: "host ended".to_string(),
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut client, Duration::from_secs(2)).await,
        WanControl::SessionEnd {
            session_id,
            reason: "host ended".to_string(),
        }
    );
    expect_closed(&mut client, Duration::from_secs(2)).await;

    // Agent stays open and no duplicate SessionEnd is sent back to it.
    offer_code(&mut device, "QRSTUVWXYZ234567", SCOPE_VIEW).await;
    expect_no_message(&mut device.ws, Duration::from_millis(150)).await;
}

#[tokio::test]
async fn paired_browser_relay_owned_controls_are_not_forwarded_to_agent() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let (mut browser, session_id) = pair_session(addr, &mut device, SCOPE_VIEW).await;
    let code_hash = "ab".repeat(32);

    // These controls belong to the relay/agent side; a paired browser must not
    // be able to deliver them to the agent.
    for message in [
        WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: code_hash.clone(),
        },
        WanControl::OfferRegister {
            device_id: device.device_id.clone(),
            code_hash: code_hash.clone(),
            permissions: SCOPE_CONTROL,
            expires_at_ms: now_ms() + 60_000,
        },
        WanControl::SessionEnd {
            session_id: session_id.clone(),
            reason: "forged".to_string(),
        },
        WanControl::SessionActive {
            session_id: session_id.clone(),
        },
    ] {
        send_msg(&mut browser, &message).await;
    }
    // Keep reading until the quiet window ends: any forwarded control fails.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, device.ws.next()).await {
            Err(_) => break,
            Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => continue,
            other => panic!("browser-sent relay control leaked to the agent: {other:?}"),
        }
    }

    // Browser-owned controls still forward: the socket is paired and healthy.
    send_msg(
        &mut browser,
        &WanControl::BrowserHello {
            session_id: session_id.clone(),
            ephemeral_public_key: "00".repeat(65),
            nonce: "00".repeat(32),
        },
    )
    .await;
    assert!(matches!(
        recv_control(&mut device.ws, Duration::from_secs(2)).await,
        WanControl::BrowserHello { .. }
    ));
}

#[tokio::test]
async fn rate_limit_rejects_third_claim_generically() {
    let mut config = default_config();
    config.claim_limit = 2;
    config.claim_window = Duration::from_secs(60);
    let addr = spawn_relay(config).await;

    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let valid_hash = offer_code(&mut device, CODE, SCOPE_CONTROL).await;
    let wrong_hash = "ab".repeat(32);

    // Two failed attempts consume this IP's window.
    let mut first = connect(addr, "/ws/client").await;
    send_msg(
        &mut first,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: wrong_hash.clone(),
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut first, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    let mut second = connect(addr, "/ws/client").await;
    send_msg(
        &mut second,
        &WanControl::Claim {
            device_id: "aaaaaaaaaaaaaaaa".to_string(),
            code_hash: wrong_hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut second, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    // Third attempt is rate-limited even though it matches a live offer.
    let mut third = connect(addr, "/ws/client").await;
    send_msg(
        &mut third,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: valid_hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut third, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    expect_no_message(&mut device.ws, Duration::from_millis(200)).await;
}

#[tokio::test]
async fn client_preclaim_malformed_and_oversized_messages_are_rejected() {
    let addr = spawn_relay(default_config()).await;

    let mut malformed = connect(addr, "/ws/client").await;
    malformed
        .send(Message::Text("{not json".to_string()))
        .await
        .unwrap();
    assert_eq!(
        recv_control(&mut malformed, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    // Binary frames before a valid claim are rejected and the socket closes.
    malformed
        .send(Message::Binary(vec![0x01, 0x02, 0x03]))
        .await
        .unwrap();
    assert_eq!(
        recv_control(&mut malformed, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    expect_closed(&mut malformed, Duration::from_secs(2)).await;

    let mut oversized = connect(addr, "/ws/client").await;
    let huge_text = "x".repeat(MAX_WAN_CONTROL_BYTES + 1);
    oversized.send(Message::Text(huge_text)).await.unwrap();
    assert_eq!(
        recv_control(&mut oversized, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    expect_closed(&mut oversized, Duration::from_secs(2)).await;

    // The relay is still healthy and can serve a new registration.
    let keypair = DeviceKeypair::generate();
    let _device = register_device(addr, &keypair).await;
}

#[tokio::test]
async fn stalled_browser_queue_is_bounded_and_tears_down_session() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    // Keep the browser socket open but never read from it; the agent floods
    // binary frames until OS buffers plus the bounded outbound queue fill.
    let (browser, session_id) = pair_session(addr, &mut device, SCOPE_CONTROL).await;
    let frame = vec![0x5au8; 64 * 1024];
    for _ in 0..400 {
        if device
            .ws
            .send(Message::Binary(frame.clone()))
            .await
            .is_err()
        {
            break;
        }
    }

    let end = loop {
        match recv_control(&mut device.ws, Duration::from_secs(5)).await {
            WanControl::SessionEnd {
                session_id: ended_id,
                reason,
            } => break (ended_id, reason),
            _ => continue,
        }
    };
    assert_eq!(end, (session_id, "browser disconnected".to_string()));

    // The agent socket survives and can offer a fresh session.
    let hash = offer_code(&mut device, "QRSTUVWXYZ234567", SCOPE_VIEW).await;
    let mut next_client = connect(addr, "/ws/client").await;
    send_msg(
        &mut next_client,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: hash,
        },
    )
    .await;
    assert!(matches!(
        recv_control(&mut next_client, Duration::from_secs(2)).await,
        WanControl::ClaimAccepted { .. }
    ));
    assert!(matches!(
        recv_control(&mut device.ws, Duration::from_secs(2)).await,
        WanControl::SessionInvite { .. }
    ));
    drop(browser);
}

#[tokio::test]
async fn stalled_agent_queue_tears_down_agent_and_notifies_browser() {
    let addr = spawn_relay(default_config()).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    // Keep the agent socket open but never read from it; the browser floods
    // binary frames until the agent's OS buffers and bounded queue fill.
    let (browser, session_id) = pair_session(addr, &mut device, SCOPE_CONTROL).await;
    let (mut browser_sink, mut browser_stream) = browser.split();
    let frame = vec![0xa5u8; 64 * 1024];
    let mut ended: Option<(String, String)> = None;
    for _ in 0..500 {
        tokio::select! {
            biased;
            message = browser_stream.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(WanControl::SessionEnd { session_id, reason }) =
                            decode_wan_control(text.as_bytes())
                        {
                            ended = Some((session_id, reason));
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(_)) | Some(Err(_)) | None => break,
                }
            }
            result = browser_sink.send(Message::Binary(frame.clone())) => {
                if result.is_err() {
                    break;
                }
            }
        }
    }
    let end = if let Some(end) = ended {
        end
    } else {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), browser_stream.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Some(WanControl::SessionEnd { session_id, reason }) =
                        decode_wan_control(text.as_bytes())
                    {
                        break (session_id, reason);
                    }
                }
                Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => {}
                other => panic!("expected SessionEnd before close, got {other:?}"),
            }
        }
    };
    assert_eq!(end, (session_id, "agent disconnected".to_string()));

    // The agent was torn down: claiming its device now fails generically.
    let mut client = connect(addr, "/ws/client").await;
    send_msg(
        &mut client,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: code_hash_hex(&device.device_id, CODE),
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut client, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    // The relay remains healthy for other devices/sessions.
    let keypair_2 = DeviceKeypair::generate();
    let mut device_2 = register_device(addr, &keypair_2).await;
    let (mut client_2, session_2) = pair_session(addr, &mut device_2, SCOPE_VIEW).await;
    let hello_text = serde_json::to_string(&WanControl::BrowserHello {
        session_id: session_2,
        ephemeral_public_key: "04ee".to_string(),
        nonce: "44".to_string(),
    })
    .unwrap();
    client_2
        .send(Message::Text(hello_text.clone()))
        .await
        .unwrap();
    assert_eq!(
        recv_text(&mut device_2.ws, Duration::from_secs(2)).await,
        hello_text
    );
}

#[tokio::test]
async fn paired_malformed_and_oversized_messages_do_not_affect_other_sessions() {
    let addr = spawn_relay(default_config()).await;

    let keypair_1 = DeviceKeypair::generate();
    let keypair_2 = DeviceKeypair::generate();
    let keypair_3 = DeviceKeypair::generate();
    let mut device_1 = register_device(addr, &keypair_1).await;
    let mut device_2 = register_device(addr, &keypair_2).await;
    let mut device_3 = register_device(addr, &keypair_3).await;
    let (mut client_1, session_1) = pair_session(addr, &mut device_1, SCOPE_CONTROL).await;
    let (mut client_2, session_2) = pair_session(addr, &mut device_2, SCOPE_VIEW).await;
    let (mut client_3, session_3) = pair_session(addr, &mut device_3, SCOPE_VIEW).await;

    // Malformed control JSON from the agent is rejected without hurting its
    // own session or other sessions.
    device_1
        .ws
        .send(Message::Text("not-json".to_string()))
        .await
        .unwrap();
    assert_eq!(
        recv_control(&mut device_1.ws, Duration::from_secs(2)).await,
        WanControl::Error {
            reason: "invalid message".to_string()
        }
    );
    expect_no_message(&mut client_1, Duration::from_millis(100)).await;

    let hello_text = serde_json::to_string(&WanControl::BrowserHello {
        session_id: session_1.clone(),
        ephemeral_public_key: "04aa".to_string(),
        nonce: "11".to_string(),
    })
    .unwrap();
    client_1
        .send(Message::Text(hello_text.clone()))
        .await
        .unwrap();
    assert_eq!(
        recv_text(&mut device_1.ws, Duration::from_secs(2)).await,
        hello_text
    );

    // Malformed control JSON from a paired browser closes that browser and
    // tears down only its session.
    client_2
        .send(Message::Text("{broken".to_string()))
        .await
        .unwrap();
    assert_eq!(
        recv_control(&mut device_2.ws, Duration::from_secs(2)).await,
        WanControl::SessionEnd {
            session_id: session_2,
            reason: "browser disconnected".to_string(),
        }
    );
    expect_closed(&mut client_2, Duration::from_secs(2)).await;

    // Session 3 is unaffected.
    let hello_3 = serde_json::to_string(&WanControl::BrowserHello {
        session_id: session_3.clone(),
        ephemeral_public_key: "04bb".to_string(),
        nonce: "22".to_string(),
    })
    .unwrap();
    client_3.send(Message::Text(hello_3.clone())).await.unwrap();
    assert_eq!(
        recv_text(&mut device_3.ws, Duration::from_secs(2)).await,
        hello_3
    );

    // Oversized binary message beyond MAX_WAN_MESSAGE_BYTES closes the sender
    // and tears down its session.
    let oversized_binary = vec![0u8; MAX_WAN_MESSAGE_BYTES + 1];
    // The relay may close the connection while the client is still writing
    // the oversized frame, so either an error or a completed send is valid.
    let _ = client_3.send(Message::Binary(oversized_binary)).await;
    assert_eq!(
        recv_control(&mut device_3.ws, Duration::from_secs(3)).await,
        WanControl::SessionEnd {
            session_id: session_3.clone(),
            reason: "browser disconnected".to_string(),
        }
    );
    expect_closed(&mut client_3, Duration::from_secs(2)).await;

    // Oversized control JSON from an agent is rejected and closes that agent.
    let huge_control = "x".repeat(MAX_WAN_CONTROL_BYTES + 1);
    device_1.ws.send(Message::Text(huge_control)).await.unwrap();
    assert_eq!(
        recv_control(&mut device_1.ws, Duration::from_secs(2)).await,
        WanControl::Error {
            reason: "invalid message".to_string()
        }
    );
    expect_closed(&mut device_1.ws, Duration::from_secs(2)).await;

    // The relay is still healthy and can serve new sessions.
    let keypair_4 = DeviceKeypair::generate();
    let mut device_4 = register_device(addr, &keypair_4).await;
    let (mut client_4, session_4) = pair_session(addr, &mut device_4, SCOPE_VIEW).await;
    let ping = WanControl::BrowserHello {
        session_id: session_4,
        ephemeral_public_key: "04cc".to_string(),
        nonce: "33".to_string(),
    };
    send_msg(&mut client_4, &ping).await;
    assert!(
        decode_wan_control(
            recv_text(&mut device_4.ws, Duration::from_secs(2))
                .await
                .as_bytes()
        )
        .is_some()
    );
}

/// Keeps an agent socket alive (answering relay pings) while forwarding
/// decoded control messages to the test.
fn spawn_agent_pump(mut ws: Ws) -> mpsc::UnboundedReceiver<WanControl> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(message) = ws.next().await {
            match message {
                Ok(Message::Ping(payload)) => {
                    if ws.send(Message::Pong(payload)).await.is_err() {
                        break;
                    }
                }
                Ok(Message::Text(text)) => {
                    if let Some(control) = decode_wan_control(text.as_bytes())
                        && tx.send(control).is_err()
                    {
                        break;
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    rx
}

/// Reads until the socket closes, counting ping frames seen before the close.
async fn expect_closed_counting_pings(mut ws: Ws, dur: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + dur;
    let mut pings = 0;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(remaining > Duration::ZERO, "socket did not close");
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Ping(_)))) => pings += 1,
            Ok(Some(Ok(Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => return pings,
            Ok(Some(Ok(other))) => panic!("expected socket close, got {other:?}"),
            Err(_) => panic!("socket did not close"),
        }
    }
}

#[tokio::test]
async fn relay_pings_connected_sockets() {
    let addr = spawn_relay(
        default_config()
            .with_ping_interval(Duration::from_millis(50))
            .with_idle_timeout(Duration::from_secs(30)),
    )
    .await;
    let mut ws = connect(addr, "/ws/client").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(remaining > Duration::ZERO, "no ping received");
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Ping(_)))) => break,
            Ok(Some(Ok(Message::Pong(_)))) => {}
            Ok(Some(Ok(other))) => panic!("unexpected message before ping: {other:?}"),
            Ok(other) => panic!("socket closed before ping: {other:?}"),
            Err(_) => panic!("no ping received before deadline"),
        }
    }
}

#[tokio::test]
async fn silent_browser_is_closed_after_idle_timeout_and_agent_gets_session_end() {
    let addr = spawn_relay(
        default_config()
            .with_ping_interval(Duration::from_millis(50))
            .with_idle_timeout(Duration::from_millis(300)),
    )
    .await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let (browser, session_id) = pair_session(addr, &mut device, SCOPE_VIEW).await;

    // Keep the agent socket alive while the browser stays silent.
    let mut events = spawn_agent_pump(device.ws);
    let end = loop {
        match tokio::time::timeout(Duration::from_secs(3), events.recv()).await {
            Ok(Some(WanControl::SessionEnd {
                session_id: ended,
                reason,
            })) => break (ended, reason),
            Ok(Some(_)) => continue,
            Ok(None) => panic!("agent socket closed before SessionEnd"),
            Err(_) => panic!("timed out waiting for SessionEnd"),
        }
    };
    assert_eq!(end, (session_id, "browser disconnected".to_string()));

    // The relay pinged the browser before closing it for inactivity.
    let pings = expect_closed_counting_pings(browser, Duration::from_secs(2)).await;
    assert!(
        pings >= 1,
        "relay should ping before closing an idle socket"
    );
}

#[tokio::test]
async fn device_claim_limit_rejects_generically() {
    let addr = spawn_relay(default_config().with_device_claim(1, Duration::from_secs(60))).await;
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let hash = offer_code(&mut device, CODE, SCOPE_VIEW).await;

    // The first attempt (wrong hash) consumes this device's window.
    let mut first = connect(addr, "/ws/client").await;
    send_msg(
        &mut first,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: "ab".repeat(32),
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut first, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    // A second claim for the same device is rejected even though the offer is live.
    let mut second = connect(addr, "/ws/client").await;
    send_msg(
        &mut second,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut second, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    expect_no_message(&mut device.ws, Duration::from_millis(150)).await;
}

#[tokio::test]
async fn global_claim_limit_rejects_generically() {
    let addr = spawn_relay(default_config().with_global_claim(1, Duration::from_secs(60))).await;

    // The first attempt consumes the global window.
    let mut first = connect(addr, "/ws/client").await;
    send_msg(
        &mut first,
        &WanControl::Claim {
            device_id: "aaaaaaaaaaaaaaaa".to_string(),
            code_hash: "ab".repeat(32),
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut first, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );

    // A claim for an unrelated live offer is now rejected by the global window.
    let keypair = DeviceKeypair::generate();
    let mut device = register_device(addr, &keypair).await;
    let hash = offer_code(&mut device, CODE, SCOPE_VIEW).await;
    let mut second = connect(addr, "/ws/client").await;
    send_msg(
        &mut second,
        &WanControl::Claim {
            device_id: device.device_id.clone(),
            code_hash: hash,
        },
    )
    .await;
    assert_eq!(
        recv_control(&mut second, Duration::from_secs(2)).await,
        WanControl::ClaimRejected {
            reason: GENERIC_CLAIM_REASON.to_string()
        }
    );
    expect_no_message(&mut device.ws, Duration::from_millis(150)).await;
}

/// Connects an agent, retrying while the per-IP connection cap is still held
/// by a socket that was just closed.
async fn connect_agent_when_slot_available(addr: SocketAddr) -> (Ws, String) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "connection slot was not released"
        );
        let mut ws = connect(addr, "/ws/agent").await;
        match recv_control(&mut ws, Duration::from_secs(2)).await {
            WanControl::RelayChallenge { challenge } => return (ws, challenge),
            WanControl::Error { .. } => {
                expect_closed(&mut ws, Duration::from_secs(2)).await;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            other => panic!("unexpected relay reply: {other:?}"),
        }
    }
}

#[tokio::test]
async fn max_connections_per_ip_rejects_second_agent_and_frees_after_close() {
    let addr = spawn_relay(default_config().with_max_connections_per_ip(1)).await;
    let keypair = DeviceKeypair::generate();
    let mut first = register_device(addr, &keypair).await;

    // A second agent connection from the same IP is accepted, told generically
    // that registration was rejected, and closed.
    let mut second = connect(addr, "/ws/agent").await;
    assert_eq!(
        recv_control(&mut second, Duration::from_secs(2)).await,
        WanControl::Error {
            reason: "registration rejected".to_string()
        }
    );
    expect_closed(&mut second, Duration::from_secs(2)).await;

    // The first connection is unaffected.
    offer_code(&mut first, CODE, SCOPE_VIEW).await;

    // Closing the first frees its slot for a new agent.
    first.ws.close(None).await.unwrap();
    let (mut third, challenge) = connect_agent_when_slot_available(addr).await;
    let device_id = complete_registration(&mut third, &challenge, &keypair, TOKEN, "Pixel 8").await;
    assert_eq!(device_id, keypair.device_id());
}

#[tokio::test]
async fn register_limit_rejects_second_registration_generically() {
    let addr = spawn_relay(default_config().with_register_limit(1, Duration::from_secs(60))).await;
    let keypair = DeviceKeypair::generate();
    let _first = register_device(addr, &keypair).await;

    // The second registration attempt from the same IP is rejected with the
    // existing generic reason and the socket is closed.
    let (mut second, challenge) = connect_agent_with_challenge(addr).await;
    let capabilities = vec!["screen".to_string(), "input".to_string()];
    let msg = agent_register_message(
        &challenge,
        TOKEN,
        &keypair,
        default_register_fields("Pixel 8", &capabilities),
    );
    send_msg(&mut second, &msg).await;
    assert_eq!(
        recv_control(&mut second, Duration::from_secs(2)).await,
        WanControl::Error {
            reason: "registration rejected".to_string()
        }
    );
    expect_closed(&mut second, Duration::from_secs(2)).await;
}
