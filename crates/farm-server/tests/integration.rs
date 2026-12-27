//! End-to-end server tests: real WS device/viewer clients against a server
//! booted on an ephemeral port.
//!
//! Covers: register → `GET /api/devices` shows Idle, disconnect keeps the
//! device listed (last_seen refreshed), duplicate-register dedup, telemetry
//! registry updates, video fanout wiring, and the viewer session lifecycle.

use std::{
    io::{Read, Write},
    net::TcpStream,
    sync::Arc,
    time::Duration,
};

use axum::Router;
use device_farm_protocol::{
    Frame,
    frame::VideoNal,
    types::{
        ControlMsg, DevSettingAction, DevSettingValue, DeviceInfo, DeviceStatus, InputKind, Key,
        Platform, StreamInfo,
    },
};
use futures_util::{SinkExt, StreamExt};
use tokio::{net::TcpListener, time::sleep};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

use farm_server::{
    reaper::{self, ReaperConfig},
    recordings::RecordingStore,
    router,
    state::{Hub, ServerCmd},
};

type DeviceWs = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Boot the server on `127.0.0.1:0`; returns the port + hub for direct asserts.
async fn spawn_server() -> (u16, Arc<Hub>) {
    spawn_server_with(Arc::new(Hub::new())).await
}

async fn spawn_server_with(hub: Arc<Hub>) -> (u16, Arc<Hub>) {
    let app: Router = router(hub.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (port, hub)
}

/// Minimal blocking HTTP request (tests only): returns status, headers, body.
fn blocking_http_request(port: u16, method: &str, path: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write_stream(
        &mut stream,
        &format!("{method} {path} HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\n\r\n"),
    );
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let mut parts = raw.splitn(2, "\r\n\r\n");
    let headers = parts.next().unwrap_or("").to_ascii_lowercase();
    let body = parts.next().unwrap_or("").to_string();
    (status, headers, body)
}

fn blocking_http_full(port: u16, path: &str) -> (u16, String, String) {
    blocking_http_request(port, "GET", path)
}

fn blocking_http_response(port: u16, path: &str) -> (u16, String) {
    let (status, _, body) = blocking_http_full(port, path);
    (status, body)
}

fn blocking_http_get(port: u16, path: &str) -> String {
    blocking_http_response(port, path).1
}

/// Async wrapper: blocking probes must not block the single-threaded test
/// runtime, which also drives the axum server (otherwise it deadlocks).
async fn http_get(port: u16, path: &str) -> String {
    let path = path.to_string();
    tokio::task::spawn_blocking(move || blocking_http_get(port, &path))
        .await
        .expect("http probe task panicked")
}

async fn http_get_status(port: u16, path: &str) -> (u16, String) {
    let path = path.to_string();
    tokio::task::spawn_blocking(move || blocking_http_response(port, &path))
        .await
        .expect("http probe task panicked")
}

async fn http_get_full(port: u16, path: &str) -> (u16, String, String) {
    let path = path.to_string();
    tokio::task::spawn_blocking(move || blocking_http_full(port, &path))
        .await
        .expect("http probe task panicked")
}

async fn http_delete(port: u16, path: &str) -> u16 {
    let path = path.to_string();
    tokio::task::spawn_blocking(move || blocking_http_request(port, "DELETE", &path).0)
        .await
        .expect("http probe task panicked")
}

fn write_stream(stream: &mut TcpStream, text: &str) {
    stream.write_all(text.as_bytes()).unwrap();
}

async fn devices(port: u16) -> Vec<DeviceInfo> {
    let body = http_get(port, "/api/devices").await;
    serde_json::from_str::<Vec<DeviceInfo>>(&body).unwrap()
}

/// Poll `GET /api/devices` until `pred` holds (registration is async).
async fn wait_until<F>(port: u16, mut pred: F) -> Vec<DeviceInfo>
where
    F: FnMut(&[DeviceInfo]) -> bool,
{
    for _ in 0..100 {
        let current = devices(port).await;
        if pred(&current) {
            return current;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for /api/devices");
}

/// Register message with only the legacy fields (new metadata omitted).
fn register_msg(device_id: &str, name: &str) -> ControlMsg {
    ControlMsg::Register {
        device_id: device_id.to_string(),
        name: name.to_string(),
        platform: Platform::Android,
        model: None,
        os_version: None,
        serial: None,
        screen_width: None,
        screen_height: None,
        density_dpi: None,
    }
}

/// Connect a device agent and send `msg`, returning the live client.
async fn register_with(port: u16, msg: ControlMsg) -> DeviceWs {
    let url = format!("ws://127.0.0.1:{port}/ws/devices");
    let (mut client, _) = connect_async(url).await.unwrap();
    let frame = Frame::control(msg);
    client.send(Message::Binary(frame.encode())).await.unwrap();
    client
}

/// Connect a device agent, send the Register frame, return the live client.
async fn register(port: u16, device_id: &str, name: &str) -> DeviceWs {
    register_with(port, register_msg(device_id, name)).await
}

/// Connect a viewer to `/ws/stream` for `device_id`.
async fn open_stream(port: u16, device_id: &str) -> DeviceWs {
    let url = format!("ws://127.0.0.1:{port}/ws/stream?device_id={device_id}");
    let (client, _) = connect_async(url).await.unwrap();
    client
}

/// Connect a read-only monitor to `/ws/preview` for `device_id`.
async fn open_preview(port: u16, device_id: &str) -> DeviceWs {
    open_preview_with(port, device_id, "").await
}

/// Connect a preview with extra query parameters (e.g. `&logs=0`).
async fn open_preview_with(port: u16, device_id: &str, extra: &str) -> DeviceWs {
    let url = format!("ws://127.0.0.1:{port}/ws/preview?device_id={device_id}{extra}");
    let (client, _) = connect_async(url).await.unwrap();
    client
}

/// Read the next decodable frame; `None` if the socket closed.
async fn next_frame(ws: &mut DeviceWs) -> Option<Frame> {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("timed out waiting for a websocket frame");
        match message? {
            Ok(Message::Binary(bytes)) => return Frame::decode(&bytes),
            Ok(Message::Close(_)) => return None,
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

/// Read a frame, or `None` if nothing arrives within `wait`.
async fn try_next_frame(ws: &mut DeviceWs, wait: Duration) -> Option<Frame> {
    loop {
        match tokio::time::timeout(wait, ws.next()).await {
            Err(_) | Ok(None) | Ok(Some(Err(_))) => return None,
            Ok(Some(Ok(Message::Binary(bytes)))) => return Frame::decode(&bytes),
            Ok(Some(Ok(_))) => continue,
        }
    }
}

/// First frame on a stream must be `StreamInfo`.
async fn next_stream_info(ws: &mut DeviceWs) -> StreamInfo {
    match next_frame(ws).await {
        Some(Frame::StreamInfo(info)) => info,
        other => panic!("expected StreamInfo, got {other:?}"),
    }
}

/// Next control message from the server on a device socket.
async fn next_control(ws: &mut DeviceWs) -> ControlMsg {
    loop {
        match next_frame(ws).await {
            Some(frame) => {
                if let Some(msg) = frame.decode_control() {
                    return msg;
                }
            }
            None => panic!("device socket closed while waiting for control message"),
        }
    }
}

/// `GET /api/sessions` parsed as raw JSON values.
async fn sessions(port: u16) -> Vec<serde_json::Value> {
    let body = http_get(port, "/api/sessions").await;
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn health_returns_ok() {
    let (port, _) = spawn_server().await;
    assert_eq!(http_get(port, "/health").await, "ok");
}

#[tokio::test]
async fn handshake_timeout_closes_silent_device_socket() {
    let hub = Arc::new(Hub::new().with_device_handshake_timeout(Duration::from_millis(100)));
    let (port, _) = spawn_server_with(hub).await;

    let url = format!("ws://127.0.0.1:{port}/ws/devices");
    let (mut ws, _) = connect_async(url).await.unwrap();

    // The socket must stay open until the timeout, not reset immediately.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), ws.next())
            .await
            .is_err(),
        "server closed the silent socket before the handshake timeout"
    );

    match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
        Ok(Some(Ok(Message::Close(_)))) => {}
        Ok(Some(Err(err))) => panic!("reset instead of handshake close: {err}"),
        Ok(None) => panic!("socket ended without a close frame"),
        Ok(Some(Ok(other))) => panic!("expected handshake close, got {other:?}"),
        Err(_) => panic!("silent device socket was not closed"),
    }

    // A valid Register still succeeds under the short timeout.
    let (fast_port, _) = spawn_server_with(Arc::new(
        Hub::new().with_device_handshake_timeout(Duration::from_millis(100)),
    ))
    .await;
    let _client = register(fast_port, "fast-device", "Fast Device").await;
    wait_until(fast_port, |d| !d.is_empty()).await;
}

#[tokio::test]
async fn register_lists_idle_device() {
    let (port, _) = spawn_server().await;
    let _client = register(port, "pixel-8", "Pixel 8 Pro").await;

    let devices = wait_until(port, |d| !d.is_empty()).await;
    assert_eq!(devices.len(), 1);

    let device = &devices[0];
    assert_eq!(device.id, "pixel-8");
    assert_eq!(device.name, "Pixel 8 Pro");
    assert_eq!(device.platform, Platform::Android);
    assert_eq!(device.status, DeviceStatus::Idle);
    assert_eq!(device.serial, "unknown");
    assert_eq!(device.screen_width, 1080);
    assert_eq!(device.screen_height, 2400);
    assert!(device.connected_at > 0);
    assert!(device.last_seen > 0);
}

#[tokio::test]
async fn register_carries_extended_metadata() {
    let (port, _) = spawn_server().await;
    let _client = register_with(
        port,
        ControlMsg::Register {
            device_id: "pixel-8".to_string(),
            name: "Pixel 8 Pro".to_string(),
            platform: Platform::Android,
            model: Some("Pixel 8 Pro".to_string()),
            os_version: Some("15".to_string()),
            serial: Some("ABC123".to_string()),
            screen_width: Some(1440),
            screen_height: Some(3120),
            density_dpi: Some(560),
        },
    )
    .await;

    let devices = wait_until(port, |d| !d.is_empty()).await;
    let device = &devices[0];
    assert_eq!(device.model.as_deref(), Some("Pixel 8 Pro"));
    assert_eq!(device.os_version.as_deref(), Some("15"));
    assert_eq!(device.serial, "ABC123");
    assert_eq!(device.screen_width, 1440);
    assert_eq!(device.screen_height, 3120);
    assert_eq!(device.density_dpi, Some(560));
}

#[tokio::test]
async fn duplicate_register_replaces_entry() {
    let (port, _) = spawn_server().await;
    let _first = register(port, "pixel-8", "first").await;
    wait_until(port, |d| d.len() == 1).await;

    let _second = register(port, "pixel-8", "second").await;

    // Same device_id ⇒ still exactly one entry, now with the new name.
    let devices = wait_until(port, |d| d.len() == 1 && d[0].name == "second").await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].name, "second");
}

#[tokio::test]
async fn disconnect_keeps_device_listed() {
    let (port, _) = spawn_server().await;
    let client = register(port, "pixel-8", "Pixel 8 Pro").await;
    let registered = wait_until(port, |d| !d.is_empty()).await;
    let last_seen = registered[0].last_seen;

    // Agent drops the socket.
    drop(client);
    sleep(Duration::from_millis(200)).await;

    let listed = devices(port).await;
    assert_eq!(listed.len(), 1, "device entry survives disconnect");
    assert!(
        listed[0].last_seen >= last_seen,
        "last_seen refreshed on disconnect"
    );
}

#[tokio::test]
async fn telemetry_updates_registry() {
    let (port, _) = spawn_server().await;
    let mut client = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let telemetry = Frame::telemetry("pixel-8".into(), Some(0.42), Some(30.5), Some(30));
    client
        .send(Message::Binary(telemetry.encode()))
        .await
        .unwrap();

    let devices = wait_until(port, |d| {
        d[0].battery_level.is_some() && (d[0].battery_level.unwrap() - 0.42).abs() < 1e-6
    })
    .await;
    assert!((devices[0].temperature_celsius.unwrap() - 30.5).abs() < 1e-6);
}

#[tokio::test]
async fn video_nal_fans_out_to_subscribers() {
    let (port, hub) = spawn_server().await;
    let mut client = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    // Subscribe before sending (A4 viewers will do the same).
    let mut video = hub.video_subscriber("pixel-8").unwrap();

    let first = Frame::video(vec![0x67, 0x84], 1_000, true);
    let second = Frame::video(vec![0x65], 2_000, false);
    client.send(Message::Binary(first.encode())).await.unwrap();
    client.send(Message::Binary(second.encode())).await.unwrap();

    let got_first = video.recv().await.unwrap();
    let got_second = video.recv().await.unwrap();
    match (got_first, got_second) {
        (Frame::VideoNal(a), Frame::VideoNal(b)) => {
            assert_eq!(a.pts_us, 1_000);
            assert!(a.is_keyframe);
            assert_eq!(a.data, vec![0x67, 0x84]);
            assert_eq!(b.pts_us, 2_000);
            assert!(!b.is_keyframe);
            assert_eq!(b.data, vec![0x65]);
        }
        _ => panic!("expected two video nal frames"),
    }
}

#[tokio::test]
async fn ten_nals_fan_out_to_viewer_in_order() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let info = next_stream_info(&mut viewer).await;
    match next_control(&mut device).await {
        ControlMsg::Acquire { session_id } => assert_eq!(session_id, info.session_id),
        other => panic!("expected Acquire, got {other:?}"),
    }

    for i in 0..10u64 {
        let keyframe = i == 0;
        let data = if keyframe {
            vec![0x65, 0x01]
        } else {
            vec![0x41, i as u8]
        };
        let frame = Frame::video(data, (i + 1) * 1_000, keyframe);
        device.send(Message::Binary(frame.encode())).await.unwrap();
    }

    for i in 0..10u64 {
        let expected_data = if i == 0 {
            vec![0x65, 0x01]
        } else {
            vec![0x41, i as u8]
        };
        match next_frame(&mut viewer).await {
            Some(Frame::VideoNal(nal)) => {
                assert_eq!(nal.pts_us, (i + 1) * 1_000, "NAL {i} order/pts");
                assert_eq!(nal.is_keyframe, i == 0, "NAL {i} keyframe flag");
                assert_eq!(nal.data, expected_data, "NAL {i} payload");
            }
            other => panic!("expected VideoNal {i}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn stream_sends_info_and_acquires_device() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let info = next_stream_info(&mut viewer).await;
    assert_eq!(info.device_id, "pixel-8");
    assert_eq!(info.screen_width, 1080);
    assert_eq!(info.screen_height, 2400);
    assert!(!info.session_id.is_empty());

    match next_control(&mut device).await {
        ControlMsg::Acquire { session_id } => assert_eq!(session_id, info.session_id),
        other => panic!("expected Acquire, got {other:?}"),
    }

    let listed = devices(port).await;
    assert_eq!(listed[0].status, DeviceStatus::Busy);
    let sessions = sessions(port).await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], info.session_id);
}

#[tokio::test]
async fn viewer_close_releases_session() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let info = next_stream_info(&mut viewer).await;
    match next_control(&mut device).await {
        ControlMsg::Acquire { session_id } => assert_eq!(session_id, info.session_id),
        other => panic!("expected Acquire, got {other:?}"),
    }

    viewer.close(None).await.unwrap();
    match next_control(&mut device).await {
        ControlMsg::Release { session_id } => assert_eq!(session_id, info.session_id),
        other => panic!("expected Release, got {other:?}"),
    }

    wait_until(port, |d| d[0].status == DeviceStatus::Idle).await;
    assert!(sessions(port).await.is_empty());
}

#[tokio::test]
async fn multiple_viewers_share_device_and_control_concurrently() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    // First viewer joins: agent receives Acquire.
    let mut first = open_stream(port, "pixel-8").await;
    let info1 = next_stream_info(&mut first).await;
    match next_control(&mut device).await {
        ControlMsg::Acquire { session_id } => assert_eq!(session_id, info1.session_id),
        other => panic!("expected Acquire, got {other:?}"),
    }

    // Second viewer joins concurrently: accepted without a second Acquire, and
    // requests a fresh keyframe because no IDR is cached yet.
    let mut second = open_stream(port, "pixel-8").await;
    let info2 = next_stream_info(&mut second).await;
    assert_eq!(info2.device_id, "pixel-8");
    assert_ne!(info2.session_id, info1.session_id);
    assert_eq!(sessions(port).await.len(), 2, "both sessions are active");
    assert!(matches!(
        next_frame(&mut device).await,
        Some(Frame::KeyframeReq)
    ));

    // Both viewers receive live video frames simultaneously.
    let keyframe = Frame::video(vec![0x65, 0x01], 1_000, true);
    device
        .send(Message::Binary(keyframe.encode()))
        .await
        .unwrap();
    match (next_frame(&mut first).await, next_frame(&mut second).await) {
        (Some(Frame::VideoNal(a)), Some(Frame::VideoNal(b))) => {
            assert_eq!(a.pts_us, 1_000);
            assert_eq!(b.pts_us, 1_000);
        }
        other => panic!("expected VideoNal on both viewers, got {other:?}"),
    }

    // Both viewers can send touch input concurrently.
    let tap1 = Frame::input(0.25, 0.5, InputKind::Down);
    let tap2 = Frame::input(0.75, 0.5, InputKind::Down);
    first.send(Message::Binary(tap1.encode())).await.unwrap();
    second.send(Message::Binary(tap2.encode())).await.unwrap();
    let mut got_x = Vec::new();
    for _ in 0..2 {
        match next_frame(&mut device).await {
            Some(Frame::InputEvent(ev)) => got_x.push(ev.x),
            other => panic!("expected InputEvent, got {other:?}"),
        }
    }
    got_x.sort_by(|a, b| a.total_cmp(b));
    assert!((got_x[0] - 0.25).abs() < 1e-4);
    assert!((got_x[1] - 0.75).abs() < 1e-4);

    // Closing the first viewer keeps the device Busy and does not send Release.
    first.close(None).await.unwrap();
    assert!(
        try_next_frame(&mut device, Duration::from_millis(150))
            .await
            .is_none(),
        "Release must not be sent while second viewer is still active"
    );
    assert_eq!(sessions(port).await.len(), 1);
    assert_eq!(devices(port).await[0].status, DeviceStatus::Busy);

    // Closing the last viewer sends Release with the original Acquire session ID.
    second.close(None).await.unwrap();
    match next_control(&mut device).await {
        ControlMsg::Release { session_id } => assert_eq!(session_id, info1.session_id),
        other => panic!("expected final Release, got {other:?}"),
    }
    wait_until(port, |d| d[0].status == DeviceStatus::Idle).await;
    assert!(sessions(port).await.is_empty());
}

#[tokio::test]
async fn device_disconnect_closes_all_concurrent_viewers() {
    let (port, hub) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut first = open_stream(port, "pixel-8").await;
    let _info1 = next_stream_info(&mut first).await;
    let _acquire = next_control(&mut device).await;

    let mut second = open_stream(port, "pixel-8").await;
    let _info2 = next_stream_info(&mut second).await;
    assert_eq!(sessions(port).await.len(), 2);

    drop(device);
    expect_viewer_closed(&mut first).await;
    expect_viewer_closed(&mut second).await;

    assert!(sessions(port).await.is_empty());
    assert_eq!(
        hub.get_device("pixel-8").unwrap().status,
        DeviceStatus::Offline
    );
}

async fn expect_socket_closed(ws: &mut DeviceWs) {
    match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
        Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {}
        Ok(Some(Ok(other))) => panic!("expected socket close, got {other:?}"),
        Err(_) => panic!("socket stayed open after teardown"),
    }
}

async fn expect_viewer_closed(ws: &mut DeviceWs) {
    loop {
        match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
            Ok(Some(Ok(Message::Close(Some(close))))) => {
                assert_eq!(u16::from(close.code), 1013);
                return;
            }
            Ok(Some(Ok(Message::Close(None)))) => {
                panic!("viewer closed without a 1013 close frame")
            }
            Ok(Some(Err(err))) => panic!("viewer connection reset instead of 1013: {err}"),
            Ok(None) => panic!("viewer socket ended without a 1013 close frame"),
            Ok(Some(Ok(_))) => continue, // stream frames/pings before the close
            Err(_) => panic!("viewer stayed open after session ended"),
        }
    }
}

#[tokio::test]
async fn device_disconnect_releases_session_immediately() {
    let (port, hub) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    drop(device);
    expect_viewer_closed(&mut viewer).await;

    assert!(sessions(port).await.is_empty());
    assert_eq!(
        hub.get_device("pixel-8").unwrap().status,
        DeviceStatus::Offline
    );
}

#[tokio::test]
async fn silent_device_reaped_closes_viewer() {
    let (port, hub) = spawn_server().await;
    let _reaper = reaper::spawn(
        hub.clone(),
        ReaperConfig {
            ping_interval: Duration::from_millis(50),
            offline_after: Duration::from_millis(150),
        },
    );

    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    // The socket stays open but the fake agent never answers pings.
    expect_viewer_closed(&mut viewer).await;
    assert!(sessions(port).await.is_empty());
    assert_eq!(
        hub.get_device("pixel-8").unwrap().status,
        DeviceStatus::Offline
    );
}

#[tokio::test]
async fn disconnect_stops_control_writer() {
    let (port, hub) = spawn_server().await;
    let device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    drop(device);
    sleep(Duration::from_millis(150)).await;

    let sender = hub.control_sender("pixel-8").unwrap();
    assert!(
        sender
            .try_send(ServerCmd::Control(ControlMsg::Ping))
            .is_err(),
        "control writer still alive after disconnect"
    );
}

#[tokio::test]
async fn device_reconnect_releases_active_session() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    // Same device_id reconnects while the session is active.
    let _reconnected = register(port, "pixel-8", "reconnected").await;

    expect_viewer_closed(&mut viewer).await;
    // The superseded connection is shut down by the server.
    expect_socket_closed(&mut device).await;
    let devices = wait_until(port, |d| d.len() == 1 && d[0].name == "reconnected").await;
    assert_eq!(devices[0].status, DeviceStatus::Idle);
    assert!(sessions(port).await.is_empty());
}

#[tokio::test]
async fn reconnect_storm_keeps_device_available() {
    let (port, _) = spawn_server().await;
    let mut connection = register(port, "pixel-8", "boot-0").await;
    wait_until(port, |d| d.len() == 1 && d[0].status == DeviceStatus::Idle).await;

    for round in 1..=5 {
        let name = format!("boot-{round}");
        if round % 2 == 0 {
            // Overlapping reconnect: the server must shut down the old socket.
            let replacement = register(port, "pixel-8", &name).await;
            let mut superseded = std::mem::replace(&mut connection, replacement);
            expect_socket_closed(&mut superseded).await;
        } else {
            // Drop-first reconnect races old disconnect cleanup with re-register.
            drop(connection);
            connection = register(port, "pixel-8", &name).await;
        }
        wait_until(port, |d| {
            d.len() == 1 && d[0].name == name && d[0].status == DeviceStatus::Idle
        })
        .await;
    }

    // The newest connection is usable end to end after the storm.
    let mut viewer = open_stream(port, "pixel-8").await;
    let info = next_stream_info(&mut viewer).await;
    match next_control(&mut connection).await {
        ControlMsg::Acquire { session_id } => assert_eq!(session_id, info.session_id),
        other => panic!("expected Acquire after reconnect storm, got {other:?}"),
    }
    viewer.close(None).await.unwrap();
    match next_control(&mut connection).await {
        ControlMsg::Release { session_id } => assert_eq!(session_id, info.session_id),
        other => panic!("expected Release after reconnect storm, got {other:?}"),
    }
    wait_until(port, |d| d.len() == 1 && d[0].status == DeviceStatus::Idle).await;
}

#[tokio::test]
async fn idle_viewer_is_disconnected() {
    let hub = Arc::new(Hub::new().with_viewer_idle_timeout(Duration::from_millis(150)));
    let (port, hub) = spawn_server_with(hub).await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    // Send nothing: the server must time the viewer out and close it.
    expect_viewer_closed(&mut viewer).await;
    assert!(sessions(port).await.is_empty());
    assert_eq!(
        hub.get_device("pixel-8").unwrap().status,
        DeviceStatus::Idle
    );
}

#[tokio::test]
async fn stale_release_not_sent_to_reconnected_device() {
    let (port, _) = spawn_server().await;
    let mut old = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut old).await;

    let mut reconnected = register(port, "pixel-8", "reconnected").await;
    expect_viewer_closed(&mut viewer).await;

    // The new connection must never receive the old session's Release.
    if let Some(frame) = try_next_frame(&mut reconnected, Duration::from_millis(300)).await
        && let Some(msg) = frame.decode_control()
    {
        assert!(
            !matches!(msg, ControlMsg::Release { .. }),
            "stale Release leaked to the new connection: {msg:?}"
        );
        assert!(
            !matches!(
                msg,
                ControlMsg::Acquire { ref session_id } if session_id == &info.session_id
            ),
            "stale Acquire leaked to the new connection"
        );
    }
}

#[tokio::test]
async fn recordings_rest_lists_and_downloads() {
    let dir = std::env::temp_dir().join(format!("landevicefarm-rec-rest-{}", uuid::Uuid::new_v4()));
    let store = RecordingStore::new(&dir).unwrap();
    let mut recording = store
        .create(
            "sess-rec-1",
            &farm_server::recordings::RecordingMeta {
                device_id: "pixel-8".to_string(),
                device_name: "Pixel 8 Pro".to_string(),
                session_id: "sess-rec-1".to_string(),
                started_at: 1_700_000_000_000,
                codec: None,
            },
        )
        .await
        .unwrap();
    recording
        .write_nal(&VideoNal {
            data: vec![0x67, 0x42],
            pts_us: 0,
            is_keyframe: false,
        })
        .await
        .unwrap();
    recording
        .write_nal(&VideoNal {
            data: vec![0x65, 0x01],
            pts_us: 1,
            is_keyframe: true,
        })
        .await
        .unwrap();
    drop(recording);

    let (port, _) = spawn_server_with(Arc::new(Hub::new().with_recordings(Arc::new(store)))).await;

    let (status, body) = http_get_status(port, "/api/recordings").await;
    assert_eq!(status, 200);
    let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "sess-rec-1");
    assert_eq!(list[0]["device_name"], "Pixel 8 Pro");

    let (status, headers, body) = http_get_full(port, "/api/recordings/sess-rec-1").await;
    assert_eq!(status, 200);
    assert!(headers.contains("content-type: video/h264"));
    assert!(headers.contains("attachment"));
    assert!(headers.contains("content-length: 12"));
    assert_eq!(
        body.as_bytes(),
        &[0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65, 0x01]
    );

    let (status, _) = http_get_status(port, "/api/recordings/unknown").await;
    assert_eq!(status, 404);
    let (status, _) = http_get_status(port, "/api/recordings/%2e%2e%2fsecret").await;
    assert_eq!(status, 404, "traversal id must not resolve");

    assert_eq!(http_delete(port, "/api/recordings/sess-rec-1").await, 204);
    assert!(!dir.join("sess-rec-1.h264").exists());
    assert!(!dir.join("sess-rec-1.json").exists());
    assert_eq!(http_delete(port, "/api/recordings/sess-rec-1").await, 404);
    assert_eq!(
        http_delete(port, "/api/recordings/%2e%2e%2fsecret").await,
        404
    );

    // A filesystem error (directory collision) must be 500, not 404.
    std::fs::create_dir(dir.join("bad.h264")).unwrap();
    assert_eq!(http_delete(port, "/api/recordings/bad").await, 500);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn recordings_list_is_empty_without_store() {
    let (port, _) = spawn_server().await;
    let (status, body) = http_get_status(port, "/api/recordings").await;
    assert_eq!(status, 200);
    assert_eq!(body, "[]");
}

#[tokio::test]
async fn viewer_session_never_records_automatically() {
    let dir = std::env::temp_dir().join(format!("landevicefarm-rec-int-{}", uuid::Uuid::new_v4()));
    let store = Arc::new(RecordingStore::new(&dir).unwrap());
    let (port, _) = spawn_server_with(Arc::new(Hub::new().with_recordings(store))).await;

    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    let frames = [
        Frame::video(vec![0x67, 0x42], 0, false),
        Frame::video(vec![0x68, 0xce], 1, false),
        Frame::video(vec![0x65, 0x88], 2, true),
        Frame::video(vec![0x41, 0x01], 3, false),
    ];
    for frame in &frames {
        device.send(Message::Binary(frame.encode())).await.unwrap();
        assert!(next_frame(&mut viewer).await.is_some());
    }

    viewer.close(None).await.unwrap();

    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn cached_gop_is_streamed_without_recording() {
    let dir =
        std::env::temp_dir().join(format!("landevicefarm-rec-cache-{}", uuid::Uuid::new_v4()));
    let store = Arc::new(RecordingStore::new(&dir).unwrap());
    let (port, _) = spawn_server_with(Arc::new(Hub::new().with_recordings(store))).await;

    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let cached = [
        Frame::video(vec![0x67, 0x42], 0, false),
        Frame::video(vec![0x68, 0xce], 1, false),
        Frame::video(vec![0x65, 0x88], 2, true),
        Frame::video(vec![0x41, 0x01], 3, false),
    ];
    for frame in &cached {
        device.send(Message::Binary(frame.encode())).await.unwrap();
    }
    sleep(Duration::from_millis(50)).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;
    for _ in 0..cached.len() {
        assert!(next_frame(&mut viewer).await.is_some());
    }
    viewer.close(None).await.unwrap();

    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn device_detail_returns_device_or_404() {
    let (port, _) = spawn_server().await;
    let _client = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let (status, body) = http_get_status(port, "/api/devices/pixel-8").await;
    assert_eq!(status, 200);
    let device: DeviceInfo = serde_json::from_str(&body).unwrap();
    assert_eq!(device.id, "pixel-8");

    let (status, _) = http_get_status(port, "/api/devices/unknown").await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn viewer_gates_vcl_deltas_until_first_keyframe() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    let frames = [
        Frame::video(vec![0x67, 0x42, 0xc0, 0x1f], 0, false), // SPS: must pass
        Frame::video(vec![0x41, 0x01], 1, false),             // delta before IDR: drop
        Frame::video(vec![0x65, 0x88], 2, true),              // IDR: first decodable
        Frame::video(vec![0x41, 0x02], 3, false),             // delta after IDR: pass
    ];
    for frame in frames {
        device.send(Message::Binary(frame.encode())).await.unwrap();
    }

    match next_frame(&mut viewer).await {
        Some(Frame::VideoNal(nal)) => {
            assert_eq!(nal.pts_us, 0, "SPS must pass before the first IDR");
            assert!(!nal.is_keyframe);
        }
        other => panic!("expected SPS NAL, got {other:?}"),
    }
    match next_frame(&mut viewer).await {
        Some(Frame::VideoNal(nal)) => {
            assert_eq!(nal.pts_us, 2, "pre-IDR delta must be dropped");
            assert!(nal.is_keyframe);
        }
        other => panic!("expected IDR, got {other:?}"),
    }
    match next_frame(&mut viewer).await {
        Some(Frame::VideoNal(nal)) => assert_eq!(nal.pts_us, 3),
        other => panic!("expected delta after IDR, got {other:?}"),
    }
}

#[tokio::test]
async fn input_and_keyframe_forwarded_to_device() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    viewer
        .send(Message::Binary(Frame::tap(0.25, 0.75).encode()))
        .await
        .unwrap();
    match next_frame(&mut device).await {
        Some(Frame::InputEvent(event)) => {
            assert!((event.x - 0.25).abs() < 1e-6);
            assert!((event.y - 0.75).abs() < 1e-6);
            assert_eq!(event.kind, InputKind::Tap);
        }
        other => panic!("expected InputEvent, got {other:?}"),
    }

    viewer
        .send(Message::Binary(Frame::keyframe_req().encode()))
        .await
        .unwrap();
    assert!(matches!(
        next_frame(&mut device).await,
        Some(Frame::KeyframeReq)
    ));
}

#[tokio::test]
async fn dev_setting_request_and_result_relay_between_viewer_and_device() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    let request = ControlMsg::DevSettingRequest {
        request_id: 42,
        action: DevSettingAction::Set {
            key: "show_touches".to_string(),
            value: "1".to_string(),
        },
    };
    viewer
        .send(Message::Binary(Frame::control(request.clone()).encode()))
        .await
        .unwrap();
    match next_control(&mut device).await {
        ControlMsg::DevSettingRequest { request_id, action } => {
            assert_eq!(request_id, 42);
            assert_eq!(
                action,
                DevSettingAction::Set {
                    key: "show_touches".to_string(),
                    value: "1".to_string()
                }
            );
        }
        other => panic!("expected DevSettingRequest, got {other:?}"),
    }

    let result = ControlMsg::DevSettingResult {
        request_id: 42,
        ok: true,
        message: "show_touches = On".to_string(),
        values: vec![DevSettingValue {
            key: "show_touches".to_string(),
            value: Some("1".to_string()),
        }],
    };
    device
        .send(Message::Binary(Frame::control(result).encode()))
        .await
        .unwrap();
    match next_control(&mut viewer).await {
        ControlMsg::DevSettingResult {
            request_id,
            ok,
            message,
            values,
        } => {
            assert_eq!(request_id, 42);
            assert!(ok);
            assert_eq!(message, "show_touches = On");
            assert_eq!(values[0].key, "show_touches");
            assert_eq!(values[0].value.as_deref(), Some("1"));
        }
        other => panic!("expected DevSettingResult, got {other:?}"),
    }
}

#[tokio::test]
async fn viewer_cannot_spoof_control_messages() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    for msg in [
        ControlMsg::Acquire {
            session_id: "spoofed".to_string(),
        },
        ControlMsg::Release {
            session_id: "spoofed".to_string(),
        },
        ControlMsg::Ping,
    ] {
        viewer
            .send(Message::Binary(Frame::control(msg).encode()))
            .await
            .unwrap();
    }
    assert!(
        try_next_frame(&mut device, Duration::from_millis(300))
            .await
            .is_none(),
        "viewer-originated control messages must not reach the device"
    );
}

#[tokio::test]
async fn key_event_forwarded_to_device() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    viewer
        .send(Message::Binary(Frame::key(Key::Home).encode()))
        .await
        .unwrap();
    match next_frame(&mut device).await {
        Some(Frame::KeyEvent(Key::Home)) => {}
        other => panic!("expected KeyEvent(Home), got {other:?}"),
    }
}

#[tokio::test]
async fn text_input_forwarded_to_device() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    viewer
        .send(Message::Binary(
            Frame::text_input("hello 👋 from viewer").encode(),
        ))
        .await
        .unwrap();
    match next_frame(&mut device).await {
        Some(Frame::TextInput(text)) => assert_eq!(text, "hello 👋 from viewer"),
        other => panic!("expected TextInput, got {other:?}"),
    }

    // Malformed/oversized TextInput frames must be dropped, not forwarded.
    viewer.send(Message::Binary(vec![0x83])).await.unwrap();
    let mut oversized = vec![0x83];
    oversized.extend(std::iter::repeat_n(b'a', 4097));
    viewer.send(Message::Binary(oversized)).await.unwrap();
    assert!(
        try_next_frame(&mut device, Duration::from_millis(300))
            .await
            .is_none(),
        "invalid TextInput frames must not reach the device"
    );
}

#[tokio::test]
async fn app_command_forwarded_to_device() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "iphone-12", "iPhone 12").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "iphone-12").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    viewer
        .send(Message::Binary(
            Frame::app_launch("com.apple.mobilesafari").encode(),
        ))
        .await
        .unwrap();
    match next_frame(&mut device).await {
        Some(Frame::AppCommand {
            action: device_farm_protocol::types::AppAction::Launch,
            bundle_id,
        }) => assert_eq!(bundle_id, "com.apple.mobilesafari"),
        other => panic!("expected AppCommand(Launch), got {other:?}"),
    }

    viewer
        .send(Message::Binary(
            Frame::app_terminate("com.apple.mobilesafari").encode(),
        ))
        .await
        .unwrap();
    match next_frame(&mut device).await {
        Some(Frame::AppCommand {
            action: device_farm_protocol::types::AppAction::Terminate,
            bundle_id,
        }) => assert_eq!(bundle_id, "com.apple.mobilesafari"),
        other => panic!("expected AppCommand(Terminate), got {other:?}"),
    }

    viewer
        .send(Message::Binary(vec![0x84, 0, b'b', b'a', b'd', b' ', b'x']))
        .await
        .unwrap();
    assert!(
        try_next_frame(&mut device, Duration::from_millis(300))
            .await
            .is_none(),
        "invalid AppCommand must not reach the device"
    );
}

#[tokio::test]
async fn device_logs_replayed_and_forwarded_live() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "iphone-12", "iPhone 12").await;
    wait_until(port, |d| !d.is_empty()).await;

    device
        .send(Message::Binary(
            Frame::device_log("early log line").encode(),
        ))
        .await
        .unwrap();
    sleep(Duration::from_millis(50)).await;

    let mut viewer = open_stream(port, "iphone-12").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    let mut saw_backlog = false;
    for _ in 0..10 {
        match try_next_frame(&mut viewer, Duration::from_secs(1)).await {
            Some(Frame::DeviceLog(line)) if line == "early log line" => {
                saw_backlog = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(saw_backlog, "new viewer must receive cached log lines");

    device
        .send(Message::Binary(Frame::device_log("live log line").encode()))
        .await
        .unwrap();
    let mut saw_live = false;
    for _ in 0..10 {
        match try_next_frame(&mut viewer, Duration::from_secs(1)).await {
            Some(Frame::DeviceLog(line)) if line == "live log line" => {
                saw_live = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(saw_live, "viewer must receive live log lines");
}

#[tokio::test]
async fn preview_receives_log_backlog_and_live_lines() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "iphone-12", "iPhone 12").await;
    wait_until(port, |d| !d.is_empty()).await;

    device
        .send(Message::Binary(
            Frame::device_log("preview backlog line").encode(),
        ))
        .await
        .unwrap();
    sleep(Duration::from_millis(50)).await;

    let mut preview = open_preview(port, "iphone-12").await;
    let info = next_stream_info(&mut preview).await;
    assert_eq!(info.session_id, "preview");

    let mut saw_backlog = false;
    for _ in 0..10 {
        match try_next_frame(&mut preview, Duration::from_secs(1)).await {
            Some(Frame::DeviceLog(line)) if line == "preview backlog line" => {
                saw_backlog = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(saw_backlog, "preview must receive cached log lines");

    device
        .send(Message::Binary(
            Frame::device_log("preview live line").encode(),
        ))
        .await
        .unwrap();
    let mut saw_live = false;
    for _ in 0..10 {
        match try_next_frame(&mut preview, Duration::from_secs(1)).await {
            Some(Frame::DeviceLog(line)) if line == "preview live line" => {
                saw_live = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(saw_live, "preview must receive live log lines");
}

#[tokio::test]
async fn preview_logs_query_opts_out_and_explicitly_in() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "iphone-12", "iPhone 12").await;
    wait_until(port, |d| !d.is_empty()).await;

    device
        .send(Message::Binary(
            Frame::device_log("cached preview line").encode(),
        ))
        .await
        .unwrap();
    device
        .send(Message::Binary(
            Frame::video(vec![0x65, 0x88], 0, true).encode(),
        ))
        .await
        .unwrap();
    sleep(Duration::from_millis(50)).await;

    // `logs=0` suppresses the cached and live log stream but keeps video.
    let mut quiet = open_preview_with(port, "iphone-12", "&logs=0").await;
    let info = next_stream_info(&mut quiet).await;
    assert_eq!(info.session_id, "preview");
    match next_frame(&mut quiet).await {
        Some(Frame::VideoNal(nal)) => assert!(nal.is_keyframe),
        other => panic!("logs=0 preview must still receive cached video, got {other:?}"),
    }

    device
        .send(Message::Binary(
            Frame::device_log("live preview line").encode(),
        ))
        .await
        .unwrap();
    device
        .send(Message::Binary(
            Frame::video(vec![0x41, 0x01], 1, false).encode(),
        ))
        .await
        .unwrap();
    match next_frame(&mut quiet).await {
        Some(Frame::VideoNal(nal)) => assert_eq!(nal.pts_us, 1, "log must not precede live video"),
        other => panic!("logs=0 preview received {other:?}"),
    }

    // Deterministic negative check: this sentinel video is sent after the log
    // line, so a forwarded log would have to arrive before it on the same
    // ordered viewer socket. No fixed sleep window is involved.
    device
        .send(Message::Binary(
            Frame::video(vec![0x41, 0x02], 2, false).encode(),
        ))
        .await
        .unwrap();
    let mut saw_sentinel = false;
    for _ in 0..10 {
        match try_next_frame(&mut quiet, Duration::from_secs(1)).await {
            Some(Frame::VideoNal(nal)) if nal.pts_us == 2 => {
                saw_sentinel = true;
                break;
            }
            Some(Frame::DeviceLog(line)) => {
                panic!("logs=0 preview must not receive log lines, got {line:?}")
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(
        saw_sentinel,
        "logs=0 preview must receive the sentinel video frame"
    );

    // `logs=1` behaves like the default: cached logs are replayed after video.
    let mut loud = open_preview_with(port, "iphone-12", "&logs=1").await;
    let _info = next_stream_info(&mut loud).await;
    let mut saw_cached = false;
    for _ in 0..10 {
        match try_next_frame(&mut loud, Duration::from_secs(1)).await {
            Some(Frame::DeviceLog(line)) if line == "cached preview line" => {
                saw_cached = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(saw_cached, "logs=1 preview must receive cached log lines");
}

#[tokio::test]
async fn reconnected_device_starts_with_fresh_logs() {
    let (port, _) = spawn_server().await;
    let mut first = register(port, "iphone-12", "iPhone 12").await;
    wait_until(port, |d| !d.is_empty()).await;
    first
        .send(Message::Binary(
            Frame::device_log("old connection").encode(),
        ))
        .await
        .unwrap();
    sleep(Duration::from_millis(50)).await;

    // Re-register replaces the entry and its log backlog.
    let mut second = register(port, "iphone-12", "iPhone 12").await;
    wait_until(port, |d| d.len() == 1).await;
    sleep(Duration::from_millis(50)).await;
    second
        .send(Message::Binary(
            Frame::device_log("new connection").encode(),
        ))
        .await
        .unwrap();
    sleep(Duration::from_millis(50)).await;

    let mut viewer = open_stream(port, "iphone-12").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut second).await;

    let mut saw_new = false;
    for _ in 0..10 {
        match try_next_frame(&mut viewer, Duration::from_millis(500)).await {
            Some(Frame::DeviceLog(line)) if line == "old connection" => {
                panic!("stale connection log leaked to new viewer");
            }
            Some(Frame::DeviceLog(line)) if line == "new connection" => {
                saw_new = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(saw_new, "current connection log must reach viewer");

    let _ = first; // old connection is replaced by the server
}

#[tokio::test]
async fn viewer_cannot_relay_arbitrary_frames() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    let stream_info = Frame::StreamInfo(StreamInfo {
        device_id: "pixel-8".to_string(),
        session_id: "fake".to_string(),
        screen_width: 1,
        screen_height: 1,
        codec: None,
    });
    viewer
        .send(Message::Binary(stream_info.encode()))
        .await
        .unwrap();

    assert!(
        try_next_frame(&mut device, Duration::from_millis(300))
            .await
            .is_none(),
        "viewer-originated StreamInfo must not reach the device"
    );
}

#[tokio::test]
async fn late_viewer_gets_cached_gop_immediately() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    // Publish a complete GOP before any viewer exists.
    let cached = [
        Frame::video(vec![0x67, 0x42], 0, false), // SPS
        Frame::video(vec![0x68, 0xce], 1, false), // PPS
        Frame::video(vec![0x65, 0x88], 2, true),  // IDR
        Frame::video(vec![0x41, 0x01], 3, false), // delta
    ];
    for frame in &cached {
        device.send(Message::Binary(frame.encode())).await.unwrap();
    }
    sleep(Duration::from_millis(50)).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    for (index, expected) in cached.iter().enumerate() {
        match next_frame(&mut viewer).await {
            Some(Frame::VideoNal(nal)) => {
                assert_eq!(nal.pts_us, index as u64, "cached frame order");
                match expected {
                    Frame::VideoNal(want) => assert_eq!(nal.data, want.data),
                    _ => unreachable!(),
                }
            }
            other => panic!("expected cached frame {index}, got {other:?}"),
        }
    }

    // Live frames continue after the snapshot.
    device
        .send(Message::Binary(
            Frame::video(vec![0x41, 0x02], 4, false).encode(),
        ))
        .await
        .unwrap();
    match next_frame(&mut viewer).await {
        Some(Frame::VideoNal(nal)) => assert_eq!(nal.pts_us, 4),
        other => panic!("expected live delta, got {other:?}"),
    }
}

#[tokio::test]
async fn cached_video_replays_before_cached_logs() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    // Both backlogs exist before any viewer connects. The log is sent first so
    // a logs-first replay would be observably wrong.
    device
        .send(Message::Binary(
            Frame::device_log("cached log line").encode(),
        ))
        .await
        .unwrap();
    device
        .send(Message::Binary(
            Frame::video(vec![0x65, 0x88], 0, true).encode(),
        ))
        .await
        .unwrap();
    sleep(Duration::from_millis(50)).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    match next_frame(&mut viewer).await {
        Some(Frame::VideoNal(nal)) => assert!(nal.is_keyframe, "cached IDR must replay first"),
        other => panic!("expected cached video before cached logs, got {other:?}"),
    }
    match next_frame(&mut viewer).await {
        Some(Frame::DeviceLog(line)) => assert_eq!(line, "cached log line"),
        other => panic!("expected cached log after cached video, got {other:?}"),
    }
}

#[tokio::test]
async fn long_cached_gop_with_live_burst_does_not_lag() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut cached = vec![
        Frame::video(vec![0x67, 0x42], 0, false),
        Frame::video(vec![0x68, 0xce], 1, false),
        Frame::video(vec![0x65, 0x88], 2, true),
    ];
    for pts in 0..150u64 {
        cached.push(Frame::video(vec![0x41, 0x01], 3 + pts, false));
    }
    for frame in &cached {
        device.send(Message::Binary(frame.encode())).await.unwrap();
    }
    sleep(Duration::from_millis(50)).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    // A live burst larger than the old 128-frame broadcast buffer arrives
    // while the cached GOP is being replayed.
    for pts in 0..200u64 {
        device
            .send(Message::Binary(
                Frame::video(vec![0x41, 0x02], 1_000 + pts, false).encode(),
            ))
            .await
            .unwrap();
    }

    for index in 0..cached.len() + 200 {
        assert!(
            next_frame(&mut viewer).await.is_some(),
            "cached/live frame {index} was dropped"
        );
    }
}

#[tokio::test]
async fn viewer_between_parameter_sets_and_idr_gets_parameters() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    // Parameters are published before the viewer, but the IDR comes after.
    device
        .send(Message::Binary(
            Frame::video(vec![0x67, 0x42], 0, false).encode(),
        ))
        .await
        .unwrap();
    device
        .send(Message::Binary(
            Frame::video(vec![0x68, 0xce], 1, false).encode(),
        ))
        .await
        .unwrap();
    sleep(Duration::from_millis(50)).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    // Cached parameters arrive before the live IDR.
    for (index, expected_type) in [7u8, 8u8].into_iter().enumerate() {
        match next_frame(&mut viewer).await {
            Some(Frame::VideoNal(nal)) => {
                assert_eq!(nal.pts_us, index as u64);
                assert_eq!(nal.data[0] & 0x1F, expected_type);
            }
            other => panic!("expected parameter NAL, got {other:?}"),
        }
    }

    device
        .send(Message::Binary(
            Frame::video(vec![0x65, 0x88], 2, true).encode(),
        ))
        .await
        .unwrap();
    match next_frame(&mut viewer).await {
        Some(Frame::VideoNal(nal)) => {
            assert_eq!(nal.pts_us, 2);
            assert!(nal.is_keyframe);
        }
        other => panic!("expected live IDR, got {other:?}"),
    }
}

#[tokio::test]
async fn preview_is_read_only_and_multi_client() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let cached = [
        Frame::video(vec![0x67, 0x42], 0, false),
        Frame::video(vec![0x68, 0xce], 1, false),
        Frame::video(vec![0x65, 0x88], 2, true),
    ];
    for frame in &cached {
        device.send(Message::Binary(frame.encode())).await.unwrap();
    }
    sleep(Duration::from_millis(50)).await;

    let mut first = open_preview(port, "pixel-8").await;
    let info = next_stream_info(&mut first).await;
    assert_eq!(info.session_id, "preview");
    for _ in 0..cached.len() {
        assert!(next_frame(&mut first).await.is_some());
    }

    let mut second = open_preview(port, "pixel-8").await;
    let _info2 = next_stream_info(&mut second).await;
    for _ in 0..cached.len() {
        assert!(next_frame(&mut second).await.is_some());
    }

    // Live frames reach both preview clients.
    device
        .send(Message::Binary(
            Frame::video(vec![0x41, 0x01], 10, false).encode(),
        ))
        .await
        .unwrap();
    assert!(next_frame(&mut first).await.is_some());
    assert!(next_frame(&mut second).await.is_some());

    // Preview is read-only: a tap must not reach the device control channel.
    first
        .send(Message::Binary(Frame::tap(0.5, 0.5).encode()))
        .await
        .unwrap();
    assert!(
        try_next_frame(&mut device, Duration::from_millis(300))
            .await
            .is_none(),
        "preview input leaked to the device"
    );

    // Closing one preview must not send Release or disturb the other.
    first.close(None).await.unwrap();
    sleep(Duration::from_millis(50)).await;
    assert!(
        try_next_frame(&mut device, Duration::from_millis(300))
            .await
            .is_none(),
        "preview close sent a control frame"
    );
    device
        .send(Message::Binary(
            Frame::video(vec![0x41, 0x02], 11, false).encode(),
        ))
        .await
        .unwrap();
    assert!(next_frame(&mut second).await.is_some());

    let listed = devices(port).await;
    assert_eq!(listed[0].status, DeviceStatus::Idle);
    assert!(sessions(port).await.is_empty());

    // Unknown devices are rejected with a 1013 close.
    let mut unknown = open_preview(port, "missing").await;
    expect_viewer_closed(&mut unknown).await;

    // Device disconnect closes the remaining preview.
    drop(device);
    expect_viewer_closed(&mut second).await;
}

#[tokio::test]
async fn preview_idle_timeout_closes_socket() {
    let hub = Arc::new(Hub::new().with_viewer_idle_timeout(Duration::from_millis(150)));
    let (port, hub) = spawn_server_with(hub).await;
    let _device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut preview = open_preview(port, "pixel-8").await;
    let _info = next_stream_info(&mut preview).await;
    expect_viewer_closed(&mut preview).await;
    assert_eq!(
        hub.get_device("pixel-8").unwrap().status,
        DeviceStatus::Idle
    );
    assert!(sessions(port).await.is_empty());
}

#[tokio::test]
async fn video_nal_fans_out_to_viewer() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-8", "Pixel 8 Pro").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "pixel-8").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    let first = Frame::video(vec![0x67, 0x84], 1_000, true);
    let second = Frame::video(vec![0x65], 2_000, false);
    device.send(Message::Binary(first.encode())).await.unwrap();
    device.send(Message::Binary(second.encode())).await.unwrap();

    match (next_frame(&mut viewer).await, next_frame(&mut viewer).await) {
        (Some(Frame::VideoNal(a)), Some(Frame::VideoNal(b))) => {
            assert_eq!(a.pts_us, 1_000);
            assert!(a.is_keyframe);
            assert_eq!(a.data, vec![0x67, 0x84]);
            assert_eq!(b.pts_us, 2_000);
            assert!(!b.is_keyframe);
            assert_eq!(b.data, vec![0x65]);
        }
        other => panic!("expected two video frames, got {other:?}"),
    }
}

#[tokio::test]
async fn viewer_stream_teardown_on_device_disconnect_releases_session_cleanly() {
    let (port, hub) = spawn_server().await;
    let mut device = register(port, "ios-disconnect", "iPhone 12").await;
    wait_until(port, |d| !d.is_empty()).await;

    let mut viewer = open_stream(port, "ios-disconnect").await;
    let _info = next_stream_info(&mut viewer).await;
    let _acquire = next_control(&mut device).await;

    // Publish one frame then abruptly drop the device socket while the viewer
    // still holds `/ws/stream` open — this exercises `write_task` completing
    // inside `handle_viewer_socket`'s `select!` loop without polling it twice.
    let key = Frame::video(vec![0x65, 0x88], 1_000, true);
    device.send(Message::Binary(key.encode())).await.unwrap();
    assert!(matches!(
        next_frame(&mut viewer).await,
        Some(Frame::VideoNal(_))
    ));

    drop(device);
    expect_viewer_closed(&mut viewer).await;

    // Give the server task a brief moment to finish teardown; session must be
    // released cleanly with no lingering locks.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if sessions(port).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(sessions(port).await.is_empty());
    assert_eq!(
        hub.get_device("ios-disconnect").unwrap().status,
        DeviceStatus::Offline
    );
}

#[tokio::test]
async fn install_app_endpoint_stages_package_forwards_to_agent_and_cleans_up() {
    let (port, _) = spawn_server().await;
    let mut device = register(port, "pixel-install", "Pixel 8").await;
    wait_until(port, |d| !d.is_empty()).await;

    // 1. Wrong package extension for Android (.ipa) must be rejected with 400.
    let client = reqwest_or_raw_post(port, "pixel-install", "wrong.ipa", b"not-an-apk").await;
    assert_eq!(
        client.0, 400,
        "wrong extension should return 400: {}",
        client.1
    );

    // 2. Valid .apk upload streams to a staged temp file, sends InstallAppRequest
    //    to the agent, returns 200 when agent replies InstallAppResult, and
    //    deletes the temporary staged file afterwards.
    let post_task = tokio::spawn(async move {
        reqwest_or_raw_post(
            port,
            "pixel-install",
            "demo-app.apk",
            b"PK\x03\x04dummy-apk",
        )
        .await
    });

    let (req_id, staged_path) = match next_control(&mut device).await {
        ControlMsg::InstallAppRequest {
            request_id,
            path,
            filename,
        } => {
            assert_eq!(filename, "demo-app.apk");
            let bytes = tokio::fs::read(&path).await.expect("staged file readable");
            assert_eq!(bytes, b"PK\x03\x04dummy-apk");
            (request_id, path)
        }
        other => panic!("expected InstallAppRequest, got {other:?}"),
    };

    let reply = Frame::control(ControlMsg::InstallAppResult {
        request_id: req_id,
        ok: true,
        message: "Installed demo-app.apk".to_string(),
    });
    device.send(Message::Binary(reply.encode())).await.unwrap();

    let (status, body) = post_task.await.unwrap();
    assert_eq!(status, 200, "body: {body}");
    assert!(body.contains("Installed demo-app.apk"), "body: {body}");
    assert!(
        !std::path::Path::new(&staged_path).exists(),
        "staged temp package must be cleaned up after install"
    );
}

async fn reqwest_or_raw_post(
    port: u16,
    device_id: &str,
    filename: &str,
    payload: &[u8],
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let header = format!(
        "POST /api/devices/{device_id}/install HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         X-Filename: {filename}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes()).await.unwrap();
    stream.write_all(payload).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let raw = String::from_utf8_lossy(&buf);
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}
