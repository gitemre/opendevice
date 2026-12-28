//! E2E: the wall aggregates two farm servers - one configured, one found by
//! the discovery beacon - and routes each preview to its device's own server.
//!
//! Two stub HTTP servers each list one device, two UDP beacon senders advertise
//! them on a private discovery port, and the real wall binary renders headless
//! in real time. The element tree must show both devices and the second
//! server's chip; each stub must see only its own device's preview request.

use std::{
    io::{Read, Write},
    net::{TcpListener, UdpSocket},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

const DEVICE_A: &str = r#"[{"id":"stub-alpha","name":"Stub Alpha","platform":"Android","model":null,"os_version":null,"serial":"a","status":"Idle","screen_width":1080,"screen_height":2400,"density_dpi":null,"battery_level":null,"temperature_celsius":null,"connected_at":0,"last_seen":0}]"#;
const DEVICE_B: &str = r#"[{"id":"stub-beta","name":"Stub Beta","platform":"Android","model":null,"os_version":null,"serial":"b","status":"Idle","screen_width":720,"screen_height":1280,"density_dpi":null,"battery_level":null,"temperature_celsius":null,"connected_at":0,"last_seen":0}]"#;

/// Serves `json` from `/api/devices` forever; every requested path (including
/// the wall's refused WebSocket upgrades) is recorded.
fn serve_devices(json: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&paths);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 2048];
                let Ok(read) = stream.read(&mut buffer) else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..read]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or_default()
                    .to_string();
                seen.lock().expect("paths lock").push(path.clone());
                // The device list answers; WebSocket upgrades are refused, so
                // the tile shows its placeholder but the request path proves
                // which server it dialed.
                let body = if path.starts_with("/api/devices") {
                    json
                } else {
                    ""
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            });
        }
    });
    (port, paths)
}

/// Sends one server's beacon to the wall's discovery port forever.
fn send_beacon(name: &'static str, server_port: u16, discovery_port: u16) {
    std::thread::spawn(move || {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("beacon socket");
        let message = format!(r#"{{"name":"{name}","port":{server_port},"version":1}}"#);
        loop {
            let _ = socket.send_to(message.as_bytes(), ("127.0.0.1", discovery_port));
            std::thread::sleep(Duration::from_millis(200));
        }
    });
}

/// A free UDP port for this run's discovery traffic.
fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .expect("udp bind")
        .local_addr()
        .expect("addr")
        .port()
}

#[test]
fn two_servers_merge_and_the_second_gets_a_server_chip() {
    let (port_a, paths_a) = serve_devices(DEVICE_A);
    let (port_b, paths_b) = serve_devices(DEVICE_B);
    let discovery_port = free_udp_port();
    send_beacon("alpha", port_a, discovery_port);
    send_beacon("beta", port_b, discovery_port);

    let tree = std::env::temp_dir().join(format!("farm-wall-multi-{}.json", std::process::id()));
    let status = Command::new(env!("CARGO_BIN_EXE_farm-wall"))
        .env("FARM_WALL_SERVER", format!("http://127.0.0.1:{port_a}"))
        .env("FARM_DISCOVERY_PORT", discovery_port.to_string())
        .args([
            "--realtime",
            "--fps",
            "30",
            "--frames",
            "180",
            "--size",
            "1280x800",
            "--tree",
            tree.to_str().expect("utf-8 tree path"),
        ])
        .status()
        .expect("run farm-wall");
    assert!(status.success(), "farm-wall exited with {status}");

    let json = std::fs::read_to_string(&tree).expect("tree written");
    let _ = std::fs::remove_file(&tree);
    for expected in ["Stub Alpha", "Stub Beta"] {
        assert!(json.contains(expected), "the tree lists {expected}");
    }
    assert!(
        json.contains("beta"),
        "the second server's chip is shown once two servers are known"
    );

    let paths_a = paths_a.lock().expect("paths lock").clone();
    let paths_b = paths_b.lock().expect("paths lock").clone();
    assert!(
        paths_a
            .iter()
            .any(|path| path.starts_with("/ws/stream") && path.contains("device_id=stub-alpha")),
        "server a controls the automatically focused alpha: {paths_a:?}"
    );
    assert!(
        paths_b
            .iter()
            .any(|path| path.starts_with("/ws/preview") && path.contains("device_id=stub-beta")),
        "server b opens beta's preview: {paths_b:?}"
    );
    assert!(
        !paths_b
            .iter()
            .any(|path| path.contains("device_id=stub-alpha")),
        "no cross-server previews: {paths_b:?}"
    );
}
