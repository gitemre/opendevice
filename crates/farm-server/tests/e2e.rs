//! True end-to-end: host FarmClient ↔ real farm-server ↔ viewer.
//!
//! Covers registration, ping/pong keepalive, acquisition, video fanout,
//! viewer→agent input relay, and release on viewer close.

use std::{sync::Arc, time::Duration};

use device_agent_android::{
    client::{AgentEvent, FarmClient},
    config::AgentConfig,
};
use device_farm_protocol::{
    Frame,
    frame::VideoNal,
    types::{DeviceStatus, InputKind},
};
use farm_server::{
    reaper::{self, ReaperConfig},
    router,
    state::Hub,
};
use futures_util::{SinkExt, StreamExt};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn spawn_server() -> (u16, Arc<Hub>) {
    let hub = Arc::new(Hub::new());
    let app = router(hub.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (port, hub)
}

async fn next_frame(ws: &mut Ws) -> Option<Frame> {
    loop {
        let message = timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("timed out waiting for frame");
        match message? {
            Ok(Message::Binary(bytes)) => return Frame::decode(&bytes),
            Ok(Message::Close(_)) => return None,
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

async fn next_event(rx: &mut mpsc::Receiver<AgentEvent>) -> AgentEvent {
    timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for agent event")
        .expect("agent event channel closed")
}

async fn wait_acquire(rx: &mut mpsc::Receiver<AgentEvent>) -> String {
    loop {
        if let AgentEvent::Acquire { session_id } = next_event(rx).await {
            return session_id;
        }
    }
}

async fn wait_release(rx: &mut mpsc::Receiver<AgentEvent>) -> String {
    loop {
        if let AgentEvent::Release { session_id } = next_event(rx).await {
            return session_id;
        }
    }
}

async fn wait_input(
    rx: &mut mpsc::Receiver<AgentEvent>,
) -> device_farm_protocol::types::InputEvent {
    loop {
        if let AgentEvent::Input(event) = next_event(rx).await {
            return event;
        }
    }
}

#[tokio::test]
async fn host_agent_streams_to_viewer_and_receives_input() {
    let (port, hub) = spawn_server().await;
    // Aggressive keepalive: only ping/pong can keep the device fresh because
    // telemetry is effectively disabled below.
    let _reaper = reaper::spawn(
        hub.clone(),
        ReaperConfig {
            ping_interval: Duration::from_millis(100),
            offline_after: Duration::from_millis(400),
        },
    );

    let (video_tx, video_rx) = mpsc::channel::<VideoNal>(16);
    let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(32);
    let mut config = AgentConfig::new(
        format!("ws://127.0.0.1:{port}/ws/devices"),
        "host-1",
        "Host Agent",
    );
    config.telemetry_interval = Duration::from_secs(60);
    config.reconnect_initial = Duration::from_millis(50);
    config.reconnect_max = Duration::from_millis(200);
    let agent = tokio::spawn(FarmClient::run(config, video_rx, event_tx));

    // Wait for registration.
    let mut registered = false;
    for _ in 0..100 {
        if hub.get_device("host-1").is_some() {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(registered, "agent did not register");

    // Ping/pong must keep the device out of Offline despite no telemetry.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let device = hub.get_device("host-1").unwrap();
    assert_eq!(
        device.status,
        DeviceStatus::Idle,
        "keepalive pong did not refresh last_seen"
    );

    // Viewer acquires the stream.
    let url = format!("ws://127.0.0.1:{port}/ws/stream?device_id=host-1");
    let (mut viewer, _) = connect_async(url).await.unwrap();
    let info = match next_frame(&mut viewer).await {
        Some(Frame::StreamInfo(info)) => info,
        other => panic!("expected StreamInfo, got {other:?}"),
    };
    assert_eq!(info.device_id, "host-1");
    let session_id = wait_acquire(&mut event_rx).await;
    assert_eq!(session_id, info.session_id);

    // Agent video source → server fanout → viewer.
    let nal = VideoNal {
        data: vec![0x65, 0x88, 0x84],
        pts_us: 42_000,
        is_keyframe: true,
    };
    video_tx.send(nal.clone()).await.unwrap();
    match next_frame(&mut viewer).await {
        Some(Frame::VideoNal(got)) => {
            assert_eq!(got.pts_us, nal.pts_us);
            assert_eq!(got.data, nal.data);
            assert!(got.is_keyframe);
        }
        other => panic!("expected VideoNal, got {other:?}"),
    }

    // Viewer input → server relay → agent event.
    viewer
        .send(Message::Binary(Frame::tap(0.3, 0.6).encode()))
        .await
        .unwrap();
    let input = wait_input(&mut event_rx).await;
    assert_eq!(input.kind, InputKind::Tap);
    assert!((input.x - 0.3).abs() < 1e-6);
    assert!((input.y - 0.6).abs() < 1e-6);

    // Viewer close → Release + Idle.
    viewer.close(None).await.unwrap();
    assert_eq!(wait_release(&mut event_rx).await, info.session_id);
    for _ in 0..100 {
        if hub.get_device("host-1").unwrap().status == DeviceStatus::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(hub.get_device("host-1").unwrap().status, DeviceStatus::Idle);
    assert!(hub.list_sessions().is_empty());

    agent.abort();
    drop(video_tx);
}
