//! Mock-transport tests for the iOS backend: discovery, descriptors, app
//! commands, HID input, and bounded log streaming.
//!
//! These tests never touch a real device: [`MockTransport`] stands in for the
//! usbmuxd/CoreDevice services behind the [`IosTransport`] trait.

use std::{sync::Arc, time::Duration};

use device_farm_agent::{
    DeviceBackend,
    ios::{
        DdiStatus, HidRequest, IosBackend, IosButton, IosCall, IosConfig, IosDeviceEntry,
        IosDeviceInfo, IosDeviceSource, MockTransport, TransportFuture, discover, discover_from,
        normalized_to_hid_in,
    },
};
use device_farm_protocol::{
    Frame, Platform,
    frame::MAX_LOG_LINE_BYTES,
    types::{InputEvent, InputKind, Key},
};
use tokio::sync::mpsc;

/// A device source that hands out pre-built transports, standing in for usbmuxd.
struct MockSource {
    entries: Vec<IosDeviceEntry>,
}

impl IosDeviceSource for MockSource {
    fn devices(&self) -> TransportFuture<'_, Vec<IosDeviceEntry>> {
        let entries = self.entries.clone();
        Box::pin(async move { Ok(entries) })
    }
}

fn mock_device(udid: &str, name: &str) -> MockTransport {
    MockTransport::new().with_device_info(IosDeviceInfo {
        udid: udid.to_string(),
        name: name.to_string(),
        model: Some("iPhone13,2".to_string()),
        os_version: Some("27.2.1".to_string()),
    })
}

fn entry(transport: &MockTransport, udid: &str) -> IosDeviceEntry {
    IosDeviceEntry {
        udid: udid.to_string(),
        transport: Arc::new(transport.clone()),
    }
}

async fn next_frame(outbound: &mut mpsc::Receiver<Frame>) -> Frame {
    tokio::time::timeout(Duration::from_secs(2), outbound.recv())
        .await
        .expect("timed out waiting for frame")
        .expect("outbound channel closed")
}

async fn next_capture_error(outbound: &mut mpsc::Receiver<Frame>) -> String {
    for _ in 0..64 {
        let frame = next_frame(outbound).await;
        assert!(
            !matches!(frame, Frame::VideoNal(_)),
            "unexpected video during capture failure"
        );
        if let Some(device_farm_protocol::ControlMsg::CaptureUnavailable { message }) =
            frame.decode_control()
        {
            return message;
        }
    }
    panic!("no capture error received");
}

/// Reads frames until a [`Frame::DeviceLog`] containing `needle` arrives.
async fn next_log_containing(outbound: &mut mpsc::Receiver<Frame>, needle: &str) -> String {
    for _ in 0..64 {
        if let Frame::DeviceLog(line) = next_frame(outbound).await
            && line.contains(needle)
        {
            return line;
        }
    }
    panic!("no device log containing {needle:?}");
}

#[tokio::test]
async fn discovery_parses_two_devices() {
    let first = mock_device("00008101-000000000000000A", "First iPhone");
    let second = mock_device("00008101-000000000000000B", "Second iPhone");
    let source = MockSource {
        entries: vec![
            entry(&first, "00008101-000000000000000A"),
            entry(&second, "00008101-000000000000000B"),
        ],
    };

    let backends = discover_from(&source).await.expect("discovery");
    assert_eq!(backends.len(), 2);
    let keys: Vec<String> = backends
        .iter()
        .map(|backend| backend.descriptor().stable_key)
        .collect();
    assert_eq!(
        keys,
        vec![
            "00008101-000000000000000A".to_string(),
            "00008101-000000000000000B".to_string()
        ]
    );
    assert!(
        backends
            .iter()
            .all(|backend| backend.descriptor().platform == Platform::Ios)
    );
    assert_eq!(
        first.calls(),
        vec![IosCall::DeviceInfo],
        "discovery must ask each transport for its device info"
    );
}

#[tokio::test]
async fn discovery_caps_the_device_list_at_sixteen() {
    let transports: Vec<MockTransport> = (0..17)
        .map(|index| mock_device(&format!("{index:016}"), &format!("iPhone {index}")))
        .collect();
    let source = MockSource {
        entries: transports
            .iter()
            .enumerate()
            .map(|(index, transport)| entry(transport, &format!("{index:016}")))
            .collect(),
    };

    let backends = discover_from(&source).await.expect("discovery");
    assert_eq!(backends.len(), 16);
    assert_eq!(
        backends
            .last()
            .map(|backend| backend.descriptor().stable_key),
        Some("0000000000000015".to_string())
    );
}

#[tokio::test]
async fn discovery_skips_devices_that_fail_metadata() {
    let broken = MockTransport::new().fail_device_info("lockdown refused the connection");
    let working = mock_device("00008101-000000000000000C", "Working iPhone");
    let source = MockSource {
        entries: vec![
            entry(&broken, "00008101-00000000000000FF"),
            entry(&working, "00008101-000000000000000C"),
        ],
    };

    let backends = discover_from(&source).await.expect("discovery");
    assert_eq!(backends.len(), 1);
    assert_eq!(
        backends[0].descriptor().stable_key,
        "00008101-000000000000000C"
    );
}

#[tokio::test]
async fn descriptor_fields_come_from_device_info() {
    let transport = MockTransport::new().with_device_info(IosDeviceInfo {
        udid: "00008101-0000000000000001".to_string(),
        name: "Test iPhone".to_string(),
        model: Some("iPhone13,2".to_string()),
        os_version: Some("27.2.1".to_string()),
    });
    let backend = IosBackend::new(Arc::new(transport)).await.expect("backend");
    let descriptor = backend.descriptor();

    assert_eq!(descriptor.stable_key, "00008101-0000000000000001");
    assert_eq!(descriptor.name, "Test iPhone");
    assert_eq!(descriptor.platform, Platform::Ios);
    assert_eq!(descriptor.model.as_deref(), Some("iPhone13,2"));
    assert_eq!(descriptor.os_version.as_deref(), Some("27.2.1"));
    assert_eq!(
        descriptor.capabilities,
        vec![
            "screen",
            "input",
            "keys",
            "text",
            "apps",
            "logs",
            "telemetry"
        ]
    );
}

#[tokio::test]
async fn session_starts_with_stream_info_from_the_transport() {
    let transport = MockTransport::new().with_screen_size(1170, 2532);
    let backend = IosBackend::new(Arc::new(transport)).await.expect("backend");
    let mut session = backend.start_session("dev-1", "sess-1");

    match next_frame(&mut session.outbound).await {
        Frame::StreamInfo(info) => {
            assert_eq!(info.device_id, "dev-1");
            assert_eq!(info.session_id, "sess-1");
            assert_eq!(info.screen_width, 1170);
            assert_eq!(info.screen_height, 2532);
        }
        other => panic!("expected StreamInfo, got {other:?}"),
    }

    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn app_commands_reach_the_transport_with_expected_shapes() {
    let mock = MockTransport::new().with_launch_pid(1234);
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    // StreamInfo is emitted first; the telemetry frame may interleave later.
    next_frame(&mut session.outbound).await;

    session
        .inbound
        .send(Frame::app_launch("com.apple.mobilesafari"))
        .await
        .unwrap();
    let line = next_log_containing(&mut session.outbound, "app launched").await;
    assert!(line.contains("com.apple.mobilesafari"), "{line}");
    assert!(line.contains("pid 1234"), "{line}");

    session
        .inbound
        .send(Frame::app_terminate("com.apple.mobilesafari"))
        .await
        .unwrap();
    let line = next_log_containing(&mut session.outbound, "app terminated").await;
    assert!(line.contains("com.apple.mobilesafari"), "{line}");

    let app_calls: Vec<IosCall> = mock
        .calls()
        .into_iter()
        .filter(|call| {
            matches!(
                call,
                IosCall::LaunchApp { .. } | IosCall::TerminateApp { .. }
            )
        })
        .collect();
    assert_eq!(
        app_calls,
        vec![
            IosCall::LaunchApp {
                bundle_id: "com.apple.mobilesafari".to_string(),
                terminate_existing: true,
            },
            IosCall::TerminateApp {
                bundle_id: "com.apple.mobilesafari".to_string(),
            },
        ]
    );

    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn invalid_bundle_id_is_rejected_with_a_warning() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await;

    session
        .inbound
        .send(Frame::app_launch("not a bundle id"))
        .await
        .unwrap();
    let line = next_log_containing(&mut session.outbound, "invalid bundle id").await;
    assert!(line.starts_with("warning:"), "{line}");
    assert!(
        !mock
            .calls()
            .iter()
            .any(|call| matches!(call, IosCall::LaunchApp { .. })),
        "invalid bundle ids must never reach the transport"
    );

    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn keyframe_request_reaches_the_video_pipeline() {
    let transport = MockTransport::new();
    let backend = IosBackend::new(Arc::new(transport.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo
    // The first telemetry tick fires immediately; drain it so the quiet
    // window below can only be broken by the keyframe request.
    loop {
        match next_frame(&mut session.outbound).await {
            Frame::TelemetryFrame(_) => break,
            _ => continue,
        }
    }

    session.inbound.send(Frame::keyframe_req()).await.unwrap();
    // The request reaches the display (RTCP PLI)...
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !transport.calls().contains(&IosCall::KeyframeRequest) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "keyframe request never reached the display"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // ...and produces no frame by itself.
    let quiet = tokio::time::timeout(Duration::from_millis(150), session.outbound.recv()).await;
    assert!(
        quiet.is_err(),
        "KeyframeReq must not produce a frame, got {quiet:?}"
    );

    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn hid_shares_the_session_display() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    wait_hid(&mock, &mut session.outbound, 1).await;

    let calls = mock.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| **call == IosCall::OpenDisplay)
            .count(),
        1,
        "exactly one display stream per session: {calls:?}"
    );
    let display_at = calls
        .iter()
        .position(|call| *call == IosCall::OpenDisplay)
        .expect("display opened");
    let hid_at = calls
        .iter()
        .position(|call| *call == IosCall::OpenHid)
        .expect("HID opened");
    assert!(
        display_at < hid_at,
        "HID must open on the session's display: {calls:?}"
    );

    session.cancel.send(()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !mock.calls().contains(&IosCall::CloseDisplay) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the display was never stopped"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn failed_display_warns_and_disables_input() {
    let mock = MockTransport::new().fail_display("no display service on this device");
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    let line = next_log_containing(&mut session.outbound, "screen capture is unavailable").await;
    assert!(line.contains("no display service on this device"), "{line}");

    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    let line = next_log_containing(&mut session.outbound, "input is unavailable").await;
    assert!(line.contains("screen capture did not start"), "{line}");
    assert!(hid_requests(&mock).is_empty());
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn syslog_lines_stream_bounded_and_rate_limited() {
    let overlong = "x".repeat(10_000);
    let mut lines = vec![overlong];
    for index in 0..500 {
        lines.push(format!("syslog line {index}"));
    }
    let transport = MockTransport::new().with_syslog_lines(lines);
    let backend = IosBackend::new(Arc::new(transport)).await.expect("backend");
    let mut session = backend.start_session("dev", "sess");

    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    let mut logs = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, session.outbound.recv()).await {
            Ok(Some(Frame::DeviceLog(line))) => logs.push(line),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }

    assert!(
        logs.len() >= 40,
        "the initial burst of 40 lines should stream, got {}",
        logs.len()
    );
    assert!(
        logs.len() <= 100,
        "500 lines in 300ms must be rate limited to roughly 40, got {}",
        logs.len()
    );
    assert_eq!(
        logs[0].len(),
        MAX_LOG_LINE_BYTES,
        "the overlong line must be truncated to the wire limit"
    );
    assert!(
        logs.iter().all(|line| line.len() <= MAX_LOG_LINE_BYTES),
        "every forwarded line must fit the wire limit"
    );

    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn cancel_stops_the_session() {
    let transport = MockTransport::new();
    let backend = IosBackend::new(Arc::new(transport)).await.expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await;

    // Battery polling starts immediately. Drain its first sample so a
    // previously queued frame cannot be mistaken for a still-running session.
    assert!(matches!(
        next_frame(&mut session.outbound).await,
        Frame::TelemetryFrame(_)
    ));
    session.cancel.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), session.outbound.recv())
        .await
        .expect("timed out waiting for the session to stop");
    assert!(result.is_none(), "expected the outbound channel to close");
}

#[tokio::test]
async fn discover_reports_actionable_error_when_usbmuxd_is_missing() {
    let error = discover(IosConfig {
        usbmuxd_addr: Some("127.0.0.1:1".to_string()),
        label: None,
    })
    .await
    .expect_err("usbmuxd is not listening on port 1");

    let message = error.to_string();
    assert!(message.contains("usbmuxd is not reachable"), "{message}");
    assert!(message.contains("Developer Mode"), "{message}");
    assert!(message.contains("Windows"), "{message}");
    assert!(message.contains("Linux"), "{message}");
}

// ---------------------------------------------------------------------------
// HID input
// ---------------------------------------------------------------------------

/// HID requests the mock transport has received, in order.
fn hid_requests(mock: &MockTransport) -> Vec<HidRequest> {
    mock.calls()
        .into_iter()
        .filter_map(|call| match call {
            IosCall::Hid(request) => Some(request),
            _ => None,
        })
        .collect()
}

/// Waits until `expected` HID requests have reached the mock, draining the
/// session's outbound frames so the session task keeps running.
async fn wait_hid(
    mock: &MockTransport,
    outbound: &mut mpsc::Receiver<Frame>,
    expected: usize,
) -> Vec<HidRequest> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let calls = hid_requests(mock);
        if calls.len() >= expected {
            return calls;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {expected} HID requests, got {calls:?}"
        );
        let _ = tokio::time::timeout(Duration::from_millis(50), outbound.recv()).await;
    }
}

fn pointer(kind: InputKind, x: f32, y: f32, pointer_id: i32) -> Frame {
    Frame::InputEvent(InputEvent {
        kind,
        x,
        y,
        pointer_id,
    })
}

fn key(usage: u8, down: bool) -> HidRequest {
    HidRequest::Key { usage, down }
}

#[tokio::test]
async fn control_acquire_prepares_hid_without_injecting_a_touch() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone())).await.unwrap();
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await;
    assert!(!mock.calls().contains(&IosCall::OpenHid));
    let acquire = Frame::control(device_farm_protocol::ControlMsg::Acquire {
        session_id: "sess".into(),
    });
    session.inbound.send(acquire.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !mock.calls().contains(&IosCall::OpenHid) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("HID should open before the first press");
    assert!(hid_requests(&mock).is_empty());
    session.inbound.send(acquire).await.unwrap();
    for kind in [InputKind::Down, InputKind::Up] {
        session
            .inbound
            .send(pointer(kind, 0.5, 0.5, -1))
            .await
            .unwrap();
    }
    assert_eq!(
        wait_hid(&mock, &mut session.outbound, 2).await,
        vec![
            HidRequest::Contact { x: 32768, y: 32768 },
            HidRequest::Release { x: 32768, y: 32768 },
        ]
    );
    assert_eq!(
        mock.calls()
            .iter()
            .filter(|c| **c == IosCall::OpenHid)
            .count(),
        1
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn tap_input_sends_one_hid_tap() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();

    assert_eq!(
        wait_hid(&mock, &mut session.outbound, 1).await,
        vec![HidRequest::Tap { x: 32768, y: 32768 }]
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn drag_gesture_sends_contact_updates_and_release() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    for frame in [
        pointer(InputKind::Down, 0.2, 0.5, -1),
        pointer(InputKind::Move, 0.4, 0.5, -1),
        pointer(InputKind::Up, 0.6, 0.5, -1),
    ] {
        session.inbound.send(frame).await.unwrap();
    }

    assert_eq!(
        wait_hid(&mock, &mut session.outbound, 3).await,
        vec![
            HidRequest::Contact { x: 13107, y: 32768 },
            HidRequest::Contact { x: 26214, y: 32768 },
            HidRequest::Release { x: 39321, y: 32768 },
        ]
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn long_press_gesture_keeps_the_contact_until_release() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    session
        .inbound
        .send(pointer(InputKind::Down, 0.5, 0.5, -1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(550)).await;
    session
        .inbound
        .send(pointer(InputKind::Up, 0.5, 0.5, -1))
        .await
        .unwrap();

    assert_eq!(
        wait_hid(&mock, &mut session.outbound, 2).await,
        vec![
            HidRequest::Contact { x: 32768, y: 32768 },
            HidRequest::Release { x: 32768, y: 32768 },
        ]
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn text_input_sends_exact_key_sequence() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    session
        .inbound
        .send(Frame::text_input("Hi!"))
        .await
        .unwrap();

    assert_eq!(
        wait_hid(&mock, &mut session.outbound, 10).await,
        vec![
            key(0xE1, true),
            key(0x0B, true),
            key(0x0B, false),
            key(0xE1, false),
            key(0x0C, true),
            key(0x0C, false),
            key(0xE1, true),
            key(0x1E, true),
            key(0x1E, false),
            key(0xE1, false),
        ]
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn each_supported_key_sends_its_hid_request() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    let cases = [
        (
            Key::Home,
            HidRequest::Button {
                button: IosButton::Home,
            },
        ),
        (
            Key::Power,
            HidRequest::Button {
                button: IosButton::Lock,
            },
        ),
        (
            Key::VolumeUp,
            HidRequest::Button {
                button: IosButton::VolumeUp,
            },
        ),
        (
            Key::VolumeDown,
            HidRequest::Button {
                button: IosButton::VolumeDown,
            },
        ),
    ];
    let mut expected = Vec::new();
    for (key, request) in cases {
        expected.push(request);
        session.inbound.send(Frame::key(key)).await.unwrap();
        assert_eq!(
            wait_hid(&mock, &mut session.outbound, expected.len()).await,
            expected,
            "after {key:?}"
        );
    }
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn unsupported_key_warns_without_ending_the_session() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    session.inbound.send(Frame::key(Key::Menu)).await.unwrap();
    let line = next_log_containing(&mut session.outbound, "Menu").await;
    assert!(line.starts_with("warning:"), "{line}");
    assert!(hid_requests(&mock).is_empty());

    // The session keeps working after the unsupported key.
    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    assert_eq!(
        wait_hid(&mock, &mut session.outbound, 1).await,
        vec![HidRequest::Tap { x: 32768, y: 32768 }]
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn second_pointer_is_ignored_until_the_primary_gesture_ends() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    for frame in [
        pointer(InputKind::Down, 0.2, 0.2, 1),
        pointer(InputKind::Down, 0.8, 0.8, 2),
        pointer(InputKind::Up, 0.8, 0.8, 2),
        pointer(InputKind::Up, 0.2, 0.2, 1),
    ] {
        session.inbound.send(frame).await.unwrap();
    }

    // The second finger contributes nothing; the primary finger is a tap.
    assert_eq!(
        wait_hid(&mock, &mut session.outbound, 2).await,
        vec![
            HidRequest::Contact { x: 13107, y: 13107 },
            HidRequest::Release { x: 13107, y: 13107 },
        ]
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn failed_hid_open_warns_once_and_disables_input() {
    let mock = MockTransport::new().fail_hid("no HID service on this device");
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    let line = next_log_containing(&mut session.outbound, "input").await;
    assert!(line.contains("no HID service on this device"), "{line}");

    // A second input must not retry (and spam) after the first failure.
    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    let quiet = tokio::time::timeout(Duration::from_millis(150), async {
        loop {
            if let Frame::DeviceLog(line) = next_frame(&mut session.outbound).await
                && line.contains("input")
            {
                return line;
            }
        }
    })
    .await;
    assert!(
        quiet.is_err(),
        "expected no second input warning, got {quiet:?}"
    );
    assert!(hid_requests(&mock).is_empty());
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn failed_hid_request_closes_hid_and_disables_input() {
    let mock = MockTransport::new().fail_hid_send("HID channel wedged");
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    let line = next_log_containing(&mut session.outbound, "HID input failed").await;
    assert!(line.contains("HID channel wedged"), "{line}");
    let line = next_log_containing(&mut session.outbound, "input disabled").await;
    assert!(line.contains("HID failure"), "{line}");

    // The wedged HID session was closed (releasing display and keyboard)...
    assert!(mock.calls().contains(&IosCall::CloseHid));
    // ...and a second input does not reopen it or spam another warning.
    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    let quiet = tokio::time::timeout(Duration::from_millis(150), async {
        loop {
            if let Frame::DeviceLog(line) = next_frame(&mut session.outbound).await
                && line.contains("input")
            {
                return line;
            }
        }
    })
    .await;
    assert!(
        quiet.is_err(),
        "expected no second input warning, got {quiet:?}"
    );
    let opens = mock
        .calls()
        .iter()
        .filter(|call| matches!(call, IosCall::OpenHid))
        .count();
    assert_eq!(opens, 1, "HID must not be reopened after a failure");
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn session_end_closes_the_hid_session() {
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");
    next_frame(&mut session.outbound).await; // StreamInfo

    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    wait_hid(&mock, &mut session.outbound, 1).await;

    session.cancel.send(()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !mock.calls().contains(&IosCall::CloseHid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "HID session was never closed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// Rotation
// ---------------------------------------------------------------------------

/// One-frame HEVC access units (x265, keyframe only, parameter sets
/// repeated) for a 48x64 portrait and a 64x48 landscape screen.
const PORTRAIT_HEVC: &[u8] = include_bytes!("fixtures/rotation-portrait.hevc");
const LANDSCAPE_HEVC: &[u8] = include_bytes!("fixtures/rotation-landscape.hevc");

#[tokio::test]
async fn rotation_reemits_stream_info_and_maps_input_with_the_new_geometry() {
    let mock = MockTransport::new()
        .with_screen_size(48, 64)
        // The software decoder has one-access-unit latency; the pipeline
        // flushes it when the display stream ends, so the landscape picture
        // stays the last geometry either way.
        .with_hevc_units(vec![PORTRAIT_HEVC.to_vec(), LANDSCAPE_HEVC.to_vec()])
        .with_hevc_stream_end();
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");

    match next_frame(&mut session.outbound).await {
        Frame::StreamInfo(info) => {
            assert_eq!((info.screen_width, info.screen_height), (48, 64));
        }
        other => panic!("expected StreamInfo, got {other:?}"),
    }

    // The decoded landscape picture re-advertises the swapped geometry.
    let info = loop {
        if let Frame::StreamInfo(info) = next_frame(&mut session.outbound).await {
            break info;
        }
    };
    assert_eq!((info.screen_width, info.screen_height), (64, 48));
    assert_eq!(info.device_id, "dev");
    assert_eq!(info.session_id, "sess");

    // A keyframe for the new size follows the re-advertisement.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the rotated IDR"
        );
        if let Frame::VideoNal(nal) = next_frame(&mut session.outbound).await
            && nal.is_keyframe
        {
            break;
        }
    }

    // Input maps through the rotated geometry: an edge point is bounded by
    // the new orientation's last pixel.
    session.inbound.send(Frame::tap(1.0, 1.0)).await.unwrap();
    let (expected_x, expected_y) = normalized_to_hid_in(1.0, 1.0, (64, 48));
    assert_ne!(
        (expected_x, expected_y),
        normalized_to_hid_in(1.0, 1.0, (48, 64)),
        "the point must distinguish the rotated geometry"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let hid = hid_requests(&mock);
        if !hid.is_empty() {
            assert_eq!(
                hid,
                vec![HidRequest::Tap {
                    x: expected_x,
                    y: expected_y
                }]
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the HID tap"
        );
        let _ = tokio::time::timeout(Duration::from_millis(50), session.outbound.recv()).await;
    }
    session.cancel.send(()).unwrap();
}

#[tokio::test]
async fn rotation_is_detected_when_the_startup_size_is_unknown() {
    // `screen_size()` failed: advertise 0x0, then let the first decoded
    // picture define the geometry instead of disabling rotation detection.
    let mock = MockTransport::new()
        .with_screen_size(0, 0)
        .with_hevc_units(vec![
            PORTRAIT_HEVC.to_vec(),
            LANDSCAPE_HEVC.to_vec(),
            PORTRAIT_HEVC.to_vec(),
        ]);
    let backend = IosBackend::new(Arc::new(mock.clone()))
        .await
        .expect("backend");
    let mut session = backend.start_session("dev", "sess");

    let mut infos = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while infos.len() < 3 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for StreamInfo frames: {infos:?}"
        );
        let frame = tokio::time::timeout(remaining, session.outbound.recv())
            .await
            .expect("timed out waiting for frame")
            .expect("session channel closed early");
        if let Frame::StreamInfo(info) = frame {
            infos.push((info.screen_width, info.screen_height));
        }
    }
    assert_eq!(
        infos,
        vec![(0, 0), (48, 64), (64, 48)],
        "the first picture defines the geometry and the next one rotates it"
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn call_ends_and_capture_and_hid_recover_without_reconnecting() {
    let mock = MockTransport::new()
        .with_screen_size(48, 64)
        .with_hevc_units(vec![PORTRAIT_HEVC.to_vec(); 3])
        .fail_display("CoreDevice error 9022");
    let backend = IosBackend::new(Arc::new(mock.clone())).await.unwrap();
    let mut session = backend.start_session("dev", "sess");
    for attempt in 1..=4 {
        let message = next_capture_error(&mut session.outbound).await;
        assert!(message.contains("VoIP") && message.contains("9022") && message.contains("camera"));
        assert_eq!(
            mock.calls()
                .iter()
                .filter(|c| **c == IosCall::OpenDisplay)
                .count(),
            attempt
        );
        if attempt < 4 {
            tokio::time::advance(Duration::from_secs(5)).await;
        }
    }
    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    next_log_containing(&mut session.outbound, "input is unavailable").await;
    mock.restore_display();
    tokio::time::advance(Duration::from_secs(5)).await;
    // A timer becoming ready and a queued tap can race. The user can only
    // click the device once the first picture replaces the error card.
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = session.outbound.recv().await {
            if matches!(frame, Frame::VideoNal(_)) {
                return;
            }
        }
        panic!("session closed before video resumed");
    })
    .await
    .expect("no video after call ended");
    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    wait_hid(&mock, &mut session.outbound, 1).await;
    session.cancel.send(()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn missing_display_hints_at_ddi_and_manual_retry_shortens_backoff() {
    let mock = MockTransport::new().missing_display_service(DdiStatus::NotListed);
    let backend = IosBackend::new(Arc::new(mock.clone())).await.unwrap();
    let mut session = backend.start_session("dev", "sess");
    let message = next_capture_error(&mut session.outbound).await;
    assert!(message.contains("Developer Disk Image") && message.contains("mount"));
    mock.restore_display();
    tokio::time::advance(Duration::from_secs(3)).await;
    session.inbound.send(Frame::KeyframeReq).await.unwrap();
    session.inbound.send(Frame::tap(0.5, 0.5)).await.unwrap();
    wait_hid(&mock, &mut session.outbound, 1).await;
    session.cancel.send(()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn valid_geometry_then_listed_ddi_then_call_then_video_in_one_session() {
    let mock = MockTransport::new()
        .with_screen_size(48, 64)
        .with_hevc_units(vec![PORTRAIT_HEVC.to_vec(); 3])
        .missing_display_service(DdiStatus::Listed {
            version: "old".into(),
        });
    let backend = IosBackend::new(Arc::new(mock.clone())).await.unwrap();
    let mut session = backend.start_session("dev", "sess");
    let Frame::StreamInfo(info) = next_frame(&mut session.outbound).await else {
        panic!("expected initial geometry");
    };
    assert_eq!((info.screen_width, info.screen_height), (48, 64));
    let message = next_capture_error(&mut session.outbound).await;
    assert!(
        message.contains("but no display service") && message.contains("restart the phone"),
        "{message}"
    );

    mock.clone()
        .fail_display("9022: A phone or VoIP call is currently in progress on the device");
    tokio::time::advance(Duration::from_secs(20)).await;
    let message = next_capture_error(&mut session.outbound).await;
    assert!(
        message.contains("End the call") && !message.contains("DDI"),
        "{message}"
    );

    mock.restore_display();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !matches!(next_frame(&mut session.outbound).await, Frame::VideoNal(_)) {}
    })
    .await
    .expect("no video after both restrictions cleared");
    session.cancel.send(()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn camera_or_microphone_restriction_is_not_reported_as_a_call() {
    let mock = MockTransport::new().fail_display(
        "CoreDevice code Integer(9022), NSLocalizedDescription: The device microphone or camera is currently in use.",
    );
    let backend = IosBackend::new(Arc::new(mock)).await.unwrap();
    let mut session = backend.start_session("dev", "sess");
    let log = next_log_containing(&mut session.outbound, "screen capture is unavailable").await;
    assert!(
        log.contains("microphone or camera") && log.contains("9022"),
        "{log}"
    );
    assert!(
        !log.contains("call") && !log.contains("NSLocalizedDescription"),
        "{log}"
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_ddi_lookup_does_not_claim_the_image_is_absent() {
    let mock = MockTransport::new().missing_display_service(DdiStatus::Unknown);
    let backend = IosBackend::new(Arc::new(mock)).await.unwrap();
    let mut session = backend.start_session("dev", "sess");
    let message = next_capture_error(&mut session.outbound).await;
    assert!(
        message.contains("Could not check") && !message.contains("mount"),
        "{message}"
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn missing_image_is_prepared_once_and_video_starts_without_manual_retry() {
    let mock = MockTransport::new()
        .with_screen_size(48, 64)
        .with_hevc_units(vec![PORTRAIT_HEVC.to_vec(); 3])
        .missing_display_service(DdiStatus::NotListed)
        .with_auto_ddi(Ok(()));
    let backend = IosBackend::new(Arc::new(mock.clone())).await.unwrap();
    let mut session = backend.start_session("dev", "sess");
    let mut preparing = false;
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let frame = next_frame(&mut session.outbound).await;
            if matches!(frame, Frame::VideoNal(_)) {
                break;
            }
            match frame.decode_control() {
                Some(device_farm_protocol::ControlMsg::PreparingDisplay) => preparing = true,
                Some(device_farm_protocol::ControlMsg::CaptureUnavailable { message }) => {
                    panic!("{message}")
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(preparing);
    assert_eq!(
        mock.calls()
            .into_iter()
            .filter(|call| matches!(call, IosCall::OpenDisplay | IosCall::PrepareDisplay))
            .collect::<Vec<_>>(),
        [
            IosCall::OpenDisplay,
            IosCall::PrepareDisplay,
            IosCall::OpenDisplay
        ]
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn ddi_network_failure_is_visible_then_retry_recovers() {
    let mock = MockTransport::new()
        .missing_display_service(DdiStatus::NotListed)
        .with_auto_ddi(Err(device_farm_agent::AgentError::IosDdi(
            "Check internet access to GitHub.",
        )));
    let backend = IosBackend::new(Arc::new(mock.clone())).await.unwrap();
    let mut session = backend.start_session("dev", "sess");
    assert!(
        next_capture_error(&mut session.outbound)
            .await
            .contains("GitHub")
    );
    mock.clone().with_auto_ddi(Ok(()));
    tokio::time::advance(Duration::from_secs(3)).await;
    session.inbound.send(Frame::KeyframeReq).await.unwrap();
    tokio::task::yield_now().await;
    assert_eq!(
        mock.calls()
            .iter()
            .filter(|c| **c == IosCall::PrepareDisplay)
            .count(),
        2
    );
    session.cancel.send(()).unwrap();
}

#[tokio::test(start_paused = true)]
async fn no_automatic_install_for_older_or_unknown_ios_or_a_call() {
    for (version, call) in [(Some("26.6"), false), (None, false), (Some("27.3"), true)] {
        let mut mock = MockTransport::new()
            .with_device_info(IosDeviceInfo {
                udid: "test".into(),
                name: "iPhone".into(),
                model: None,
                os_version: version.map(str::to_owned),
            })
            .with_auto_ddi(Ok(()));
        mock = if call {
            mock.fail_display("CoreDevice error 9022")
        } else {
            mock.missing_display_service(DdiStatus::NotListed)
        };
        let backend = IosBackend::new(Arc::new(mock.clone())).await.unwrap();
        let mut session = backend.start_session("dev", "sess");
        next_capture_error(&mut session.outbound).await;
        assert!(!mock.calls().contains(&IosCall::PrepareDisplay));
        session.cancel.send(()).unwrap();
    }
}
