//! Run with cargo p2p-lab. Each scenario gets a fresh process so the DHT
//! singleton and network settings never leak into other tests.
use super::*;
use crate::decode::{FrameSnapshotSlot, VideoCodec, VideoDecoder};
use device_farm_p2p::stun::{decode_binding_request, encode_binding_response};
use device_farm_protocol::{DeviceInfo, DeviceStatus, InputKind, Platform};
use farm_server::{
    remote_share::{RemoteShareStatus as Share, StartRemoteShareRequest},
    state::{DeviceEntry, Hub, ServerCmd},
};
use serde_json::{Value, json};
use tokio::{
    net::UdpSocket,
    time::{sleep, timeout},
};

const ID: &str = "lab";
const TEST: &str = "relay::tests::p2p_lab::local_networks";
const PROFILES: &[&str] = &[
    "direct",
    "late-accept",
    "loss",
    "remapped",
    "stun-down",
    "view",
    "reject",
    "cancel",
    "blocked",
    "approval-expired",
    "offline-before-request",
    "offline-pending",
    "offline-connecting",
    "disconnect",
    "relay-fallback",
    "relay-blocked",
];

#[tokio::test]
#[ignore = "isolated network scenarios with real timeouts, run cargo p2p-lab"]
async fn local_networks() {
    if let Ok(profile) = std::env::var("OD_LAB_CHILD") {
        assert!(PROFILES.contains(&profile.as_str()));
        let metrics = timeout(Duration::from_secs(135), session(&profile))
            .await
            .expect("lab session deadline");
        println!("LAB {metrics}");
        return;
    }

    let net = mainline::Testnet::builder(4).build().unwrap();
    let mut jobs = tokio::task::JoinSet::new();
    for &profile in PROFILES {
        if profile == "approval-expired" && std::env::var("OD_LAB_WAIT_GUEST").as_deref() != Ok("1")
        {
            continue;
        }
        jobs.spawn(scenario(profile, net.bootstrap.join(",")));
    }
    let expected = jobs.len();
    let mut rows = Vec::new();
    while let Some(result) = jobs.join_next().await {
        if let Ok(row) = result {
            eprintln!("PASS {row}");
            rows.push(row);
        }
    }
    rows.sort_by_key(|row| row["profile"].to_string());
    let report = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/p2p-lab.json");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    std::fs::write(
        report,
        serde_json::to_vec_pretty(&json!({
            "network": "loopback simulation", "expected": expected, "passed": rows
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(rows.len(), expected, "one or more P2P lab scenarios failed");
}

async fn socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").await.unwrap()
}

// STUN returns the two external ports. A packet sent to port B by peer A
// reaches B from port A only once B has also sent outbound traffic.
// No raw endpoint is advertised, so traffic cannot bypass loss or filtering.
async fn scenario(profile: &'static str, bootstrap: String) -> Value {
    let stun = socket().await;
    let ports = [Arc::new(socket().await), Arc::new(socket().await)];
    // In the remapped case the guest has a different source port when
    // contacting the peer than when contacting the STUN service.
    let stale = socket().await;
    let child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", TEST, "--nocapture"])
        .env("OD_LAB_CHILD", profile)
        .env("LDF_DHT_BOOTSTRAP", bootstrap)
        .env("LDF_STUN_SERVERS", stun.local_addr().unwrap().to_string())
        .env("LDF_P2P_ALLOW_LOOPBACK", "1")
        .env("LDF_P2P_STUN_ONLY", "1")
        .env("LDF_P2P", "1")
        .env("LDF_UPNP", "0")
        .kill_on_drop(true)
        .output();
    tokio::pin!(child);
    let mut peers = Vec::new();
    let mut opened = [false; 2];
    let mut blocked = matches!(
        profile,
        "blocked" | "cancel" | "relay-blocked" | "offline-connecting"
    );
    let mut forwarded_probes = 0;
    let (mut bindings, mut dropped, mut probes, mut quic) = (0, 0, 0, 0);
    let mut req = [0; 64];
    let mut left = vec![0; 65536];
    let mut right = vec![0; 65536];
    let output = loop {
        let (dst, src, packet) = tokio::select! {
            output = &mut child => break output.unwrap(),
            r = stun.recv_from(&mut req) => {
                let (n, src) = r.unwrap();
                if &req[..n] == b"cut" {
                    blocked = true;
                    continue;
                }
                let Some(tx) = decode_binding_request(&req[..n]) else { continue };
                bindings += 1;
                if !peers.contains(&src) {
                    peers.push(src);
                }
                let i = peers.iter().position(|p| *p == src).unwrap();
                if profile == "stun-down" { continue; }
                let port = if profile == "remapped" && i == 1 { &stale } else { &ports[i] };
                let reply = encode_binding_response(&tx, port.local_addr().unwrap());
                stun.send_to(&reply, src).await.unwrap();
                continue;
            }
            r = ports[0].recv_from(&mut left) => {
                let (n, src) = r.unwrap();
                (0, src, &left[..n])
            }
            r = ports[1].recv_from(&mut right) => {
                let (n, src) = r.unwrap();
                (1, src, &right[..n])
            }
        };
        let from = 1 - dst;
        if peers.get(from) != Some(&src) {
            continue;
        }
        opened[from] = true;
        let punch = packet.starts_with(b"ODP1");
        if punch {
            probes += 1;
        } else {
            quic += 1;
        }
        let permissive_host = profile == "remapped" && dst == 0;
        if blocked || (!opened[dst] && !permissive_host) {
            dropped += 1;
            continue;
        }
        if punch {
            forwarded_probes += 1;
        }
        if profile == "loss"
            && (if punch {
                forwarded_probes == 1
            } else {
                quic == 1
            })
        {
            dropped += 1;
            continue;
        }
        let addr = peers[dst];
        if profile == "loss" {
            let port = ports[from].clone();
            let data = packet.to_vec();
            tokio::spawn(async move {
                sleep(Duration::from_millis(35)).await;
                port.send_to(&data, addr).await.unwrap();
            });
        } else {
            ports[from].send_to(packet, addr).await.unwrap();
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{profile}: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        peers.len(),
        if profile == "stun-down" { 1 } else { 2 },
        "{profile}: STUN peers"
    );
    if profile == "direct" {
        assert!(
            forwarded_probes < 32,
            "unexpected punch traffic, check ACK echo"
        );
    }
    if profile == "late-accept" {
        assert!(bindings >= 3, "mapping was not refreshed");
    }
    if profile.starts_with("offline-") {
        assert_eq!(quic, 0);
        assert!(probes > 0);
        if profile == "offline-connecting" {
            assert!(opened.iter().all(|v| *v), "host never started punching");
        }
    } else if matches!(
        profile,
        "blocked" | "reject" | "cancel" | "approval-expired" | "stun-down" | "relay-blocked"
    ) {
        assert_eq!(quic, 0);
        if matches!(profile, "blocked" | "relay-blocked") {
            assert!(opened.iter().all(|v| *v) && dropped > 0);
        }
    } else {
        assert!(probes > 0 && quic > 0, "{profile}: bypassed the simulator");
    }
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("LAB "))
        .expect("session metrics");
    let mut row: Value = serde_json::from_str(line).unwrap();
    row["udp"] = json!({"stun":bindings, "punch":probes, "quic":quic, "dropped":dropped});
    row
}

fn device(tx: mpsc::Sender<ServerCmd>) -> DeviceEntry {
    DeviceEntry::with_control(
        DeviceInfo {
            id: ID.into(),
            name: "Lab phone".into(),
            serial: ID.into(),
            platform: Platform::EmulatorIos,
            status: DeviceStatus::Idle,
            screen_width: 160,
            screen_height: 90,
            model: None,
            os_version: None,
            density_dpi: None,
            battery_level: None,
            temperature_celsius: None,
            connected_at: 0,
            last_seen: 0,
        },
        tx,
    )
}

// A separate host process owns its DHT node, UDP socket and timers. Let it
// disappear without calling stop(), leaving only stale records on the DHT.
async fn disconnected_host(profile: &str) -> Value {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut host = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", TEST, "--nocapture"])
        .env("OD_LAB_HOST", "1")
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(host.stdout.take().unwrap()).lines();
    let target = loop {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("missing host offer");
        if let Some(code) = line.strip_prefix("OFFER ") {
            break RelayTarget::from_short_code(SERVERLESS_P2P_URL, code).unwrap();
        }
    };
    if profile == "offline-before-request" {
        assert!(host.wait().await.unwrap().success());
    }
    let (events_tx, mut events) = mpsc::channel(EVENT_QUEUE);
    let (_input, input_rx) = mpsc::channel(8);
    let start = Instant::now();
    let guest = tokio::spawn(run(
        target,
        events_tx,
        input_rx,
        RelayStats::default(),
        MediaMetrics::default(),
    ));
    assert!(host.wait().await.unwrap().success());
    assert!(
        !guest.is_finished(),
        "guest terminated while host was still online"
    );
    let offline = Instant::now();
    let mut handshaking = false;
    let limit = if profile == "offline-before-request" {
        32
    } else {
        20
    };
    timeout(Duration::from_secs(limit), async {
        loop {
            match events.recv().await.expect("guest stopped without an error") {
                RelayEvent::Status(RelayStatus::Handshaking) => handshaking = true,
                RelayEvent::Status(RelayStatus::Ended(reason)) => {
                    assert!(
                        handshaking && reason.contains("Lost contact with the host"),
                        "{reason}"
                    );
                    break;
                }
                RelayEvent::Frame(_) | RelayEvent::Status(RelayStatus::Active(_)) => {
                    panic!("unexpected stream")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("guest did not detect silent host");
    guest.await.unwrap();
    json!({"profile":profile, "offline_to_end_ms":offline.elapsed().as_millis(), "request_to_end_ms":start.elapsed().as_millis()})
}

async fn session(profile: &str) -> Value {
    if profile.starts_with("offline-") && std::env::var_os("OD_LAB_HOST").is_none() {
        return disconnected_host(profile).await;
    }
    let hub = Arc::new(Hub::new());
    let (tx, mut commands) = mpsc::channel(64);
    let entry = device(tx);
    let video = entry.video.clone();
    hub.register_device(entry);
    let shares = hub.remote_shares();
    let relay = profile.starts_with("relay-");
    let relay_only = profile == "relay-blocked";
    let url = if relay {
        format!("ws://{}", start_test_relay().await)
    } else {
        SERVERLESS_P2P_URL.to_owned()
    };
    let view = profile == "view";
    let mut row = json!({"profile":profile});
    let start = Instant::now();
    let offer = shares
        .start(
            hub.clone(),
            ID.into(),
            StartRemoteShareRequest {
                relay_url: url.clone(),
                enrollment_token: "test-enrollment-token".into(),
                scope: if view { "view" } else { "control" }.into(),
                ttl_secs: 120,
                require_approval: true,
            },
        )
        .await;
    if profile == "stun-down" {
        assert!(offer.unwrap_err().contains("could not discover"));
        row["discovery_error_ms"] = json!(start.elapsed().as_millis());
        return row;
    }
    let offer = offer.expect("publish code");
    let Share::Waiting { code, .. } = offer else {
        panic!("no pairing code")
    };
    row["offer_ms"] = json!(start.elapsed().as_millis());
    if profile.starts_with("offline-") {
        // Private pipe to the test guest. Never copy the offer to the report.
        println!("OFFER {code}");
        if profile != "offline-before-request" {
            wait_for(Duration::from_secs(20), "incoming request", || {
                matches!(shares.status(ID), Share::PendingApproval { .. })
            })
            .await;
            // Allow several heartbeats to propagate before going offline.
            sleep(Duration::from_secs(10)).await;
            if profile == "offline-connecting" {
                shares.decide(ID, true).unwrap();
                sleep(Duration::from_secs(1)).await;
                assert_eq!(shares.status(ID), Share::ConnectingPeer);
            }
        }
        return row;
    }
    let target = RelayTarget::from_short_code(&url, &code).unwrap();
    let (events_tx, mut events) = mpsc::channel(EVENT_QUEUE);
    let (input, input_rx) = mpsc::channel(8);
    let stats = RelayStats::default();
    let request = Instant::now();
    let guest = tokio::spawn(run(
        target,
        events_tx,
        input_rx,
        stats.clone(),
        MediaMetrics::default(),
    ));
    wait_for(Duration::from_secs(15), "incoming request", || {
        assert!(!guest.is_finished(), "guest exited before approval");
        matches!(shares.status(ID), Share::PendingApproval { .. })
    })
    .await;
    row["request_ms"] = json!(request.elapsed().as_millis());
    if profile == "late-accept" {
        sleep(Duration::from_secs(15)).await;
    } else if relay {
        // A completed E2EE handshake alone must not activate control.
        sleep(Duration::from_millis(100)).await;
        input.send(Frame::tap(0.1, 0.1)).await.unwrap();
        wait_for(
            Duration::from_secs(1),
            "input blocked before approval",
            || stats.dropped_input() == 1,
        )
        .await;
    }
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(
            event,
            RelayEvent::Frame(_)
                | RelayEvent::Status(RelayStatus::Active(_) | RelayStatus::Ended(_))
        ));
    }
    assert!(commands.try_recv().is_err());
    let accept = Instant::now();
    if profile != "approval-expired" {
        shares.decide(ID, profile != "reject").unwrap();
        assert!(shares.decide(ID, true).is_err(), "second Accept succeeded");
        if profile != "reject" {
            assert_eq!(shares.status(ID), Share::ConnectingPeer);
        }
    }
    let expected_notice = match profile {
        "approval-expired" => {
            wait_for(SERVERLESS_APPROVAL_TIMEOUT + Duration::from_secs(3), "approval expiry", || {
                matches!(shares.status(ID), Share::Error { ref message } if message.contains("no response from host"))
            }).await;
            assert!(shares.decide(ID, true).is_err());
            Some("host did not respond in time")
        }
        "reject" => {
            assert_eq!(shares.status(ID), Share::Idle);
            Some("host declined")
        }
        "cancel" => {
            sleep(Duration::from_millis(250)).await;
            assert!(shares.stop(ID));
            assert_eq!(shares.status(ID), Share::Idle);
            Some("host cancelled")
        }
        "blocked" => {
            wait_for(Duration::from_secs(16), "host UDP timeout", || {
                matches!(shares.status(ID), Share::Error { .. })
            })
            .await;
            let Share::Error { message } = shares.status(ID) else {
                unreachable!()
            };
            assert!(message.contains("UDP hole-punching timed out") && message.contains("WARP"));
            assert!(accept.elapsed() >= SERVERLESS_PUNCH_TIMEOUT);
            row["udp_timeout_ms"] = json!(accept.elapsed().as_millis());
            Some("UDP hole-punching timed out on the host")
        }
        _ => None,
    };
    if let Some(expected) = expected_notice {
        let host_end = Instant::now();
        let event = timeout(Duration::from_secs(8), events.recv())
            .await
            .expect("host notice did not reach the guest within 8 seconds");
        let Some(RelayEvent::Status(RelayStatus::Ended(reason))) = event else {
            panic!("expected guest to end before streaming")
        };
        assert!(reason.contains(expected), "{reason}");
        row["guest_notice_ms"] = json!(host_end.elapsed().as_millis());
        row["guest_end_ms"] = json!(accept.elapsed().as_millis());
        assert!(commands.try_recv().is_err());
        guest.await.unwrap();
        return row;
    }

    let mut active = false;
    let mut direct = false;
    let mut info = false;
    while !(active && (direct || relay_only) && info) {
        match events.recv().await.expect("guest closed") {
            RelayEvent::Status(RelayStatus::Active(scope)) => {
                assert_eq!(scope.allows_input(), !view);
                active = true;
            }
            RelayEvent::Transport(RelayTransport::DirectP2p) => direct = true,
            RelayEvent::Frame(Frame::StreamInfo(meta)) => {
                assert_eq!((meta.screen_width, meta.screen_height), (160, 90));
                info = true;
            }
            RelayEvent::Status(RelayStatus::Ended(reason)) => panic!("{reason}"),
            _ => {}
        }
    }
    if relay_only {
        // Wait beyond the three-second opportunistic upgrade window.
        sleep(Duration::from_secs(4)).await;
        assert!(matches!(shares.status(ID), Share::Active {transport,..} if transport=="relay"));
    } else {
        wait_for(
            Duration::from_secs(2),
            "host QUIC",
            || matches!(shares.status(ID), Share::Active {transport,..} if transport=="p2p"),
        )
        .await;
        row["accept_to_quic_ms"] = json!(accept.elapsed().as_millis());
    }

    for pass in 0..=usize::from(profile == "relay-fallback") {
        if pass == 1 {
            let cut = Instant::now();
            cut_udp().await;
            loop {
                match events.recv().await.unwrap() {
                    RelayEvent::Transport(RelayTransport::Relay) => break,
                    RelayEvent::Status(RelayStatus::Ended(reason)) => panic!("{reason}"),
                    _ => {}
                }
            }
            wait_for(
                Duration::from_secs(3),
                "host relay fallback",
                || matches!(shares.status(ID), Share::Active {transport,..} if transport=="relay"),
            )
            .await;
            row["fallback_ms"] = json!(cut.elapsed().as_millis());
        }
        let mut result = json!({});
        let snapshot = FrameSnapshotSlot::new();
        let mut decoder = VideoDecoder::new(
            rune::NativeSurface::new(),
            VideoCodec::H264,
            snapshot.clone(),
        )
        .unwrap();
        let stream = include_bytes!("../tests/fixtures/sample.h264");
        for (i, unit) in openh264::nal_units(stream).enumerate() {
            let nal = &unit[3..];
            video.lock().unwrap().publish(Frame::video(
                nal.to_vec(),
                i as u64 * 100_000,
                nal[0] & 31 == 5,
            ));
            loop {
                match events.recv().await.expect("guest closed during video") {
                    RelayEvent::Frame(Frame::VideoNal(received)) => {
                        assert_eq!(received.data, nal);
                        decoder.push_nal(&received.data, received.pts_us);
                        assert_eq!(decoder.take_error(), None);
                        if decoder.decoded_frames() > 0
                            && pass == 0
                            && !relay_only
                            && row.get("accept_to_frame_ms").is_none()
                        {
                            row["accept_to_frame_ms"] = json!(accept.elapsed().as_millis());
                        }
                        break;
                    }
                    RelayEvent::Status(RelayStatus::Ended(reason)) => panic!("{reason}"),
                    _ => {}
                }
            }
        }
        let (w, h, rgba) = snapshot.snapshot_rgba(None).expect("decoded image");
        assert_eq!((w, h), (160, 90));
        assert!(rgba.len() == 160 * 90 * 4 && decoder.decoded_frames() > 0);
        result["frames"] = json!(decoder.decoded_frames());
        let tap = Instant::now();
        input.send(Frame::tap(0.25, 0.75)).await.unwrap();
        if view {
            wait_for(Duration::from_secs(1), "view permission", || {
                stats.dropped_input() == 1
            })
            .await;
            while let Ok(command) = commands.try_recv() {
                assert!(!matches!(command, ServerCmd::Raw(Frame::InputEvent(_))));
            }
            result["tap_blocked"] = json!(true);
        } else {
            loop {
                if let ServerCmd::Raw(Frame::InputEvent(ev)) = commands.recv().await.unwrap() {
                    assert_eq!(ev.kind, InputKind::Tap);
                    break;
                }
            }
            result["tap_us"] = json!(tap.elapsed().as_micros());
        }
        row[if pass == 0 && !relay_only {
            "direct"
        } else {
            "relay"
        }] = result;
    }
    let end = Instant::now();
    if profile == "disconnect" {
        cut_udp().await;
    } else {
        assert!(shares.stop(ID));
    }
    loop {
        if matches!(
            events.recv().await.unwrap(),
            RelayEvent::Status(RelayStatus::Ended(_))
        ) {
            break;
        }
    }
    wait_for(Duration::from_secs(3), "host teardown", || {
        shares.status(ID) == Share::Idle
    })
    .await;
    row["end_ms"] = json!(end.elapsed().as_millis());
    guest.await.unwrap();
    row
}

async fn cut_udp() {
    let stun: SocketAddr = std::env::var("LDF_STUN_SERVERS").unwrap().parse().unwrap();
    assert!(stun.ip().is_loopback());
    socket().await.send_to(b"cut", stun).await.unwrap();
}
