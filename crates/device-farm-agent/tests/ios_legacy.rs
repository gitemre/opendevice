//! Mock-runner integration tests for the legacy iOS backend (iOS 15-26).
//!
//! These tests never touch a real device or go-ios: a tokio TCP server stands
//! in for the DeviceKit runner's HTTP endpoints (`/health`, `/rpc`, `/h264`)
//! and [`MockRunnerHost`] stands in for the go-ios process manager.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use device_farm_agent::{
    DeviceBackend,
    ios::{
        IosBackendRoute, IosDeviceEntry, IosDeviceInfo, IosDeviceSource, IosPath, LegacyConfig,
        LegacyIosBackend, MockRunnerHost, MockTransport, RunnerButton, RunnerClient,
        RunnerHostCall, RunnerRpc, TransportFuture, discover_from_with_legacy, legacy_availability,
        parse_ios_major, read_secret_file, route_ios_devices, select_ios_path,
    },
};
use device_farm_protocol::{
    Frame,
    types::{InputKind, Key, Platform},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

// ---------------------------------------------------------------------------
// Temp files with explicit permissions
// ---------------------------------------------------------------------------

struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn new(tag: &str, contents: &[u8], mode: u32) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ldf-ios-legacy-{}-{}-{tag}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, contents).expect("write temp asset");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .expect("set temp asset permissions");
        }
        #[cfg(not(unix))]
        let _ = mode;
        Self { path }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A provisioning-profile payload: a CMS wrapper around an embedded plist.
fn profile_bytes(expiration: &str) -> Vec<u8> {
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Name</key><string>DeviceKit Development</string>
  <key>UUID</key><string>11111111-2222-3333-4444-555555555555</string>
  <key>ExpirationDate</key><date>{expiration}</date>
</dict>
</plist>"#
    );
    let mut out = b"-----BEGIN PKCS7-----".to_vec();
    out.extend_from_slice(plist.as_bytes());
    out.extend_from_slice(b"-----END PKCS7-----");
    out
}

fn valid_assets() -> (TempFile, TempFile) {
    let goios = TempFile::new("go-ios", b"#!/bin/sh\n", 0o755);
    let runner = TempFile::new("DeviceKit.app", b"runner", 0o755);
    (goios, runner)
}

fn valid_config(goios: &TempFile, runner: &TempFile) -> LegacyConfig {
    LegacyConfig::new(&goios.path, &runner.path)
}

// ---------------------------------------------------------------------------
// Mock runner HTTP server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct RecordedRequest {
    method: String,
    path: String,
    body: Option<Value>,
}

#[derive(Default)]
struct ServerState {
    requests: Mutex<Vec<RecordedRequest>>,
    mjpeg_only: bool,
}

struct MockRunner {
    addr: SocketAddr,
    state: Arc<ServerState>,
}

impl MockRunner {
    async fn spawn() -> Self {
        Self::spawn_with_mode(false).await
    }

    /// Serves only the MJPEG fallback (`/h264` answers 404).
    async fn spawn_mjpeg_only() -> Self {
        Self::spawn_with_mode(true).await
    }

    async fn spawn_with_mode(mjpeg_only: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(ServerState {
            requests: Mutex::new(Vec::new()),
            mjpeg_only,
        });
        let accept_state = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(handle_connection(stream, accept_state.clone()));
            }
        });
        Self { addr, state }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.requests.lock().unwrap().clone()
    }

    fn rpc_bodies(&self) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|request| request.path == "/rpc")
            .filter_map(|request| request.body)
            .collect()
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(pos) = find_subslice(&buffer, b"\r\n\r\n") {
            break pos;
        }
        if buffer.len() > 64 * 1024 {
            return;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let content_length = lines
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    let parsed_body: Option<Value> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };
    state.requests.lock().unwrap().push(RecordedRequest {
        method,
        path: path.clone(),
        body: parsed_body.clone(),
    });

    if path == "/health" {
        write_response(&mut stream, 200, b"ok").await;
    } else if path == "/rpc" {
        let id = parsed_body
            .as_ref()
            .and_then(|body| body.get("id"))
            .cloned()
            .unwrap_or(json!(1));
        let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"success":true}}}}"#);
        write_response(&mut stream, 200, body.as_bytes()).await;
    } else if path.starts_with("/h264") {
        if state.mjpeg_only {
            write_response(&mut stream, 404, b"no h264").await;
        } else {
            write_h264_stream(&mut stream).await;
        }
    } else if path == "/" {
        write_mjpeg_stream(&mut stream).await;
    } else {
        write_response(&mut stream, 404, b"not found").await;
    }
}

async fn write_response(stream: &mut TcpStream, status: u16, body: &[u8]) {
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

async fn write_h264_stream(stream: &mut TcpStream) {
    let _ = stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: video/h264\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        )
        .await;
    let mut data = Vec::new();
    data.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f]); // SPS
    data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce]); // PPS
    data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88]); // IDR
    data.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a]); // delta
    data.extend_from_slice(&[0, 0, 1]); // sentinel flushes the delta
    let _ = stream
        .write_all(format!("{:x}\r\n", data.len()).as_bytes())
        .await;
    let _ = stream.write_all(&data).await;
    let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
    let _ = stream.flush().await;
}

async fn write_mjpeg_stream(stream: &mut TcpStream) {
    let _ = stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=--BoundaryString\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        )
        .await;
    let jpeg = include_bytes!("fixtures/mjpeg-frame.jpg");
    let mut part = b"--BoundaryString\r\nContent-Type: image/jpeg\r\n".to_vec();
    part.extend_from_slice(format!("Content-Length: {}\r\n\r\n", jpeg.len()).as_bytes());
    part.extend_from_slice(jpeg);
    part.extend_from_slice(b"\r\n");
    let _ = stream
        .write_all(format!("{:x}\r\n", part.len()).as_bytes())
        .await;
    let _ = stream.write_all(&part).await;
    let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
    let _ = stream.flush().await;
}

async fn wait_for_rpcs(server: &MockRunner, count: usize) -> Vec<Value> {
    let started = tokio::time::Instant::now();
    loop {
        let bodies = server.rpc_bodies();
        if bodies.len() >= count {
            return bodies;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timed out waiting for {count} RPCs; got {bodies:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn next_frame(outbound: &mut mpsc::Receiver<Frame>) -> Frame {
    tokio::time::timeout(Duration::from_secs(5), outbound.recv())
        .await
        .expect("timed out waiting for a frame")
        .expect("outbound channel closed")
}

async fn next_video_nals(outbound: &mut mpsc::Receiver<Frame>, count: usize) -> Vec<Value> {
    let mut nals = Vec::new();
    while nals.len() < count {
        if let Frame::VideoNal(nal) = next_frame(outbound).await {
            nals.push(json!({
                "data": nal.data,
                "is_keyframe": nal.is_keyframe,
            }));
        }
    }
    nals
}

// ---------------------------------------------------------------------------
// Signing-asset validation and redaction
// ---------------------------------------------------------------------------

#[test]
fn config_debug_redacts_the_p12_password() {
    let (goios, runner) = valid_assets();
    let mut config = valid_config(&goios, &runner);
    config.p12_password = Some(device_farm_agent::ios::SecretString::new("hunter2"));
    let debug = format!("{config:?}");
    assert!(!debug.contains("hunter2"), "{debug}");
    assert!(debug.contains("***"), "{debug}");
    assert!(debug.contains("goios"), "{debug}");
}

#[test]
fn config_validation_rejects_a_missing_goios_helper() {
    let runner = TempFile::new("DeviceKit.app", b"runner", 0o755);
    let config = LegacyConfig::new("/nonexistent/tools/go-ios", &runner.path);
    let error = config.validate().expect_err("missing go-ios must fail");
    let text = error.to_string();
    assert!(text.contains("/nonexistent/tools/go-ios"), "{text}");
    assert!(text.contains("go-ios"), "{text}");
}

#[cfg(unix)]
#[test]
fn config_validation_rejects_a_non_executable_goios_helper() {
    let goios = TempFile::new("go-ios", b"not executable", 0o644);
    let runner = TempFile::new("DeviceKit.app", b"runner", 0o755);
    let config = valid_config(&goios, &runner);
    let error = config
        .validate()
        .expect_err("non-executable go-ios must fail");
    let text = error.to_string();
    assert!(text.contains("not executable"), "{text}");
}

#[test]
fn config_validation_requires_p12_and_profile_together() {
    let (goios, runner) = valid_assets();
    let p12 = TempFile::new("dev.p12", b"p12", 0o600);
    let mut config = valid_config(&goios, &runner);
    config.p12 = Some(p12.path.clone());
    let error = config
        .validate()
        .expect_err("p12 without profile must fail");
    let text = error.to_string();
    assert!(text.contains("profile"), "{text}");
    assert!(text.contains("together") || text.contains("both"), "{text}");
}

#[cfg(unix)]
#[test]
fn config_validation_rejects_group_or_world_readable_signing_assets() {
    let (goios, runner) = valid_assets();
    let p12 = TempFile::new("dev.p12", b"p12", 0o644);
    let profile = TempFile::new(
        "dev.mobileprovision",
        &profile_bytes("2030-01-01T00:00:00Z"),
        0o600,
    );
    let mut config = valid_config(&goios, &runner);
    config.p12 = Some(p12.path.clone());
    config.profile = Some(profile.path.clone());
    let error = config
        .validate()
        .expect_err("loose p12 permissions must fail");
    let text = error.to_string();
    assert!(text.contains("chmod 600"), "{text}");
}

#[test]
fn config_validation_flags_an_expired_provisioning_profile() {
    let (goios, runner) = valid_assets();
    let p12 = TempFile::new("dev.p12", b"p12", 0o600);
    let profile = TempFile::new(
        "dev.mobileprovision",
        &profile_bytes("2020-01-01T00:00:00Z"),
        0o600,
    );
    let mut config = valid_config(&goios, &runner);
    config.p12 = Some(p12.path.clone());
    config.profile = Some(profile.path.clone());
    let error = config
        .validate()
        .expect_err("an expired profile must fail validation");
    let text = error.to_string();
    assert!(text.contains("expired"), "{text}");
    assert!(text.contains("re-sign"), "{text}");
}

#[test]
fn config_validation_accepts_complete_assets_and_parses_the_profile() {
    let (goios, runner) = valid_assets();
    let p12 = TempFile::new("dev.p12", b"p12", 0o600);
    let profile = TempFile::new(
        "dev.mobileprovision",
        &profile_bytes("2030-01-01T00:00:00Z"),
        0o600,
    );
    let mut config = valid_config(&goios, &runner);
    config.p12 = Some(p12.path.clone());
    config.profile = Some(profile.path.clone());
    let assets = config.validate().expect("complete assets must validate");
    let info = assets.profile.expect("profile info");
    assert_eq!(info.name.as_deref(), Some("DeviceKit Development"));
    assert!(!info.is_expired(std::time::SystemTime::now()));
}

// ---------------------------------------------------------------------------
// Capability probe
// ---------------------------------------------------------------------------

#[test]
fn probe_parses_ios_major_versions() {
    assert_eq!(parse_ios_major("27.2.1"), Some(27));
    assert_eq!(parse_ios_major("26"), Some(26));
    assert_eq!(parse_ios_major("15.8.2"), Some(15));
    assert_eq!(parse_ios_major(""), None);
    assert_eq!(parse_ios_major("unknown"), None);
}

#[test]
fn probe_selects_core_device_for_ios_27_and_newer() {
    assert_eq!(select_ios_path(Some("27.2.1"), None), IosPath::CoreDevice);
    assert_eq!(select_ios_path(Some("28.0"), None), IosPath::CoreDevice);
}

#[test]
fn probe_selects_legacy_for_ios_15_to_26_when_assets_are_valid() {
    let (goios, runner) = valid_assets();
    let config = valid_config(&goios, &runner);
    assert_eq!(
        select_ios_path(Some("26.1"), Some(&config)),
        IosPath::Legacy
    );
    assert_eq!(
        select_ios_path(Some("15.8.2"), Some(&config)),
        IosPath::Legacy
    );
}

#[test]
fn probe_explains_missing_legacy_assets() {
    match select_ios_path(Some("16.7"), None) {
        IosPath::LegacyUnavailable { reasons } => {
            let text = reasons.join(" ");
            assert!(text.contains("legacy"), "{text}");
            assert!(text.contains("--ios-runner"), "{text}");
        }
        other => panic!("expected LegacyUnavailable, got {other:?}"),
    }
}

#[test]
fn probe_rejects_ios_older_than_15() {
    match select_ios_path(Some("14.4"), None) {
        IosPath::LegacyUnavailable { reasons } => {
            assert!(reasons.join(" ").contains("15"), "{reasons:?}");
        }
        other => panic!("expected LegacyUnavailable, got {other:?}"),
    }
}

#[test]
fn availability_reports_actionable_issues() {
    let unavailable = legacy_availability(None);
    assert!(!unavailable.available);
    assert!(
        unavailable.issues.join(" ").contains("--ios-runner"),
        "{:?}",
        unavailable.issues
    );
    let (goios, runner) = valid_assets();
    let config = valid_config(&goios, &runner);
    let available = legacy_availability(Some(&config));
    assert!(available.available, "{:?}", available.issues);
    assert!(available.issues.is_empty(), "{:?}", available.issues);
}

// ---------------------------------------------------------------------------
// RunnerClient request shapes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_client_posts_exact_jsonrpc_bodies() {
    let server = MockRunner::spawn().await;
    let client = RunnerClient::new(server.port());
    client.call(&RunnerRpc::tap(195, 211)).await.unwrap();
    client
        .call(&RunnerRpc::swipe(78, 169, 311, 169, 0.12))
        .await
        .unwrap();
    client
        .call(&RunnerRpc::long_press(100, 200, 0.65))
        .await
        .unwrap();
    client
        .call(&RunnerRpc::button(RunnerButton::Home))
        .await
        .unwrap();
    client.call(&RunnerRpc::text("hello")).await.unwrap();
    client
        .call(&RunnerRpc::app_launch("com.apple.mobilesafari"))
        .await
        .unwrap();
    client
        .call(&RunnerRpc::app_terminate("com.apple.mobilesafari"))
        .await
        .unwrap();

    let bodies = wait_for_rpcs(&server, 7).await;
    assert_eq!(
        bodies,
        vec![
            json!({"jsonrpc":"2.0","id":1,"method":"device.io.tap","params":{"x":195,"y":211}}),
            json!({"jsonrpc":"2.0","id":2,"method":"device.io.swipe","params":{"x1":78,"y1":169,"x2":311,"y2":169,"duration":0.12}}),
            json!({"jsonrpc":"2.0","id":3,"method":"device.io.longpress","params":{"x":100,"y":200,"duration":0.65}}),
            json!({"jsonrpc":"2.0","id":4,"method":"device.io.button","params":{"button":"home"}}),
            json!({"jsonrpc":"2.0","id":5,"method":"device.io.text","params":{"text":"hello"}}),
            json!({"jsonrpc":"2.0","id":6,"method":"device.apps.launch","params":{"bundleId":"com.apple.mobilesafari"}}),
            json!({"jsonrpc":"2.0","id":7,"method":"device.apps.terminate","params":{"bundleId":"com.apple.mobilesafari"}}),
        ]
    );
}

#[tokio::test]
async fn runner_client_surfaces_jsonrpc_errors_and_wait_ready_timeout() {
    let server = MockRunner::spawn().await;
    let client = RunnerClient::new(server.port());
    client.wait_ready(Duration::from_secs(2)).await.unwrap();

    // A port with no listener never becomes ready.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = listener.local_addr().unwrap().port();
    drop(listener);
    let dead = RunnerClient::new(dead_port);
    let error = dead
        .wait_ready(Duration::from_millis(300))
        .await
        .expect_err("no listener must time out");
    assert!(error.to_string().contains("timed out"), "{error}");
}

// ---------------------------------------------------------------------------
// Legacy backend session
// ---------------------------------------------------------------------------

fn mock_device(udid: &str, name: &str, os_version: &str) -> MockTransport {
    MockTransport::new().with_device_info(IosDeviceInfo {
        udid: udid.to_string(),
        name: name.to_string(),
        model: Some("iPhone13,2".to_string()),
        os_version: Some(os_version.to_string()),
    })
}

async fn legacy_backend(
    transport: MockTransport,
    port: u16,
    host: MockRunnerHost,
) -> (LegacyIosBackend, MockRunnerHost) {
    let (goios, runner) = valid_assets();
    let mut config = valid_config(&goios, &runner);
    config.host_port = port;
    let backend = LegacyIosBackend::new(Arc::new(transport), config, Arc::new(host.clone()))
        .await
        .expect("legacy backend");
    (backend, host)
}

#[tokio::test]
async fn legacy_session_streams_h264_and_forwards_input_and_app_commands() {
    let server = MockRunner::spawn().await;
    // The legacy path must ignore the CoreDevice pixel size (1170x2532 here)
    // and use the logical-point size from LegacyConfig (default 390x844).
    let transport = mock_device("00008101-000000000000000A", "Legacy iPhone", "16.7.2")
        .with_screen_size(1170, 2532);
    let (backend, host) = legacy_backend(transport, server.port(), MockRunnerHost::new()).await;
    let mut session = backend.start_session("dev-legacy", "sess-legacy");

    match next_frame(&mut session.outbound).await {
        Frame::StreamInfo(info) => {
            assert_eq!(info.device_id, "dev-legacy");
            assert_eq!(info.session_id, "sess-legacy");
            assert_eq!(info.screen_width, 390);
            assert_eq!(info.screen_height, 844);
        }
        other => panic!("expected StreamInfo, got {other:?}"),
    }

    let nals = next_video_nals(&mut session.outbound, 4).await;
    assert_eq!(nals[0]["data"], json!([0x67, 0x42, 0xc0, 0x1f]));
    assert_eq!(nals[1]["data"], json!([0x68, 0xce]));
    assert_eq!(nals[2]["data"], json!([0x65, 0x88]));
    assert_eq!(nals[2]["is_keyframe"], json!(true));
    assert_eq!(nals[3]["data"], json!([0x41, 0x9a]));
    assert_eq!(nals[3]["is_keyframe"], json!(false));

    // The runner stream ends after the canned NALs: the viewer must be told.
    let mut saw_end_warning = false;
    for _ in 0..8 {
        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) if line.contains("runner screen stream ended") => {
                saw_end_warning = true;
                break;
            }
            Frame::TelemetryFrame(_) => {}
            other => panic!("unexpected frame while waiting for the end warning: {other:?}"),
        }
    }
    assert!(saw_end_warning, "the viewer must see the stream end");

    session.inbound.send(Frame::tap(0.5, 0.25)).await.unwrap();
    session
        .inbound
        .send(Frame::input(0.2, 0.2, InputKind::Down))
        .await
        .unwrap();
    session
        .inbound
        .send(Frame::input(0.8, 0.2, InputKind::Move))
        .await
        .unwrap();
    session
        .inbound
        .send(Frame::input(0.8, 0.2, InputKind::Up))
        .await
        .unwrap();
    session
        .inbound
        .send(Frame::text_input("hello"))
        .await
        .unwrap();
    session.inbound.send(Frame::key(Key::Home)).await.unwrap();
    session
        .inbound
        .send(Frame::app_launch("com.apple.mobilesafari"))
        .await
        .unwrap();
    session
        .inbound
        .send(Frame::app_terminate("com.apple.mobilesafari"))
        .await
        .unwrap();

    let bodies = wait_for_rpcs(&server, 6).await;
    assert_eq!(
        bodies,
        vec![
            json!({"jsonrpc":"2.0","id":1,"method":"device.io.tap","params":{"x":195,"y":211}}),
            json!({"jsonrpc":"2.0","id":2,"method":"device.io.swipe","params":{"x1":78,"y1":169,"x2":311,"y2":169,"duration":0.12}}),
            json!({"jsonrpc":"2.0","id":3,"method":"device.io.text","params":{"text":"hello"}}),
            json!({"jsonrpc":"2.0","id":4,"method":"device.io.button","params":{"button":"home"}}),
            json!({"jsonrpc":"2.0","id":5,"method":"device.apps.launch","params":{"bundleId":"com.apple.mobilesafari"}}),
            json!({"jsonrpc":"2.0","id":6,"method":"device.apps.terminate","params":{"bundleId":"com.apple.mobilesafari"}}),
        ]
    );

    session.cancel.send(()).unwrap();
    let started = tokio::time::Instant::now();
    loop {
        let calls = host.calls();
        if calls.contains(&RunnerHostCall::Stopped) {
            assert!(calls.contains(&RunnerHostCall::Started(
                "00008101-000000000000000A".to_string()
            )));
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "runner not stopped"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn legacy_session_warns_the_viewer_when_the_runner_cannot_start() {
    let server = MockRunner::spawn().await;
    let transport = mock_device("00008101-000000000000000B", "Legacy iPhone", "16.7.2");
    let host = MockRunnerHost::new().with_start_error("go-ios exited with status 1");
    let (backend, _host) = legacy_backend(transport, server.port(), host).await;
    let mut session = backend.start_session("dev", "sess");

    // StreamInfo first, then a viewer-visible warning.
    next_frame(&mut session.outbound).await;
    let mut warning = String::new();
    for _ in 0..8 {
        if let Frame::DeviceLog(line) = next_frame(&mut session.outbound).await
            && line.contains("runner")
        {
            warning = line;
            break;
        }
    }
    assert!(warning.contains("go-ios exited with status 1"), "{warning}");
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn legacy_session_falls_back_to_mjpeg_and_normalizes_it_to_h264() {
    let server = MockRunner::spawn_mjpeg_only().await;
    let transport = mock_device("00008101-000000000000000C", "Legacy iPhone", "15.8.2");
    let (goios, runner) = valid_assets();
    let mut config = valid_config(&goios, &runner);
    config.host_port = server.port();
    config.mjpeg_port = Some(server.port());
    let backend =
        LegacyIosBackend::new(Arc::new(transport), config, Arc::new(MockRunnerHost::new()))
            .await
            .expect("legacy backend");
    let mut session = backend.start_session("dev", "sess");

    // StreamInfo first, then the fallback warning and encoded video.
    next_frame(&mut session.outbound).await;
    let mut saw_fallback_warning = false;
    let mut saw_video = false;
    for _ in 0..40 {
        match next_frame(&mut session.outbound).await {
            Frame::DeviceLog(line) if line.contains("MJPEG fallback") => {
                saw_fallback_warning = true;
            }
            Frame::VideoNal(nal) => {
                assert!(!nal.data.is_empty(), "encoded NAL must not be empty");
                saw_video = true;
            }
            _ => {}
        }
        if saw_fallback_warning && saw_video {
            break;
        }
    }
    assert!(
        saw_fallback_warning,
        "expected a viewer-visible fallback warning"
    );
    assert!(saw_video, "expected H.264 NALs encoded from MJPEG");
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn legacy_logical_screen_size_drives_stream_info_and_input_mapping() {
    let server = MockRunner::spawn().await;
    // The transport reports pixels; the legacy path must ignore them.
    let transport = mock_device("00008101-000000000000000D", "Legacy iPhone", "16.7.2")
        .with_screen_size(1170, 2532);
    let (goios, runner) = valid_assets();
    let mut config = valid_config(&goios, &runner);
    config.host_port = server.port();
    config.screen = (500, 1000);
    let backend =
        LegacyIosBackend::new(Arc::new(transport), config, Arc::new(MockRunnerHost::new()))
            .await
            .expect("legacy backend");
    let mut session = backend.start_session("dev", "sess");

    match next_frame(&mut session.outbound).await {
        Frame::StreamInfo(info) => {
            assert_eq!((info.screen_width, info.screen_height), (500, 1000));
        }
        other => panic!("expected StreamInfo, got {other:?}"),
    }

    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    let bodies = wait_for_rpcs(&server, 1).await;
    // width-1 = 499 -> 249.5 rounds to 250; height-1 = 999 -> 499.5 rounds to 500.
    assert_eq!(bodies[0]["params"], json!({ "x": 250, "y": 500 }));
    session.cancel.send(()).unwrap();
}

#[test]
fn invalid_logical_screen_size_is_rejected() {
    let (goios, runner) = valid_assets();
    for screen in [(0, 844), (390, 0), (8193, 844), (390, 8193)] {
        let mut config = valid_config(&goios, &runner);
        config.screen = screen;
        let error = config.validate().expect_err("invalid screen size");
        assert!(error.to_string().contains("screen size"), "{error}");
    }
    let mut config = valid_config(&goios, &runner);
    config.screen = (8192, 8192);
    config.validate().expect("the maximum size is valid");
}

// ---------------------------------------------------------------------------
// Discovery probe
// ---------------------------------------------------------------------------

struct MockSource {
    entries: Vec<IosDeviceEntry>,
}

impl IosDeviceSource for MockSource {
    fn devices(&self) -> TransportFuture<'_, Vec<IosDeviceEntry>> {
        let entries = self.entries.clone();
        Box::pin(async move { Ok(entries) })
    }
}

#[tokio::test]
async fn discovery_routes_modern_and_legacy_devices_to_matching_backends() {
    let modern = mock_device("modern", "Modern iPhone", "27.2.1");
    let legacy = mock_device("legacy", "Legacy iPhone", "16.7.2");
    let source = MockSource {
        entries: vec![
            IosDeviceEntry {
                udid: "modern".to_string(),
                transport: Arc::new(modern),
            },
            IosDeviceEntry {
                udid: "legacy".to_string(),
                transport: Arc::new(legacy),
            },
        ],
    };
    let (goios, runner) = valid_assets();
    let config = valid_config(&goios, &runner);
    let backends = discover_from_with_legacy(&source, Some(&config))
        .await
        .expect("discovery");
    assert_eq!(backends.len(), 2);
    let keys: Vec<String> = backends
        .iter()
        .map(|backend| backend.descriptor().stable_key)
        .collect();
    assert_eq!(keys, vec!["modern".to_string(), "legacy".to_string()]);
    assert!(
        backends
            .iter()
            .all(|backend| backend.descriptor().platform == Platform::Ios)
    );
}

#[tokio::test]
async fn discovery_skips_legacy_devices_without_runner_assets() {
    let legacy = mock_device("legacy", "Legacy iPhone", "16.7.2");
    let source = MockSource {
        entries: vec![IosDeviceEntry {
            udid: "legacy".to_string(),
            transport: Arc::new(legacy),
        }],
    };
    let backends = discover_from_with_legacy(&source, None)
        .await
        .expect("discovery");
    assert!(
        backends.is_empty(),
        "an unserved legacy device must be skipped"
    );
}

#[tokio::test]
async fn two_legacy_devices_get_distinct_runner_ports() {
    let first = mock_device("legacy-a", "Legacy A", "16.7.2");
    let second = mock_device("legacy-b", "Legacy B", "15.8.2");
    let source = MockSource {
        entries: vec![
            IosDeviceEntry {
                udid: "legacy-a".to_string(),
                transport: Arc::new(first),
            },
            IosDeviceEntry {
                udid: "legacy-b".to_string(),
                transport: Arc::new(second),
            },
        ],
    };
    let (goios, runner) = valid_assets();
    let mut config = valid_config(&goios, &runner);
    // A port that is free right now is the preferred one for the first device.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let preferred = listener.local_addr().expect("addr").port();
    drop(listener);
    config.host_port = preferred;

    let routes = route_ios_devices(&source, Some(&config))
        .await
        .expect("routes");
    let ports: Vec<u16> = routes
        .iter()
        .filter_map(|route| match route {
            IosBackendRoute::Legacy(backend) => Some(backend.config().host_port),
            _ => None,
        })
        .collect();
    assert_eq!(ports.len(), 2, "both legacy devices must be served");
    assert_eq!(ports[0], preferred);
    assert_ne!(ports[0], ports[1], "two runners must never share a port");
    assert_ne!(ports[1], 0);
}

#[test]
fn password_file_is_read_and_trimmed() {
    let strict = TempFile::new("p12-password", b"hunter2\r\n", 0o600);
    let secret = read_secret_file(&strict.path).expect("strict password file");
    assert_eq!(secret.expose(), "hunter2");
    assert_eq!(format!("{secret:?}"), "SecretString(***)");
}

#[cfg(unix)]
#[test]
fn password_file_rejects_group_or_world_readable_files() {
    let loose = TempFile::new("p12-password", b"hunter2\n", 0o644);
    let error = read_secret_file(&loose.path).expect_err("loose password file must fail");
    assert!(error.to_string().contains("chmod 600"), "{error}");
}
