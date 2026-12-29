//! Integration tests for LAN `farm-server` mode and live hot-plug
//! attach/detach on both `LanRuntime` and `AgentRuntime`.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use device_farm_agent::{
    DeviceBackend, DeviceDescriptor, DeviceSession, FakeBackend, LanConfig, LanRuntime,
};
use device_farm_protocol::{
    Frame, Platform,
    types::{InputEvent, InputKind, Key},
};
use farm_server::state::Hub;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{connect_async, tungstenite::Message};

struct StubIosBackend {
    udid: String,
    name: String,
}

impl DeviceBackend for StubIosBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        DeviceDescriptor {
            stable_key: self.udid.clone(),
            name: self.name.clone(),
            platform: Platform::Ios,
            model: Some("iPhone17,1".to_string()),
            os_version: Some("27.0".to_string()),
            capabilities: vec!["screen".to_string(), "input".to_string()],
        }
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        let (out_tx, out_rx) = mpsc::channel(16);
        let (in_tx, mut in_rx) = mpsc::channel(16);
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let device_id = device_id.to_string();
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let _ = out_tx
                .send(Frame::StreamInfo(device_farm_protocol::StreamInfo {
                    device_id,
                    session_id,
                    screen_width: 1179,
                    screen_height: 2556,
                    codec: Some("hevc".to_string()),
                }))
                .await;
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    incoming = in_rx.recv() => {
                        if incoming.is_none() {
                            break;
                        }
                    }
                }
            }
        });
        DeviceSession {
            outbound: out_rx,
            inbound: in_tx,
            cancel: cancel_tx,
        }
    }
}

async fn spawn_farm_server() -> (SocketAddr, Arc<Hub>) {
    let hub = Arc::new(Hub::new());
    let app = farm_server::router(hub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind farm-server");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, hub)
}

async fn wait_until<F>(timeout: Duration, mut predicate: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition was not met within {timeout:?}");
}

#[tokio::test]
async fn ios_lan_control_prepares_hid_before_first_click_but_preview_does_not() {
    use device_farm_agent::ios::{IosBackend, IosCall, MockTransport};
    let (addr, hub) = spawn_farm_server().await;
    let config = LanConfig::from_server_url(&format!("http://{addr}"), None).unwrap();
    let mock = MockTransport::new();
    let backend = IosBackend::new(Arc::new(mock.clone())).await.unwrap();
    let runtime = LanRuntime::start(config, vec![Arc::new(backend)]).unwrap();
    wait_until(Duration::from_secs(3), || !hub.list_devices().is_empty()).await;
    let id = hub.list_devices()[0].id.clone();
    let (mut preview, _) = connect_async(format!("ws://{addr}/ws/preview?device_id={id}"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), preview.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!mock.calls().contains(&IosCall::OpenHid));
    let (mut viewer, _) = connect_async(format!("ws://{addr}/ws/stream?device_id={id}"))
        .await
        .unwrap();
    wait_until(Duration::from_secs(3), || {
        mock.calls().contains(&IosCall::OpenHid)
    })
    .await;
    assert!(
        !mock
            .calls()
            .iter()
            .any(|call| matches!(call, IosCall::Hid(_)))
    );
    for kind in [InputKind::Down, InputKind::Up] {
        viewer
            .send(Message::Binary(Frame::input(0.5, 0.5, kind).encode()))
            .await
            .unwrap();
    }
    wait_until(Duration::from_secs(3), || {
        mock.calls()
            .iter()
            .filter(|call| matches!(call, IosCall::Hid(_)))
            .count()
            == 2
    })
    .await;
    runtime.shutdown();
}

#[tokio::test]
async fn lan_runtime_registers_streams_controls_and_hotplugs_android_and_ios() {
    let (addr, hub) = spawn_farm_server().await;
    let base_url = format!("http://{addr}");
    let config = LanConfig::from_server_url(&base_url, None).expect("LAN config");

    // Start with one Android fake device.
    let fake: Arc<dyn DeviceBackend> = Arc::new(FakeBackend::new());
    let runtime = LanRuntime::start(config, vec![fake]).expect("start LanRuntime");

    wait_until(Duration::from_secs(3), || {
        hub.list_devices().iter().any(|d| d.id == "fake-0")
    })
    .await;

    // Hot-plug an iOS device while running alongside Android.
    let ios_backend: Arc<dyn DeviceBackend> = Arc::new(StubIosBackend {
        udid: "00008110-HOTPLUG".to_string(),
        name: "QA iPhone".to_string(),
    });
    let ios_id = runtime
        .attach_device(ios_backend)
        .expect("attach iOS device");
    assert_eq!(ios_id, "ios-00008110-HOTPLUG");

    wait_until(Duration::from_secs(3), || {
        let devices = hub.list_devices();
        devices.iter().any(|d| d.id == "fake-0")
            && devices
                .iter()
                .any(|d| d.id == "ios-00008110-HOTPLUG" && d.platform == Platform::Ios)
    })
    .await;

    // Connect a controlling viewer to `fake-0`, verify StreamInfo + input echo.
    let viewer_url = format!("ws://{addr}/ws/stream?device_id=fake-0");
    let (mut viewer, _) = connect_async(&viewer_url)
        .await
        .expect("connect viewer to fake-0");

    // Send a touch Down + Key Back and verify FakeBackend echoes them as logs.
    let touch = Frame::InputEvent(InputEvent {
        kind: InputKind::Down,
        pointer_id: 0,
        x: 0.5,
        y: 0.25,
    });
    viewer
        .send(Message::Binary(touch.encode()))
        .await
        .expect("send touch");
    viewer
        .send(Message::Binary(Frame::KeyEvent(Key::Back).encode()))
        .await
        .expect("send key");

    let mut saw_touch_log = false;
    let mut saw_key_log = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !(saw_touch_log && saw_key_log) {
        let Ok(Some(Ok(Message::Binary(bytes)))) =
            tokio::time::timeout(Duration::from_millis(500), viewer.next()).await
        else {
            continue;
        };
        if let Some(Frame::DeviceLog(line)) = Frame::decode(&bytes) {
            if line.contains("fake input Down") {
                saw_touch_log = true;
            }
            if line.contains("fake key Back") {
                saw_key_log = true;
            }
        }
    }
    assert!(saw_touch_log, "touch input did not reach LAN device agent");
    assert!(saw_key_log, "key input did not reach LAN device agent");

    // Unplug the iOS device via hot-plug detach; Android stays attached.
    assert!(runtime.detach_device_by_stable_key("00008110-HOTPLUG"));
    assert_eq!(runtime.attached_devices().len(), 1);
    assert_eq!(runtime.attached_devices()[0].0, "fake-0");

    runtime.shutdown();
}
