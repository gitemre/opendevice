//! End-to-end test for `farm-server`'s on-demand E2EE WAN remote-share bridge
//! against a real `farm-relay` server.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use device_farm_p2p::P2pSession;
use device_farm_protocol::{
    ControlMsg, DeviceInfo, DeviceStatus, Frame, InputKind, Platform,
    frame::VideoNal,
    wan::{
        SCOPE_CONTROL, WAN_PROTOCOL_VERSION, WanControl, decode_wan_control, encode_wan_control,
    },
};
use device_farm_security::{
    EncryptedChannel, EphemeralSecret, HandshakeTranscript, agent_proof, browser_proof,
    canonicalize_short_pairing_code, decode_hex_exact, derive_session_keys,
    device_id_from_public_key, hex_encode, random_bytes, short_code_hash, transcript_hash,
    verify_proof,
};
use farm_server::{
    remote_share::{RemoteShareStatus, StartRemoteShareRequest},
    state::{DeviceEntry, Hub, ServerCmd},
};
use futures_util::{SinkExt, StreamExt};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const ENROLLMENT_TOKEN: &str = "test-global-relay-secret";

async fn spawn_relay() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
    let addr = listener.local_addr().expect("relay addr");
    let state = farm_relay::new_state(farm_relay::RelayConfig::new(ENROLLMENT_TOKEN));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            farm_relay::router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (addr, handle)
}

#[tokio::test]
async fn remote_share_bridges_e2ee_video_and_input_through_real_relay() {
    let (relay_addr, relay_task) = spawn_relay().await;
    let hub = Arc::new(Hub::new());
    let (control_tx, mut control_rx) = mpsc::channel::<ServerCmd>(32);

    let info = DeviceInfo {
        id: "ios-test-1".to_string(),
        name: "Test iPhone".to_string(),
        platform: Platform::Ios,
        model: Some("iPhone 12".to_string()),
        os_version: Some("18.2".to_string()),
        serial: "00008101-test".to_string(),
        status: DeviceStatus::Idle,
        screen_width: 1170,
        screen_height: 2532,
        density_dpi: None,
        battery_level: Some(0.95),
        temperature_celsius: None,
        connected_at: 0,
        last_seen: 0,
    };
    let entry = DeviceEntry::with_control(info, control_tx);
    let initial_nal = Frame::VideoNal(VideoNal {
        pts_us: 1000,
        is_keyframe: true,
        data: vec![0, 0, 0, 1, 0x65, 1, 2, 3, 4],
    });
    entry.video.lock().unwrap().publish(initial_nal.clone());
    hub.register_device(entry);

    let relay_url = format!("ws://{relay_addr}");
    let status = hub
        .remote_shares()
        .start(
            Arc::clone(&hub),
            "ios-test-1".to_string(),
            StartRemoteShareRequest {
                relay_url: relay_url.clone(),
                enrollment_token: ENROLLMENT_TOKEN.to_string(),
                scope: "control".to_string(),
                ttl_secs: 120,
                require_approval: true,
            },
        )
        .await
        .expect("start remote share");

    let (code, expected_relay_device_id) = match status {
        RemoteShareStatus::Waiting {
            code,
            relay_device_id,
            ..
        } => (code, relay_device_id),
        other => panic!("expected Waiting status, got {other:?}"),
    };

    // AnyDesk-style 9-digit formatted code (`XXX XXX XXX`), claimed WITHOUT knowing device_id!
    assert_eq!(code.len(), 11, "expected XXX XXX XXX format, got {code:?}");
    let canonical = canonicalize_short_pairing_code(&code).expect("canonical 9-digit code");
    let code_hash = hex_encode(&short_code_hash(&canonical).expect("short code hash"));

    // Connect as an E2EE guest viewer via farm-relay /ws/client with ONLY the 9-digit code.
    let (mut ws, _) = connect_async(format!("{relay_url}/ws/client"))
        .await
        .expect("connect guest to relay");
    let claim = WanControl::Claim {
        device_id: String::new(),
        code_hash,
    };
    ws.send(Message::Text(
        String::from_utf8(encode_wan_control(&claim).unwrap()).unwrap(),
    ))
    .await
    .unwrap();

    let (session_id, matched_device_id, permissions, device_public_key_hex) = match ws.next().await
    {
        Some(Ok(Message::Text(text))) => match decode_wan_control(text.as_bytes()) {
            Some(WanControl::ClaimAccepted {
                session_id,
                device_id,
                permissions,
                device_public_key,
            }) => (session_id, device_id, permissions, device_public_key),
            other => panic!("expected ClaimAccepted, got {other:?}"),
        },
        other => panic!("unexpected ws message: {other:?}"),
    };
    assert_eq!(matched_device_id, expected_relay_device_id);
    assert_eq!(permissions, SCOPE_CONTROL);

    let device_public_key = decode_hex_exact::<32>(&device_public_key_hex).expect("pubkey");
    assert_eq!(
        device_id_from_public_key(&device_public_key),
        matched_device_id
    );

    let ephemeral = EphemeralSecret::generate();
    let browser_public_key = ephemeral.public_key_bytes();
    let browser_nonce = random_bytes::<32>();
    let hello = WanControl::BrowserHello {
        session_id: session_id.clone(),
        ephemeral_public_key: hex_encode(&browser_public_key),
        nonce: hex_encode(&browser_nonce),
    };
    ws.send(Message::Text(
        String::from_utf8(encode_wan_control(&hello).unwrap()).unwrap(),
    ))
    .await
    .unwrap();

    let (agent_pub_hex, agent_nonce_hex, agent_proof_hex) = match ws.next().await {
        Some(Ok(Message::Text(text))) => match decode_wan_control(text.as_bytes()) {
            Some(WanControl::AgentHello {
                ephemeral_public_key,
                nonce,
                proof,
                ..
            }) => (ephemeral_public_key, nonce, proof),
            other => panic!("expected AgentHello, got {other:?}"),
        },
        other => panic!("unexpected ws message: {other:?}"),
    };

    let agent_public_key = decode_hex_exact::<65>(&agent_pub_hex).expect("agent pub");
    let agent_nonce = decode_hex_exact::<32>(&agent_nonce_hex).expect("agent nonce");
    let shared_secret = ephemeral.shared_secret(&agent_public_key).expect("ecdh");
    let transcript = HandshakeTranscript {
        version: WAN_PROTOCOL_VERSION,
        session_id: decode_hex_exact::<16>(&session_id).expect("sid"),
        device_id: matched_device_id.clone(),
        permissions,
        device_public_key,
        browser_public_key,
        agent_public_key,
        browser_nonce,
        agent_nonce,
    };
    let keys = derive_session_keys(&shared_secret, &canonical, &transcript).expect("keys");
    let hash = transcript_hash(&transcript);
    let expected_agent = agent_proof(&keys.auth, &hash);
    let actual_agent = decode_hex_exact::<32>(&agent_proof_hex).expect("proof");
    assert!(verify_proof(&expected_agent, &actual_agent));

    let finish = WanControl::BrowserFinish {
        session_id: session_id.clone(),
        proof: hex_encode(&browser_proof(&keys.auth, &hash)),
    };
    ws.send(Message::Text(
        String::from_utf8(encode_wan_control(&finish).unwrap()).unwrap(),
    ))
    .await
    .unwrap();

    let mut channel = EncryptedChannel::new_browser(&keys);

    // Host must enter PendingApproval and NOT stream video until Accept is clicked!
    let approval_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if matches!(
            hub.remote_shares().status("ios-test-1"),
            RemoteShareStatus::PendingApproval { .. }
        ) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < approval_deadline,
            "timed out waiting for PendingApproval, got {:?}",
            hub.remote_shares().status("ios-test-1")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    hub.remote_shares()
        .decide("ios-test-1", true)
        .expect("host accepts incoming connection");

    // 1. Expect encrypted StreamInfo followed by cached VideoNal.
    let first = match tokio::time::timeout(Duration::from_secs(3), ws.next()).await {
        Ok(Some(Ok(Message::Binary(env)))) => {
            Frame::decode(&channel.open(&env).expect("decrypt StreamInfo")).expect("decode frame")
        }
        other => panic!("expected encrypted StreamInfo, got {other:?}"),
    };
    assert!(matches!(first, Frame::StreamInfo(info) if info.screen_width == 1170));

    let second = match tokio::time::timeout(Duration::from_secs(3), ws.next()).await {
        Ok(Some(Ok(Message::Binary(env)))) => {
            Frame::decode(&channel.open(&env).expect("decrypt VideoNal")).expect("decode frame")
        }
        other => panic!("expected encrypted VideoNal, got {other:?}"),
    };
    assert_eq!(second.encode(), initial_nal.encode());

    // 2. Send a privileged InstallAppRequest from the remote guest — it MUST be dropped!
    let evil_install = Frame::control(ControlMsg::InstallAppRequest {
        request_id: 999,
        path: "/etc/passwd".to_string(),
        filename: "evil.ipa".to_string(),
    });
    let sealed_evil = channel.seal(&evil_install.encode()).expect("seal evil");
    ws.send(Message::Binary(sealed_evil)).await.unwrap();

    // 2b. Send an encrypted tap from the remote guest and verify it reaches the host device
    //     while the InstallAppRequest never did.
    let tap = Frame::input(0.5, 0.5, InputKind::Tap);
    let sealed_tap = channel.seal(&tap.encode()).expect("seal tap");
    ws.send(Message::Binary(sealed_tap)).await.unwrap();

    let mut saw_tap = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(cmd)) =
            tokio::time::timeout(Duration::from_millis(500), control_rx.recv()).await
        {
            if let ServerCmd::Raw(ref frame) = cmd {
                assert!(
                    !matches!(frame.decode_control(), Some(ControlMsg::InstallAppRequest { .. })),
                    "WAN guest must NEVER be able to inject InstallAppRequest"
                );
            }
            if matches!(cmd, ServerCmd::Raw(Frame::InputEvent(ev)) if ev.kind == InputKind::Tap) {
                saw_tap = true;
                break;
            }
        }
    }
    assert!(
        saw_tap,
        "remote encrypted tap must reach host device control_tx"
    );

    // 3. Stopping the share closes the remote session and returns status to Idle.
    assert!(hub.remote_shares().stop("ios-test-1"));
    assert_eq!(
        hub.remote_shares().status("ios-test-1"),
        RemoteShareStatus::Idle
    );

    relay_task.abort();
}

#[tokio::test]
async fn remote_share_upgrades_to_direct_p2p_and_falls_back_to_relay_seamlessly() {
    let (relay_addr, relay_task) = spawn_relay().await;
    let hub = Arc::new(Hub::new());
    let (control_tx, mut control_rx) = mpsc::channel::<ServerCmd>(32);

    let info = DeviceInfo {
        id: "ios-p2p-1".to_string(),
        name: "P2P iPhone".to_string(),
        platform: Platform::Ios,
        model: Some("iPhone 12".to_string()),
        os_version: Some("18.2".to_string()),
        serial: "00008101-p2p".to_string(),
        status: DeviceStatus::Idle,
        screen_width: 1170,
        screen_height: 2532,
        density_dpi: None,
        battery_level: Some(0.95),
        temperature_celsius: None,
        connected_at: 0,
        last_seen: 0,
    };
    let entry = DeviceEntry::with_control(info, control_tx);
    let video_bus = Arc::clone(&entry.video);
    hub.register_device(entry);

    let relay_url = format!("ws://{relay_addr}");
    let status = hub
        .remote_shares()
        .start(
            Arc::clone(&hub),
            "ios-p2p-1".to_string(),
            StartRemoteShareRequest {
                relay_url: relay_url.clone(),
                enrollment_token: ENROLLMENT_TOKEN.to_string(),
                scope: "control".to_string(),
                ttl_secs: 120,
                require_approval: false,
            },
        )
        .await
        .expect("start remote share");

    let code = match status {
        RemoteShareStatus::Waiting { code, .. } => code,
        other => panic!("expected Waiting status, got {other:?}"),
    };
    let canonical = canonicalize_short_pairing_code(&code).expect("canonical 9-digit code");
    let code_hash = hex_encode(&short_code_hash(&canonical).expect("short code hash"));

    // Connect Guest over Relay and complete E2EE handshake.
    let (mut ws, _) = connect_async(format!("{relay_url}/ws/client"))
        .await
        .expect("connect guest to relay");
    ws.send(Message::Text(
        String::from_utf8(
            encode_wan_control(&WanControl::Claim {
                device_id: String::new(),
                code_hash,
            })
            .unwrap(),
        )
        .unwrap(),
    ))
    .await
    .unwrap();

    let (session_id, matched_device_id, permissions, device_public_key_hex) = match ws.next().await
    {
        Some(Ok(Message::Text(text))) => match decode_wan_control(text.as_bytes()) {
            Some(WanControl::ClaimAccepted {
                session_id,
                device_id,
                permissions,
                device_public_key,
            }) => (session_id, device_id, permissions, device_public_key),
            other => panic!("expected ClaimAccepted, got {other:?}"),
        },
        other => panic!("unexpected ws message: {other:?}"),
    };

    let device_public_key = decode_hex_exact::<32>(&device_public_key_hex).expect("pubkey");
    let ephemeral = EphemeralSecret::generate();
    let browser_public_key = ephemeral.public_key_bytes();
    let browser_nonce = random_bytes::<32>();
    ws.send(Message::Text(
        String::from_utf8(
            encode_wan_control(&WanControl::BrowserHello {
                session_id: session_id.clone(),
                ephemeral_public_key: hex_encode(&browser_public_key),
                nonce: hex_encode(&browser_nonce),
            })
            .unwrap(),
        )
        .unwrap(),
    ))
    .await
    .unwrap();

    let (agent_pub_hex, agent_nonce_hex, agent_proof_hex) = match ws.next().await {
        Some(Ok(Message::Text(text))) => match decode_wan_control(text.as_bytes()) {
            Some(WanControl::AgentHello {
                ephemeral_public_key,
                nonce,
                proof,
                ..
            }) => (ephemeral_public_key, nonce, proof),
            other => panic!("expected AgentHello, got {other:?}"),
        },
        other => panic!("unexpected ws message: {other:?}"),
    };
    let agent_public_key = decode_hex_exact::<65>(&agent_pub_hex).expect("agent pub");
    let agent_nonce = decode_hex_exact::<32>(&agent_nonce_hex).expect("agent nonce");
    let shared_secret = ephemeral.shared_secret(&agent_public_key).expect("ecdh");
    let transcript = HandshakeTranscript {
        version: WAN_PROTOCOL_VERSION,
        session_id: decode_hex_exact::<16>(&session_id).expect("sid"),
        device_id: matched_device_id,
        permissions,
        device_public_key,
        browser_public_key,
        agent_public_key,
        browser_nonce,
        agent_nonce,
    };
    let keys = derive_session_keys(&shared_secret, &canonical, &transcript).expect("keys");
    let hash = transcript_hash(&transcript);
    assert!(verify_proof(
        &agent_proof(&keys.auth, &hash),
        &decode_hex_exact::<32>(&agent_proof_hex).expect("proof")
    ));
    ws.send(Message::Text(
        String::from_utf8(
            encode_wan_control(&WanControl::BrowserFinish {
                session_id: session_id.clone(),
                proof: hex_encode(&browser_proof(&keys.auth, &hash)),
            })
            .unwrap(),
        )
        .unwrap(),
    ))
    .await
    .unwrap();

    let auth_key = keys.auth;
    let mut channel = EncryptedChannel::new_browser(&keys);

    // 1. Wait for Host's encrypted ControlMsg::P2pOffer over Relay.
    let (host_candidates, host_cert_sha256) = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            let msg = tokio::time::timeout_at(deadline, ws.next())
                .await
                .expect("timed out waiting for Host P2pOffer");
            if let Some(Ok(Message::Binary(env))) = msg
                && let Ok(plain) = channel.open(&env)
                && let Some(Frame::ControlFrame(cf)) = Frame::decode(&plain)
                && let Ok(ControlMsg::P2pOffer {
                    candidates,
                    cert_sha256,
                }) = serde_json::from_slice::<ControlMsg>(&cf.json)
            {
                break (candidates, cert_sha256);
            }
        }
    };
    assert!(!host_candidates.is_empty());
    assert_eq!(host_cert_sha256.len(), 64);

    // 2. Prepare Guest P2P session, send Guest P2pOffer with mTLS cert fingerprint, and upgrade to Direct QUIC.
    let guest_session = P2pSession::prepare(Some(&relay_url), false)
        .await
        .expect("prepare guest P2P");
    let guest_offer = Frame::control(ControlMsg::P2pOffer {
        candidates: guest_session.candidates().to_vec(),
        cert_sha256: guest_session.cert_sha256().to_string(),
    });
    let sealed_offer = channel.seal(&guest_offer.encode()).expect("seal offer");
    ws.send(Message::Binary(sealed_offer)).await.unwrap();

    let mut p2p_link = guest_session
        .upgrade_as_guest(&host_candidates, &host_cert_sha256, auth_key)
        .await
        .expect("Guest Direct P2P upgrade");

    // 3. Confirm Host switches status to `transport: "p2p"` and emits P2pSwitch(true).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("timed out waiting for P2pSwitch(true)");
        if let Some(Ok(Message::Binary(env))) = msg
            && let Ok(plain) = channel.open(&env)
            && let Some(Frame::ControlFrame(cf)) = Frame::decode(&plain)
            && matches!(
                serde_json::from_slice::<ControlMsg>(&cf.json),
                Ok(ControlMsg::P2pSwitch { active: true })
            )
        {
            break;
        }
    }
    assert!(matches!(
        hub.remote_shares().status("ios-p2p-1"),
        RemoteShareStatus::Active { ref transport, .. } if transport == "p2p"
    ));

    // 4. Live video now flows directly over QUIC P2P (not Relay).
    let p2p_nal = Frame::VideoNal(VideoNal {
        pts_us: 99_000,
        is_keyframe: true,
        data: vec![0, 0, 0, 1, 0x65, 7, 7, 7],
    });
    video_bus.lock().unwrap().publish(p2p_nal.clone());

    let mut saw_p2p_video = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(500), p2p_link.recv()).await
            && frame.encode() == p2p_nal.encode()
        {
            saw_p2p_video = true;
            break;
        }
    }
    assert!(saw_p2p_video, "live video must arrive over Direct P2P QUIC");

    // 5. Guest touch event flows over Direct P2P QUIC to Host device.
    p2p_link
        .send_control(&Frame::input(0.3, 0.7, InputKind::Tap))
        .await
        .expect("send P2P tap");
    let mut saw_p2p_tap = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(cmd)) =
            tokio::time::timeout(Duration::from_millis(500), control_rx.recv()).await
            && matches!(cmd, ServerCmd::Raw(Frame::InputEvent(ev)) if ev.kind == InputKind::Tap)
        {
            saw_p2p_tap = true;
            break;
        }
    }
    assert!(saw_p2p_tap, "Direct P2P tap must reach Host device");

    // 6. Drop the Direct P2P QUIC link — Host must fall back seamlessly to Relay!
    p2p_link.close();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("timed out waiting for P2pSwitch(false) fallback");
        if let Some(Ok(Message::Binary(env))) = msg
            && let Ok(plain) = channel.open(&env)
            && let Some(Frame::ControlFrame(cf)) = Frame::decode(&plain)
            && matches!(
                serde_json::from_slice::<ControlMsg>(&cf.json),
                Ok(ControlMsg::P2pSwitch { active: false })
            )
        {
            break;
        }
    }
    assert!(matches!(
        hub.remote_shares().status("ios-p2p-1"),
        RemoteShareStatus::Active { ref transport, .. } if transport == "relay"
    ));

    // 7. Subsequent live video continues flowing over Relay with zero session drop!
    let fallback_nal = Frame::VideoNal(VideoNal {
        pts_us: 120_000,
        is_keyframe: true,
        data: vec![0, 0, 0, 1, 0x65, 5, 5, 5],
    });
    video_bus.lock().unwrap().publish(fallback_nal.clone());

    let mut saw_fallback_video = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Binary(env)))) =
            tokio::time::timeout(Duration::from_millis(500), ws.next()).await
            && let Ok(plain) = channel.open(&env)
            && let Some(frame) = Frame::decode(&plain)
            && frame.encode() == fallback_nal.encode()
        {
            saw_fallback_video = true;
            break;
        }
    }
    assert!(
        saw_fallback_video,
        "video must continue seamlessly over Relay after Direct P2P drops"
    );

    assert!(hub.remote_shares().stop("ios-p2p-1"));
    relay_task.abort();
}
