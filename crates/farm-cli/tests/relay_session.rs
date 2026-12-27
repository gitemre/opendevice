//! End-to-end session against an in-process mock relay: claim, browser
//! handshake, encrypted frames, optional tap, and the closing summary.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use device_farm_protocol::wan::{
    SCOPE_CONTROL, SCOPE_VIEW, WAN_PROTOCOL_VERSION, WanControl, decode_wan_control,
    encode_wan_control,
};
use device_farm_protocol::{Frame, StreamInfo, types::InputKind};
use device_farm_security::{
    DeviceKeypair, EncryptedChannel, EphemeralSecret, HandshakeTranscript, agent_proof,
    browser_proof, canonicalize_pairing_code, decode_hex_exact, derive_session_keys, hex_encode,
    pairing_code_hash, transcript_hash, verify_proof,
};
use farm_cli::client::{Scope, SessionConfig, run_session};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, accept_async};

type Ws = WebSocketStream<TcpStream>;

const SESSION_ID_HEX: &str = "00112233445566778899aabbccddeeff";
const CODE: &str = "ABCD-EFGH-IJKL-MNOP";

async fn send_control(ws: &mut Ws, message: &WanControl) {
    let text = String::from_utf8(encode_wan_control(message).unwrap()).unwrap();
    ws.send(Message::Text(text)).await.unwrap();
}

async fn recv_control(ws: &mut Ws) -> WanControl {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for control")
            .expect("socket closed while waiting for control")
            .expect("websocket error while waiting for control");
        match message {
            Message::Text(text) => {
                return decode_wan_control(text.as_bytes()).expect("valid WAN control");
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected message while waiting for control: {other:?}"),
        }
    }
}

struct MockRelay {
    addr: SocketAddr,
    device_id: String,
    canonical_code: String,
    code_hash: [u8; 32],
    task: tokio::task::JoinHandle<()>,
}

/// Serves one client: claim, handshake, a few frames, then the tap (control
/// scope only) and a `SessionEnd`.
async fn start_mock_relay(permissions: u8, expect_tap: bool) -> MockRelay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let device_key = DeviceKeypair::from_secret_bytes([7u8; 32]);
    let device_id = device_key.device_id();
    let device_public_key = device_key.public_key();
    let canonical_code = canonicalize_pairing_code(CODE).unwrap();
    let code_hash = pairing_code_hash(&device_id, &canonical_code).unwrap();
    let session_id = decode_hex_exact::<16>(SESSION_ID_HEX).unwrap();

    let task_device_id = device_id.clone();
    let task_code = canonical_code.clone();
    let task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();

        match recv_control(&mut ws).await {
            WanControl::Claim {
                device_id: claimed_id,
                code_hash: claimed_hash,
            } => {
                assert_eq!(claimed_id, task_device_id);
                assert_eq!(claimed_hash, hex_encode(&code_hash));
            }
            other => panic!("expected Claim, got {other:?}"),
        }
        send_control(
            &mut ws,
            &WanControl::ClaimAccepted {
                session_id: SESSION_ID_HEX.to_string(),
                device_id: task_device_id.clone(),
                permissions,
                device_public_key: hex_encode(&device_public_key),
            },
        )
        .await;

        let (browser_public_key, browser_nonce) = match recv_control(&mut ws).await {
            WanControl::BrowserHello {
                session_id,
                ephemeral_public_key,
                nonce,
            } => {
                assert_eq!(session_id, SESSION_ID_HEX);
                (
                    decode_hex_exact::<65>(&ephemeral_public_key).unwrap(),
                    decode_hex_exact::<32>(&nonce).unwrap(),
                )
            }
            other => panic!("expected BrowserHello, got {other:?}"),
        };

        let agent_ephemeral = EphemeralSecret::generate();
        let agent_public_key = agent_ephemeral.public_key_bytes();
        let agent_nonce = [0xC0u8; 32];
        let transcript = HandshakeTranscript {
            version: WAN_PROTOCOL_VERSION,
            session_id,
            device_id: task_device_id.clone(),
            permissions,
            device_public_key,
            browser_public_key,
            agent_public_key,
            browser_nonce,
            agent_nonce,
        };
        let shared = agent_ephemeral.shared_secret(&browser_public_key).unwrap();
        let keys = derive_session_keys(&shared, &task_code, &transcript).unwrap();
        let hash = transcript_hash(&transcript);
        send_control(
            &mut ws,
            &WanControl::AgentHello {
                session_id: SESSION_ID_HEX.to_string(),
                ephemeral_public_key: hex_encode(&agent_public_key),
                nonce: hex_encode(&agent_nonce),
                proof: hex_encode(&agent_proof(&keys.auth, &hash)),
            },
        )
        .await;

        match recv_control(&mut ws).await {
            WanControl::BrowserFinish { session_id, proof } => {
                assert_eq!(session_id, SESSION_ID_HEX);
                let proof = decode_hex_exact::<32>(&proof).unwrap();
                assert!(verify_proof(&browser_proof(&keys.auth, &hash), &proof));
            }
            other => panic!("expected BrowserFinish, got {other:?}"),
        }

        let mut channel = EncryptedChannel::new_agent(&keys);
        let frames = [
            Frame::StreamInfo(StreamInfo {
                device_id: task_device_id.clone(),
                session_id: SESSION_ID_HEX.to_string(),
                screen_width: 1080,
                screen_height: 2400,
                codec: None,
            }),
            Frame::device_log("hello from mock"),
            Frame::telemetry(task_device_id.clone(), Some(0.5), Some(25.0), Some(30)),
            Frame::video(vec![0x65, 0x88, 0x84], 0, true),
            Frame::video(vec![0x41, 0x9a], 33_333, false),
        ];
        for frame in frames {
            let envelope = channel.seal(&frame.encode()).unwrap();
            ws.send(Message::Binary(envelope)).await.unwrap();
        }

        if expect_tap {
            let message = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("timed out waiting for the tap")
                .expect("socket closed before the tap")
                .expect("websocket error before the tap");
            match message {
                Message::Binary(bytes) => {
                    match Frame::decode(&channel.open(&bytes).unwrap()).unwrap() {
                        Frame::InputEvent(event) => {
                            assert_eq!(event.kind, InputKind::Tap);
                            assert!((event.x - 0.25).abs() < 1e-6, "x was {}", event.x);
                            assert!((event.y - 0.75).abs() < 1e-6, "y was {}", event.y);
                        }
                        other => panic!("expected a tap input frame, got {other:?}"),
                    }
                }
                other => panic!("expected the tap envelope, got {other:?}"),
            }
        } else {
            let unexpected = tokio::time::timeout(Duration::from_millis(700), ws.next()).await;
            assert!(
                unexpected.is_err(),
                "view scope must not send a tap envelope"
            );
        }

        send_control(
            &mut ws,
            &WanControl::SessionEnd {
                session_id: SESSION_ID_HEX.to_string(),
                reason: "mock done".to_string(),
            },
        )
        .await;
    });

    MockRelay {
        addr,
        device_id,
        canonical_code,
        code_hash,
        task,
    }
}

fn config(
    relay: &MockRelay,
    seconds: u64,
    tap: Option<(f32, f32)>,
    dump: Option<PathBuf>,
) -> SessionConfig {
    SessionConfig {
        relay_url: format!("ws://{}", relay.addr),
        device_id: relay.device_id.clone(),
        canonical_code: relay.canonical_code.clone(),
        code_hash: relay.code_hash,
        seconds,
        tap,
        dump_h264: dump,
    }
}

fn temp_dump_path() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("farm-cli-dump-{}-{nanos}.h264", std::process::id()))
}

async fn join(task: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("mock relay did not finish")
        .expect("mock relay panicked");
}

#[tokio::test]
async fn control_session_streams_frames_dumps_video_and_taps() {
    let relay = start_mock_relay(SCOPE_CONTROL, true).await;
    let dump = temp_dump_path();
    let summary = run_session(config(&relay, 10, Some((0.25, 0.75)), Some(dump.clone()))).await;
    join(relay.task).await;

    assert_eq!(summary.exit_code, 0, "{summary:?}");
    assert_eq!(summary.reason, "session ended: mock done");
    assert_eq!(summary.scope, Scope::Control);
    assert_eq!(summary.stats.video_nals, 2);
    assert_eq!(summary.stats.logs, 1);
    assert_eq!(summary.stats.telemetry, 1);
    assert_eq!(summary.stats.stream, Some((1080, 2400)));
    assert!(
        summary.line().starts_with("[session ended: mock done] video_nals=2 logs=1 telemetry=1 stream=1080x2400 scope=control"),
        "{}",
        summary.line()
    );

    let dumped = std::fs::read(&dump).unwrap();
    assert_eq!(
        dumped,
        vec![
            0, 0, 0, 1, 0x65, 0x88, 0x84, // keyframe NAL
            0, 0, 0, 1, 0x41, 0x9a, // delta NAL
        ]
    );
    let _ = std::fs::remove_file(&dump);
}

#[tokio::test]
async fn view_session_skips_the_tap() {
    let relay = start_mock_relay(SCOPE_VIEW, false).await;
    let summary = run_session(config(&relay, 10, Some((0.5, 0.5)), None)).await;
    join(relay.task).await;

    assert_eq!(summary.exit_code, 0, "{summary:?}");
    assert_eq!(summary.scope, Scope::View);
    assert_eq!(summary.stats.video_nals, 2);
    assert!(summary.line().ends_with("scope=view"), "{}", summary.line());
}
