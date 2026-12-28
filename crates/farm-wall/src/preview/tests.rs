//! Tests for the preview/control hub and its connection state machine.

use super::*;

use device_farm_protocol::{StreamInfo, frame::VideoNal};
use std::net::TcpListener;

/// One second of 160x90 HEVC, the same fixture the decoder tests use.
const HEVC_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/sample.h265");

/// Groups Annex-B NALs into access units at picture (VCL) NALs; the
/// fixture has one slice per picture.
fn hevc_access_units(buf: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let start = if i > 0 && buf[i - 1] == 0 { i - 1 } else { i };
            starts.push((start, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::new();
    let mut current = Vec::new();
    for (index, &(_, payload)) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map_or(buf.len(), |&(next, _)| next);
        let nal = &buf[payload..end];
        current.extend_from_slice(&[0, 0, 0, 1]);
        current.extend_from_slice(nal);
        if let Some(byte) = nal.first()
            && ((byte >> 1) & 0x3F) < 32
        {
            units.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        units.push(current);
    }
    units
}

#[test]
fn urls_follow_the_base_scheme() {
    assert_eq!(
        preview_url("http://127.0.0.1:8080/", "pixel-8"),
        "ws://127.0.0.1:8080/ws/preview?device_id=pixel-8&logs=0"
    );
    assert_eq!(
        preview_url("https://farm.example", "a b/c"),
        "wss://farm.example/ws/preview?device_id=a%20b%2Fc&logs=0"
    );
    assert_eq!(
        stream_url("http://127.0.0.1:8080/", "pixel-8"),
        "ws://127.0.0.1:8080/ws/stream?device_id=pixel-8"
    );
    assert_eq!(
        stream_url("https://farm.example", "a b/c"),
        "wss://farm.example/ws/stream?device_id=a%20b%2Fc"
    );
}

#[test]
fn relay_statuses_map_to_tile_phases() {
    assert_eq!(
        relay_status(RelayStatus::Connecting),
        (
            RelayPhase::Connecting,
            PreviewStatus::Connecting(None),
            None
        )
    );
    assert_eq!(
        relay_status(RelayStatus::Claimed(RelayScope::View)),
        (
            RelayPhase::Claimed,
            PreviewStatus::Connecting(None),
            Some(ControlState::Off)
        )
    );
    assert_eq!(
        relay_status(RelayStatus::Handshaking),
        (
            RelayPhase::Handshaking,
            PreviewStatus::Connecting(None),
            None
        )
    );
    assert_eq!(
        relay_status(RelayStatus::Active(RelayScope::Control)),
        (
            RelayPhase::Active,
            PreviewStatus::Waiting,
            Some(ControlState::Active)
        )
    );
    assert_eq!(
        relay_status(RelayStatus::Ended("code used".into())),
        (
            RelayPhase::Ended("code used".into()),
            PreviewStatus::Ended("code used".into()),
            Some(ControlState::Off)
        )
    );
}

#[test]
fn only_a_control_relay_gets_the_input_ui() {
    // Claimed: control shows "connecting", view stays read-only.
    assert_eq!(
        relay_status(RelayStatus::Claimed(RelayScope::Control)).2,
        Some(ControlState::Connecting)
    );
    assert_eq!(
        relay_status(RelayStatus::Claimed(RelayScope::View)).2,
        Some(ControlState::Off)
    );
    // Active: only control switches the tile into input mode.
    assert_eq!(
        relay_status(RelayStatus::Active(RelayScope::Control)).2,
        Some(ControlState::Active)
    );
    assert_eq!(
        relay_status(RelayStatus::Active(RelayScope::View)).2,
        Some(ControlState::Off)
    );
    assert!(ControlState::Active.is_on());
    assert!(!ControlState::Off.is_on());
}

#[test]
fn relay_tiles_survive_syncs_until_disconnected() {
    let hub = PreviewHub::default();
    hub.start();
    let target = |device_id: &str| RelayTarget {
        relay_url: "ws://127.0.0.1:1".into(),
        device_id: device_id.into(),
        code: "AAAABBBBCCCCDDDD".into(),
    };
    let first = target("abcdefghijklmnop");
    let second = target("qrstuvwxyz234567");
    assert!(hub.start_relay(first.clone()), "first pairing starts");
    assert!(
        !hub.start_relay(first),
        "a second session for the same device is rejected"
    );
    assert!(hub.start_relay(second), "another device pairs alongside it");

    // An empty LAN list must not tear any relay tile down.
    hub.sync(&[]);
    let (states, removed) = hub.take_updates().expect("dirty");
    assert!(
        states.contains_key("abcdefghijklmnop") && states.contains_key("qrstuvwxyz234567"),
        "every relay tile survives a device-list sync"
    );
    assert!(removed.is_empty());

    assert!(hub.stop_relay("abcdefghijklmnop"), "disconnect stops one");
    assert!(!hub.stop_relay("abcdefghijklmnop"), "already gone");
    let (states, removed) = hub.take_updates().expect("dirty");
    assert!(!states.contains_key("abcdefghijklmnop"));
    assert!(removed.contains(&"abcdefghijklmnop".to_string()));
    assert!(
        !removed.contains(&"qrstuvwxyz234567".to_string()),
        "the other session keeps running"
    );
}

#[test]
fn frames_update_the_preview_state() {
    let mut state = PreviewState::default();
    let info = || StreamInfo {
        device_id: "d1".into(),
        session_id: "preview".into(),
        screen_width: 720,
        screen_height: 1280,
        codec: None,
    };
    apply(&mut state, Frame::StreamInfo(info()));
    assert_eq!(state.screen, Some((720, 1280)));
    assert_eq!(state.status, PreviewStatus::Waiting);

    apply(
        &mut state,
        Frame::VideoNal(VideoNal {
            data: vec![0x65],
            pts_us: 0,
            is_keyframe: true,
        }),
    );
    apply(
        &mut state,
        Frame::VideoNal(VideoNal {
            data: vec![0x41],
            pts_us: 33_000,
            is_keyframe: false,
        }),
    );
    assert_eq!(state.frames, 2);
    assert_eq!(state.status, PreviewStatus::Live);

    // A new stream (reconnect) restarts the frame count.
    apply(&mut state, Frame::StreamInfo(info()));
    assert_eq!(state.frames, 0);
    assert_eq!(state.status, PreviewStatus::Waiting);
}

#[test]
fn dev_setting_results_update_the_tile() {
    let mut state = PreviewState::default();
    state.dev.requested = Some(3);
    apply(
        &mut state,
        Frame::control(ControlMsg::DevSettingResult {
            request_id: 3,
            ok: true,
            message: "QA preset: 5 settings applied".to_string(),
            values: vec![
                DevSettingValue {
                    key: "show_touches".to_string(),
                    value: Some("1".to_string()),
                },
                DevSettingValue {
                    key: "adb_enabled".to_string(),
                    value: None,
                },
            ],
        }),
    );
    assert_eq!(state.dev.ok, Some(true));
    assert_eq!(
        state.dev.message.as_deref(),
        Some("QA preset: 5 settings applied")
    );
    assert_eq!(
        state.dev.values.get("show_touches"),
        Some(&Some("1".to_string()))
    );
    assert_eq!(state.dev.values.get("adb_enabled"), Some(&None));

    // An answer for a request the state no longer holds is ignored.
    apply(
        &mut state,
        Frame::control(ControlMsg::DevSettingResult {
            request_id: 2,
            ok: true,
            message: "stale".to_string(),
            values: vec![],
        }),
    );
    assert_eq!(
        state.dev.message.as_deref(),
        Some("QA preset: 5 settings applied")
    );

    // A later result overwrites a value and can report failure.
    state.dev.requested = Some(4);
    apply(
        &mut state,
        Frame::control(ControlMsg::DevSettingResult {
            request_id: 4,
            ok: false,
            message: "display_density: adb exited with 1".to_string(),
            values: vec![DevSettingValue {
                key: "show_touches".to_string(),
                value: Some("0".to_string()),
            }],
        }),
    );
    assert_eq!(state.dev.ok, Some(false));
    assert_eq!(
        state.dev.values.get("show_touches"),
        Some(&Some("0".to_string()))
    );
}

#[test]
fn the_hub_streams_a_preview_from_a_server() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            let frames = [
                Frame::StreamInfo(StreamInfo {
                    device_id: "d1".into(),
                    session_id: "preview".into(),
                    screen_width: 720,
                    screen_height: 1280,
                    codec: None,
                }),
                Frame::VideoNal(VideoNal {
                    data: vec![0, 0, 0, 1, 0x65],
                    pts_us: 0,
                    is_keyframe: true,
                }),
                Frame::VideoNal(VideoNal {
                    data: vec![0, 0, 0, 1, 0x41],
                    pts_us: 33_000,
                    is_keyframe: false,
                }),
            ];
            for frame in frames {
                ws.send(Message::Binary(frame.encode()))
                    .await
                    .expect("send");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
    });

    let hub = PreviewHub::default();
    hub.start();
    hub.sync(&[("d1".to_string(), format!("http://{addr}"))]);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut live = None;
    while Instant::now() < deadline {
        if let Some((states, _)) = hub.take_updates()
            && let Some(tile) = states.get("d1")
            && tile.state.frames == 2
        {
            live = Some(tile.state.clone());
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let state = live.expect("two video NALs arrive");
    assert_eq!(state.screen, Some((720, 1280)));
    assert_eq!(state.status, PreviewStatus::Live);
}

#[test]
fn an_hevc_announcement_switches_the_decode_thread() {
    if !VideoDecoder::supports(VideoCodec::Hevc) {
        return; // no hardware HEVC decode on this machine
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let units = hevc_access_units(HEVC_FIXTURE);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            // The codec is announced before any video NAL, as on the wire.
            ws.send(Message::Binary(
                Frame::StreamInfo(StreamInfo {
                    device_id: "d1".into(),
                    session_id: "preview".into(),
                    screen_width: 160,
                    screen_height: 90,
                    codec: Some("hevc".into()),
                })
                .encode(),
            ))
            .await
            .expect("send info");
            for (index, unit) in units.into_iter().enumerate() {
                ws.send(Message::Binary(
                    Frame::VideoNal(VideoNal {
                        data: unit,
                        pts_us: index as u64 * 100_000,
                        is_keyframe: index == 0,
                    })
                    .encode(),
                ))
                .await
                .expect("send nal");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
    });

    let hub = PreviewHub::default();
    hub.start();
    hub.sync(&[("d1".to_string(), format!("http://{addr}"))]);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut decoded = 0;
    while Instant::now() < deadline {
        if let Some((states, _)) = hub.take_updates()
            && let Some(tile) = states.get("d1")
        {
            decoded = decoded.max(tile.state.decoded);
            if decoded > 0 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        decoded > 0,
        "HEVC frames decode after the StreamInfo switch"
    );
}

#[test]
fn a_busy_control_request_falls_back_to_preview() {
    use std::sync::Mutex as StdMutex;
    use tokio_tungstenite::tungstenite::{
        handshake::server::{Request, Response},
        protocol::CloseFrame,
        protocol::frame::coding::CloseCode,
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let paths = Arc::new(StdMutex::new(Vec::new()));
    let seen = Arc::clone(&paths);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let path = Arc::new(StdMutex::new(String::new()));
                    let recorded = Arc::clone(&path);
                    let mut ws = tokio_tungstenite::accept_hdr_async(
                        stream,
                        move |req: &Request, resp: Response| {
                            *recorded.lock().expect("path lock") = req.uri().path().to_string();
                            Ok(resp)
                        },
                    )
                    .await
                    .expect("handshake");
                    let path = path.lock().expect("path lock").clone();
                    seen.lock().expect("paths lock").push(path.clone());
                    if path == "/ws/stream" {
                        // A busy device: the server closes with 1013.
                        ws.send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Again,
                            reason: "device busy".into(),
                        })))
                        .await
                        .expect("close");
                    } else {
                        ws.send(Message::Binary(
                            Frame::StreamInfo(StreamInfo {
                                device_id: "d1".into(),
                                session_id: "preview".into(),
                                screen_width: 720,
                                screen_height: 1280,
                                codec: None,
                            })
                            .encode(),
                        ))
                        .await
                        .expect("send");
                    }
                    // Keep the socket open until the client goes away.
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
    });

    let hub = PreviewHub::default();
    hub.start();
    hub.sync(&[("d1".to_string(), format!("http://{addr}"))]);

    // Wait for the first preview connection, then ask for control.
    let wait = |check: &dyn Fn(&TilePreview) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some((states, _)) = hub.take_updates()
                && states.get("d1").is_some_and(check)
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    assert!(
        wait(&|tile| tile.state.screen.is_some()),
        "preview stream arrives first"
    );
    assert!(hub.set_control("d1", true));
    // The busy stream is rejected and the tile goes back to preview.
    assert!(
        wait(&|tile| {
            matches!(tile.control(), ControlState::Rejected(_))
                && tile.state.status == PreviewStatus::Waiting
        }),
        "back on preview"
    );
    let paths = paths.lock().expect("paths lock").clone();
    assert!(
        paths.starts_with(&[
            "/ws/preview".to_string(),
            "/ws/stream".to_string(),
            "/ws/preview".to_string()
        ]),
        "{paths:?}"
    );
}

#[test]
fn transient_1013_session_ended_auto_reconnects_control() {
    use std::sync::{
        Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio_tungstenite::tungstenite::{
        handshake::server::{Request, Response},
        protocol::CloseFrame,
        protocol::frame::coding::CloseCode,
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let paths = Arc::new(StdMutex::new(Vec::new()));
    let seen = Arc::clone(&paths);
    let stream_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&stream_attempts);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let seen = Arc::clone(&seen);
                let attempts = Arc::clone(&attempts);
                tokio::spawn(async move {
                    let path = Arc::new(StdMutex::new(String::new()));
                    let recorded = Arc::clone(&path);
                    let mut ws = tokio_tungstenite::accept_hdr_async(
                        stream,
                        move |req: &Request, resp: Response| {
                            *recorded.lock().expect("path lock") = req.uri().path().to_string();
                            Ok(resp)
                        },
                    )
                    .await
                    .expect("handshake");
                    let path = path.lock().expect("path lock").clone();
                    seen.lock().expect("paths lock").push(path.clone());
                    if path == "/ws/stream" {
                        let n = attempts.fetch_add(1, Ordering::SeqCst);
                        ws.send(Message::Binary(
                            Frame::StreamInfo(StreamInfo {
                                device_id: "d1".into(),
                                session_id: format!("s-{n}"),
                                screen_width: 720,
                                screen_height: 1280,
                                codec: None,
                            })
                            .encode(),
                        ))
                        .await
                        .expect("send");
                        if n == 0 {
                            // Simulate a device agent reconnect closing the
                            // active session with 1013 "session ended".
                            ws.send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Again,
                                reason: "session ended".into(),
                            })))
                            .await
                            .expect("close");
                            return;
                        }
                    } else {
                        ws.send(Message::Binary(
                            Frame::StreamInfo(StreamInfo {
                                device_id: "d1".into(),
                                session_id: "preview".into(),
                                screen_width: 720,
                                screen_height: 1280,
                                codec: None,
                            })
                            .encode(),
                        ))
                        .await
                        .expect("send");
                    }
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
    });

    let hub = PreviewHub::default();
    hub.start();
    hub.sync(&[("d1".to_string(), format!("http://{addr}"))]);

    let wait = |check: &dyn Fn(&TilePreview) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if let Some((states, _)) = hub.take_updates()
                && states.get("d1").is_some_and(check)
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        false
    };
    assert!(wait(&|tile| tile.state.screen.is_some()));
    assert!(hub.set_control("d1", true));
    // Must automatically reconnect `/ws/stream` a second time and restore
    // Active control without downgrading to `/ws/preview`.
    assert!(
        wait(&|tile| {
            stream_attempts.load(Ordering::SeqCst) >= 2
                && *tile.control() == ControlState::Active
        }),
        "control must auto-reconnect after transient 1013 session ended"
    );
    let paths = paths.lock().expect("paths lock").clone();
    assert!(
        paths.starts_with(&[
            "/ws/preview".to_string(),
            "/ws/stream".to_string(),
            "/ws/stream".to_string(),
        ]),
        "must retry /ws/stream instead of falling back to /ws/preview: {paths:?}"
    );
}

/// A WS server that records every request URI and sends one StreamInfo.
fn spawn_recording_server(device_id: &'static str) -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("addr").port();
    let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&paths);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let path = Arc::new(std::sync::Mutex::new(String::new()));
                    let recorded = Arc::clone(&path);
                    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(
                        stream,
                        move |req: &Request, resp: Response| {
                            *recorded.lock().expect("path lock") = req.uri().to_string();
                            Ok(resp)
                        },
                    )
                    .await
                    else {
                        return;
                    };
                    seen.lock()
                        .expect("paths lock")
                        .push(path.lock().expect("path lock").clone());
                    let _ = ws
                        .send(Message::Binary(
                            Frame::StreamInfo(StreamInfo {
                                device_id: device_id.into(),
                                session_id: "preview".into(),
                                screen_width: 720,
                                screen_height: 1280,
                                codec: None,
                            })
                            .encode(),
                        ))
                        .await;
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
    });
    (port, paths)
}

#[test]
fn each_tile_connects_to_its_own_server() {
    let (port_a, paths_a) = spawn_recording_server("a");
    let (port_b, paths_b) = spawn_recording_server("b");

    let hub = PreviewHub::default();
    hub.start();
    hub.sync(&[
        ("a".to_string(), format!("http://127.0.0.1:{port_a}")),
        ("b".to_string(), format!("http://127.0.0.1:{port_b}")),
    ]);

    let wait_for = |paths: &Arc<std::sync::Mutex<Vec<String>>>, id: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if paths
                .lock()
                .expect("paths lock")
                .iter()
                .any(|path| path.contains(&format!("device_id={id}")))
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    assert!(
        wait_for(&paths_a, "a"),
        "server a opened device a's preview"
    );
    assert!(
        wait_for(&paths_b, "b"),
        "server b opened device b's preview"
    );
    let paths_a = paths_a.lock().expect("paths lock").clone();
    let paths_b = paths_b.lock().expect("paths lock").clone();
    assert!(
        !paths_a.iter().any(|path| path.contains("device_id=b")),
        "no cross-server previews: {paths_a:?}"
    );
    assert!(
        !paths_b.iter().any(|path| path.contains("device_id=a")),
        "no cross-server previews: {paths_b:?}"
    );
}

#[test]
fn capture_failure_is_visible_until_video_recovers() {
    let mut tile = TilePreview::default();
    tile.state.status = PreviewStatus::Waiting;
    apply(&mut tile.state, Frame::control(ControlMsg::PreparingDisplay));
    assert_eq!(tile.state.status, PreviewStatus::PreparingDisplay);
    apply(
        &mut tile.state,
        Frame::control(ControlMsg::CaptureUnavailable {
            message: "Call in progress".into(),
        }),
    );
    assert_eq!(
        tile.state.status,
        PreviewStatus::CaptureUnavailable("Call in progress".into())
    );
    assert!(live_once(&mut tile));
    assert_eq!(tile.state.status, PreviewStatus::Live);
}
