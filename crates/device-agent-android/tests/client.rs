//! B2: FarmClient connects, registers, surfaces Acquire, and reconnects.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use device_agent_android::{
    client::{AgentEvent, FarmClient},
    config::AgentConfig,
    telemetry::TelemetryState,
};
use device_farm_protocol::{
    Frame,
    types::{ControlMsg, DevSettingAction, DevSettingValue, InputKind, Key, Platform},
};
use futures_util::{SinkExt, StreamExt};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn fake_server(
    listener: TcpListener,
    registrations: mpsc::UnboundedSender<ControlMsg>,
    count: Arc<AtomicUsize>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let registrations = registrations.clone();
        let count = count.clone();
        tokio::spawn(async move {
            let Ok(mut ws) = accept_async(stream).await else {
                return;
            };
            let Some(Ok(Message::Binary(bytes))) = ws.next().await else {
                return;
            };
            if let Some(msg) = Frame::decode(&bytes).and_then(|frame| frame.decode_control()) {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = registrations.send(msg);
            }
            let acquire = Frame::control(ControlMsg::Acquire {
                session_id: "sess-1".to_string(),
            });
            let _ = ws.send(Message::Binary(acquire.encode())).await;
            let _ = ws
                .send(Message::Binary(Frame::tap(0.25, 0.75).encode()))
                .await;
            let _ = ws
                .send(Message::Binary(Frame::key(Key::Home).encode()))
                .await;
            let _ = ws
                .send(Message::Binary(Frame::text_input("hello").encode()))
                .await;
            let _ = ws
                .send(Message::Binary(
                    Frame::app_launch("com.example.demo").encode(),
                ))
                .await;
            // Give the client a moment, then close to force a reconnect.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = ws.close(None).await;
        });
    }
}

async fn next_registration(rx: &mut mpsc::UnboundedReceiver<ControlMsg>) -> ControlMsg {
    timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for Register")
        .expect("server channel closed")
}

async fn next_acquire(rx: &mut mpsc::Receiver<AgentEvent>) -> String {
    loop {
        match timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for Acquire")
            .expect("event channel closed")
        {
            AgentEvent::Acquire { session_id } => return session_id,
            _ => continue,
        }
    }
}

#[tokio::test]
async fn registers_acquires_and_reconnects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (reg_tx, mut reg_rx) = mpsc::unbounded_channel();
    let count = Arc::new(AtomicUsize::new(0));
    tokio::spawn(fake_server(listener, reg_tx, count.clone()));

    let (video_tx, video_rx) = mpsc::channel(8);
    drop(video_tx); // no video source in this test
    let (event_tx, mut event_rx) = mpsc::channel(8);

    let config = AgentConfig {
        server_url: format!("ws://{addr}/ws/devices"),
        device_id: "pixel-8".to_string(),
        name: "Pixel 8 Pro".to_string(),
        platform: Platform::Android,
        model: Some("Pixel 8 Pro".to_string()),
        os_version: Some("15".to_string()),
        serial: Some("ABC123".to_string()),
        screen_width: 1440,
        screen_height: 3120,
        density_dpi: Some(560),
        reconnect_initial: Duration::from_millis(50),
        reconnect_max: Duration::from_millis(200),
        telemetry_interval: Duration::from_millis(50),
    };

    let agent = tokio::spawn(FarmClient::run(config, video_rx, event_tx));

    match next_registration(&mut reg_rx).await {
        ControlMsg::Register {
            device_id,
            screen_width,
            ..
        } => {
            assert_eq!(device_id, "pixel-8");
            assert_eq!(screen_width, Some(1440));
        }
        other => panic!("expected Register, got {other:?}"),
    }
    assert_eq!(next_acquire(&mut event_rx).await, "sess-1");

    // The fake server closed the socket; the agent must re-register.
    match next_registration(&mut reg_rx).await {
        ControlMsg::Register { device_id, .. } => assert_eq!(device_id, "pixel-8"),
        other => panic!("expected second Register, got {other:?}"),
    }
    assert!(count.load(Ordering::SeqCst) >= 2);

    agent.abort();
}

#[tokio::test]
async fn server_key_event_is_surfaced() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (reg_tx, _reg_rx) = mpsc::unbounded_channel();
    tokio::spawn(fake_server(listener, reg_tx, Arc::new(AtomicUsize::new(0))));

    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "pixel-8", "Pixel 8 Pro");

    let agent = tokio::spawn(FarmClient::run(config, video_rx, event_tx));
    loop {
        match timeout(Duration::from_secs(3), event_rx.recv())
            .await
            .expect("timed out waiting for Key")
            .expect("event channel closed")
        {
            AgentEvent::Key(Key::Home) => break,
            _ => continue,
        }
    }
    agent.abort();
}

#[tokio::test]
async fn server_input_event_is_surfaced() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (reg_tx, _reg_rx) = mpsc::unbounded_channel();
    tokio::spawn(fake_server(listener, reg_tx, Arc::new(AtomicUsize::new(0))));

    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "pixel-8", "Pixel 8 Pro");

    let agent = tokio::spawn(FarmClient::run(config, video_rx, event_tx));
    loop {
        match timeout(Duration::from_secs(3), event_rx.recv())
            .await
            .expect("timed out waiting for Input")
            .expect("event channel closed")
        {
            AgentEvent::Input(event) => {
                assert_eq!(event.kind, InputKind::Tap);
                assert!((event.x - 0.25).abs() < 1e-6);
                assert!((event.y - 0.75).abs() < 1e-6);
                break;
            }
            _ => continue,
        }
    }
    agent.abort();
}

#[tokio::test]
async fn server_text_event_is_surfaced() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (reg_tx, _reg_rx) = mpsc::unbounded_channel();
    tokio::spawn(fake_server(listener, reg_tx, Arc::new(AtomicUsize::new(0))));

    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "pixel-8", "Pixel 8 Pro");

    let agent = tokio::spawn(FarmClient::run(config, video_rx, event_tx));
    loop {
        match timeout(Duration::from_secs(3), event_rx.recv())
            .await
            .expect("timed out waiting for Text")
            .expect("event channel closed")
        {
            AgentEvent::Text(text) => {
                assert_eq!(text, "hello");
                break;
            }
            _ => continue,
        }
    }
    agent.abort();
}

#[tokio::test]
async fn server_app_command_is_surfaced() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (reg_tx, _reg_rx) = mpsc::unbounded_channel();
    tokio::spawn(fake_server(listener, reg_tx, Arc::new(AtomicUsize::new(0))));

    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "iphone-12", "iPhone 12");

    let agent = tokio::spawn(FarmClient::run(config, video_rx, event_tx));
    loop {
        match timeout(Duration::from_secs(3), event_rx.recv())
            .await
            .expect("timed out waiting for AppCommand")
            .expect("event channel closed")
        {
            AgentEvent::AppCommand {
                action: device_farm_protocol::types::AppAction::Launch,
                bundle_id,
            } => {
                assert_eq!(bundle_id, "com.example.demo");
                break;
            }
            _ => continue,
        }
    }
    agent.abort();
}

#[tokio::test]
async fn dev_setting_request_is_surfaced_and_outbox_writes_the_result() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        assert!(
            matches!(ws.next().await, Some(Ok(Message::Binary(_)))),
            "Register first"
        );
        ws.send(Message::Binary(
            Frame::control(ControlMsg::DevSettingRequest {
                request_id: 5,
                action: DevSettingAction::Set {
                    key: "show_touches".to_string(),
                    value: "1".to_string(),
                },
            })
            .encode(),
        ))
        .await
        .unwrap();
        loop {
            match timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("timed out waiting for the result")
            {
                Some(Ok(Message::Binary(bytes))) => {
                    if let Some(msg) =
                        Frame::decode(&bytes).and_then(|frame| frame.decode_control())
                    {
                        return msg;
                    }
                }
                Some(Ok(_)) => continue,
                _ => panic!("socket closed before the result"),
            }
        }
    });

    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let (outbox_tx, outbox_rx) = mpsc::channel(8);
    let config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "pixel-8", "Pixel 8 Pro");
    let agent = tokio::spawn(FarmClient::run_with_outbox(
        config,
        video_rx,
        event_tx,
        TelemetryState::new(),
        None,
        Some(outbox_rx),
    ));

    loop {
        match timeout(Duration::from_secs(3), event_rx.recv())
            .await
            .expect("timed out waiting for the dev request")
            .expect("event channel closed")
        {
            AgentEvent::DevSettingRequest { request_id, action } => {
                assert_eq!(request_id, 5);
                assert_eq!(
                    action,
                    DevSettingAction::Set {
                        key: "show_touches".to_string(),
                        value: "1".to_string(),
                    }
                );
                break;
            }
            _ => continue,
        }
    }

    outbox_tx
        .send(Frame::control(ControlMsg::DevSettingResult {
            request_id: 5,
            ok: true,
            message: "show_touches = On".to_string(),
            values: vec![DevSettingValue {
                key: "show_touches".to_string(),
                value: Some("1".to_string()),
            }],
        }))
        .await
        .unwrap();

    let result = timeout(Duration::from_secs(3), server)
        .await
        .expect("server timed out")
        .expect("server task panicked");
    match result {
        ControlMsg::DevSettingResult {
            request_id,
            ok,
            message,
            values,
        } => {
            assert_eq!(request_id, 5);
            assert!(ok);
            assert_eq!(message, "show_touches = On");
            assert_eq!(values[0].value.as_deref(), Some("1"));
        }
        other => panic!("expected DevSettingResult, got {other:?}"),
    }
    agent.abort();
}

#[tokio::test]
async fn device_logs_are_sent_and_sanitized() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let Some(Ok(Message::Binary(bytes))) = ws.next().await else {
            panic!("expected Register frame");
        };
        assert!(matches!(
            Frame::decode(&bytes),
            Some(Frame::ControlFrame(_))
        ));
        let mut lines = Vec::new();
        while lines.len() < 2 {
            let message = timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("timed out waiting for DeviceLog")
                .expect("socket closed");
            if let Ok(Message::Binary(bytes)) = message
                && let Some(Frame::DeviceLog(line)) = Frame::decode(&bytes)
            {
                lines.push(line);
            }
        }
        lines
    });

    let (log_tx, log_rx) = mpsc::channel(8);
    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(16);
    let config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "iphone-12", "iPhone 12");
    let agent = tokio::spawn(FarmClient::run_with_telemetry_and_logs(
        config,
        video_rx,
        event_tx,
        TelemetryState::new(),
        Some(log_rx),
    ));

    log_tx.send("hello log\r\n".to_string()).await.unwrap();
    log_tx.send("   ".to_string()).await.unwrap();
    log_tx.send("second".to_string()).await.unwrap();

    let lines = timeout(Duration::from_secs(4), server)
        .await
        .expect("server timed out")
        .expect("server task panicked");
    assert_eq!(lines, vec!["hello log", "second"]);
    agent.abort();
}

#[tokio::test]
async fn real_telemetry_state_updates_sent_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Binary(bytes))) = ws.next().await {
            if matches!(Frame::decode(&bytes), Some(Frame::TelemetryFrame(_))) {
                let _ = frame_tx.send(bytes);
                break;
            }
        }
        let _ = ws.close(None).await;
    });

    let telemetry = TelemetryState::new();
    assert!(telemetry.update(0.42, 30.5));
    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(8);
    let mut config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "pixel-8", "Pixel 8 Pro");
    config.telemetry_interval = Duration::from_millis(50);
    let agent = tokio::spawn(FarmClient::run_with_telemetry(
        config, video_rx, event_tx, telemetry,
    ));

    let bytes = timeout(Duration::from_secs(3), frame_rx.recv())
        .await
        .expect("timed out waiting for telemetry")
        .unwrap();
    match Frame::decode(&bytes) {
        Some(Frame::TelemetryFrame(payload)) => {
            assert_eq!(payload.device_id, "pixel-8");
            assert!((payload.battery_level.unwrap() - 0.42).abs() < 1e-6);
            assert!((payload.temperature_celsius.unwrap() - 30.5).abs() < 1e-6);
            assert_eq!(payload.fps_streaming, None);
        }
        other => panic!("expected telemetry frame, got {other:?}"),
    }
    agent.abort();
}

#[tokio::test]
async fn telemetry_waits_one_interval_before_first_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Binary(bytes))) = ws.next().await {
            if matches!(Frame::decode(&bytes), Some(Frame::TelemetryFrame(_))) {
                let _ = frame_tx.send(tokio::time::Instant::now());
                break;
            }
        }
        let _ = ws.close(None).await;
    });

    let telemetry = TelemetryState::new();
    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(8);
    let mut config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "pixel-8", "Pixel 8 Pro");
    config.telemetry_interval = Duration::from_millis(300);
    let started = tokio::time::Instant::now();
    let agent = tokio::spawn(FarmClient::run_with_telemetry(
        config, video_rx, event_tx, telemetry,
    ));

    let sent_at = timeout(Duration::from_secs(3), frame_rx.recv())
        .await
        .expect("timed out waiting for telemetry")
        .unwrap();
    assert!(
        sent_at.duration_since(started) >= Duration::from_millis(250),
        "first telemetry frame must wait one interval"
    );
    agent.abort();
}

#[tokio::test]
async fn telemetry_update_after_connect_appears_on_next_tick() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Binary(bytes))) = ws.next().await {
            if let Some(Frame::TelemetryFrame(payload)) = Frame::decode(&bytes) {
                let _ = frame_tx.send((payload.battery_level, payload.temperature_celsius));
            }
        }
    });

    let telemetry = TelemetryState::new();
    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(8);
    let mut config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "pixel-8", "Pixel 8 Pro");
    config.telemetry_interval = Duration::from_millis(250);
    let agent = tokio::spawn(FarmClient::run_with_telemetry(
        config,
        video_rx,
        event_tx,
        telemetry.clone(),
    ));

    let first = timeout(Duration::from_secs(2), frame_rx.recv())
        .await
        .expect("timed out waiting for first telemetry")
        .unwrap();
    assert_eq!(first, (Some(0.77), Some(31.0)));
    assert!(telemetry.update(0.42, 30.5));
    let updated = timeout(Duration::from_secs(3), async {
        loop {
            let values = frame_rx
                .recv()
                .await
                .expect("telemetry frame channel closed");
            if values == (Some(0.42), Some(30.5)) {
                return values;
            }
        }
    })
    .await
    .expect("timed out waiting for updated telemetry");
    assert_eq!(updated, (Some(0.42), Some(30.5)));
    agent.abort();
}

#[tokio::test]
async fn reconnect_reuses_current_telemetry_snapshot() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let frame_tx = frame_tx.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Binary(bytes))) = ws.next().await {
                    if let Some(Frame::TelemetryFrame(payload)) = Frame::decode(&bytes) {
                        let _ = frame_tx.send((payload.battery_level, payload.temperature_celsius));
                        let _ = ws.close(None).await;
                        return;
                    }
                }
            });
        }
    });

    let telemetry = TelemetryState::new();
    assert!(telemetry.update(0.42, 30.5));
    let (_video_tx, video_rx) = mpsc::channel(8);
    let (event_tx, _event_rx) = mpsc::channel(8);
    let mut config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "pixel-8", "Pixel 8 Pro");
    config.telemetry_interval = Duration::from_millis(50);
    config.reconnect_initial = Duration::from_millis(50);
    config.reconnect_max = Duration::from_millis(100);
    let agent = tokio::spawn(FarmClient::run_with_telemetry(
        config, video_rx, event_tx, telemetry,
    ));

    for attempt in 0..2 {
        let values = timeout(Duration::from_secs(3), frame_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for telemetry attempt {attempt}"))
            .expect("telemetry frame channel closed");
        assert_eq!(values, (Some(0.42), Some(30.5)), "attempt {attempt}");
    }
    agent.abort();
}
