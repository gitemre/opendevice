//! Security and HEVC recording integration tests for `farm-server`.

use std::{net::SocketAddr, sync::Arc};

use axum::http::StatusCode;
use device_farm_protocol::frame::VideoNal;
use farm_server::{
    recordings::{RecordingMeta, RecordingStore},
    router,
    state::Hub,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn spawn(hub: Arc<Hub>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(hub)).await;
    });
    addr
}

async fn raw_http_bytes(addr: SocketAddr, request: &str) -> Vec<u8> {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.expect("read");
    out
}

async fn raw_http(addr: SocketAddr, request: &str) -> String {
    String::from_utf8_lossy(&raw_http_bytes(addr, request).await).into_owned()
}

/// Sends an HTTP/1.1 request and reads until the end of response headers
/// (`\r\n\r\n`) without waiting for the server to close a keep-alive socket.
async fn raw_http_head(addr: SocketAddr, request: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).await.expect("read");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test]
async fn auth_token_protects_api_and_ws_while_allowing_health() {
    let hub = Arc::new(Hub::new().with_auth_token(Some("top-secret-token".to_string())));
    let addr = spawn(hub).await;

    // /health stays accessible without auth.
    let health = raw_http(
        addr,
        &format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");

    // /api/devices without token -> 401.
    let unauth = raw_http(
        addr,
        &format!("GET /api/devices HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(
        unauth.starts_with(&format!("HTTP/1.1 {}", StatusCode::UNAUTHORIZED.as_u16())),
        "{unauth}"
    );

    // /api/devices with wrong token -> 401.
    let wrong = raw_http(
        addr,
        &format!(
            "GET /api/devices HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer nope\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(wrong.starts_with("HTTP/1.1 401"), "{wrong}");

    // /api/devices with valid Bearer token -> 200.
    let bearer_ok = raw_http(
        addr,
        &format!(
            "GET /api/devices HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer top-secret-token\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(bearer_ok.starts_with("HTTP/1.1 200"), "{bearer_ok}");

    // /api/devices with ?token=... query param -> 200.
    let query_ok = raw_http(
        addr,
        &format!(
            "GET /api/devices?token=top-secret-token HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(query_ok.starts_with("HTTP/1.1 200"), "{query_ok}");
}

#[tokio::test]
async fn default_cors_allows_loopback_and_rejects_external_origin() {
    let addr = spawn(Arc::new(Hub::new())).await;

    let loopback = raw_http(
        addr,
        &format!(
            "GET /api/devices HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://localhost:3000\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        loopback
            .to_ascii_lowercase()
            .contains("access-control-allow-origin: http://localhost:3000"),
        "{loopback}"
    );

    let external = raw_http(
        addr,
        &format!(
            "GET /api/devices HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        !external
            .to_ascii_lowercase()
            .contains("access-control-allow-origin:"),
        "external origin must not receive CORS allow header: {external}"
    );
}

#[tokio::test]
async fn hevc_recording_writes_h265_without_double_start_code_and_serves_video_h265() {
    let dir = std::env::temp_dir().join(format!("landevicefarm-hevc-rec-{}", uuid::Uuid::new_v4()));
    let store = Arc::new(RecordingStore::new(&dir).expect("store"));

    let mut rec = store
        .create(
            "hevc-session-1",
            &RecordingMeta {
                device_id: "ios-1".to_string(),
                device_name: "iPhone 16".to_string(),
                session_id: "hevc-session-1".to_string(),
                started_at: 1_700_000_000_000,
                codec: Some("hevc".to_string()),
            },
        )
        .await
        .expect("create hevc recording");

    let annexb_au = vec![0, 0, 0, 1, 0x40, 0x01, 0xAA, 0xBB];
    rec.write_nal(&VideoNal {
        data: annexb_au.clone(),
        pts_us: 0,
        is_keyframe: true,
    })
    .await
    .expect("write");
    rec.flush().await.expect("flush");
    let path = rec.path().to_path_buf();
    drop(rec);

    assert_eq!(path.extension().and_then(|e| e.to_str()), Some("h265"));
    assert_eq!(
        std::fs::read(&path).expect("read back"),
        annexb_au,
        "Annex-B HEVC access unit must not get a duplicate start code"
    );

    let list = store.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].codec.as_deref(), Some("hevc"));

    let addr = spawn(Arc::new(Hub::new().with_recordings(store.clone()))).await;
    let resp = raw_http(
        addr,
        &format!(
            "GET /api/recordings/hevc-session-1 HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(
        resp.to_ascii_lowercase()
            .contains("content-type: video/h265"),
        "{resp}"
    );
    assert!(resp.contains("filename=\"hevc-session-1.h265\""), "{resp}");

    assert!(store.delete("hevc-session-1").expect("delete"));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn lan_sharing_gate_allows_loopback_and_blocks_remote_peers_when_disabled() {
    use axum::{extract::ConnectInfo, middleware};

    let hub = Arc::new(Hub::new().with_lan_shared(false));

    // Bind two listeners: one simulating a non-loopback peer via ConnectInfo
    // and one real loopback listener using `into_make_service_with_connect_info`.
    let remote_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_port = remote_listener.local_addr().unwrap();
    let remote_hub = hub.clone();
    let remote_app = farm_server::router(remote_hub).layer(middleware::from_fn(
        |mut req: axum::extract::Request, next: middleware::Next| async move {
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 55], 54321))));
            next.run(req).await
        },
    ));
    tokio::spawn(async move {
        let _ = axum::serve(remote_listener, remote_app).await;
    });

    let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_port = local_listener.local_addr().unwrap();
    let local_app =
        farm_server::router(hub.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        let _ = axum::serve(local_listener, local_app).await;
    });

    // Remote client blocked when LAN sharing is off.
    let resp = raw_http(
        remote_port,
        &format!("GET /api/devices HTTP/1.1\r\nHost: {remote_port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");

    // Remote client cannot toggle sharing.
    let body = r#"{"shared":true}"#;
    let resp = raw_http(
        remote_port,
        &format!(
            "POST /api/sharing HTTP/1.1\r\nHost: {remote_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");

    // Localhost client reads /api/sharing and enables LAN sharing.
    let resp = raw_http(
        local_port,
        &format!("GET /api/sharing HTTP/1.1\r\nHost: {local_port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains(r#""shared":false"#), "{resp}");

    let resp = raw_http(
        local_port,
        &format!(
            "POST /api/sharing HTTP/1.1\r\nHost: {local_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains(r#""shared":true"#), "{resp}");
    assert!(hub.lan_shared());

    // Remote client now succeeds.
    let resp = raw_http(
        remote_port,
        &format!("GET /api/devices HTTP/1.1\r\nHost: {remote_port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
}

#[tokio::test]
async fn dns_rebinding_host_header_is_rejected() {
    let addr = spawn(Arc::new(Hub::new().with_lan_shared(false))).await;

    let evil = raw_http(
        addr,
        "GET /api/devices HTTP/1.1\r\nHost: evil-rebind.example:8080\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        evil.starts_with("HTTP/1.1 403"),
        "external Host header must be rejected with 403: {evil}"
    );

    let local = raw_http(
        addr,
        &format!("GET /api/devices HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n", addr.port()),
    )
    .await;
    assert!(local.starts_with("HTTP/1.1 200"), "{local}");
}

#[tokio::test]
async fn local_token_blocks_unauthenticated_loopback_while_allowing_lan_when_shared() {
    use axum::{extract::ConnectInfo, middleware};

    let hub = Arc::new(
        Hub::new()
            .with_lan_shared(true)
            .with_local_token(Some("per-launch-secret".to_string())),
    );

    let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    let local_app =
        farm_server::router(hub.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        let _ = axum::serve(local_listener, local_app).await;
    });

    let remote_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_addr = remote_listener.local_addr().unwrap();
    let remote_app = farm_server::router(hub.clone()).layer(middleware::from_fn(
        |mut req: axum::extract::Request, next: middleware::Next| async move {
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 77], 55555))));
            next.run(req).await
        },
    ));
    tokio::spawn(async move {
        let _ = axum::serve(remote_listener, remote_app).await;
    });

    // Loopback without local_token -> 401 (stops browser/DNS rebinding attacks).
    let unauth_local = raw_http(
        local_addr,
        &format!("GET /api/devices HTTP/1.1\r\nHost: {local_addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(unauth_local.starts_with("HTTP/1.1 401"), "{unauth_local}");

    // Loopback with local_token -> 200.
    let auth_local = raw_http(
        local_addr,
        &format!(
            "GET /api/devices HTTP/1.1\r\nHost: {local_addr}\r\nAuthorization: Bearer per-launch-secret\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(auth_local.starts_with("HTTP/1.1 200"), "{auth_local}");

    // Remote LAN teammate can view devices when LAN sharing is enabled...
    let lan_read = raw_http(
        remote_addr,
        &format!("GET /api/devices HTTP/1.1\r\nHost: 192.168.1.10:{}\r\nConnection: close\r\n\r\n", remote_addr.port()),
    )
    .await;
    assert!(lan_read.starts_with("HTTP/1.1 200"), "{lan_read}");

    // ...but cannot install arbitrary packages over LAN without FARM_AUTH_TOKEN / FARM_ALLOW_LAN_INSTALL.
    let lan_install = raw_http(
        remote_addr,
        &format!(
            "POST /api/devices/dev-1/install HTTP/1.1\r\nHost: 192.168.1.10:{}\r\nX-Filename: evil.apk\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest",
            remote_addr.port()
        ),
    )
    .await;
    assert!(
        lan_install.starts_with("HTTP/1.1 403"),
        "unauthenticated LAN install must be blocked with 403: {lan_install}"
    );

    // ...and cannot register a spoofed remote agent on /ws/devices without opt-in.
    let lan_agent = raw_http_head(
        remote_addr,
        &format!(
            "GET /ws/devices HTTP/1.1\r\nHost: 192.168.1.10:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            remote_addr.port()
        ),
    )
    .await;
    assert!(
        lan_agent.starts_with("HTTP/1.1 403"),
        "remote /ws/devices without auth or opt-in must be rejected: {lan_agent}"
    );
}

#[tokio::test]
async fn cross_origin_websocket_upgrades_are_rejected() {
    let addr = spawn(Arc::new(Hub::new())).await;

    // Cross-site browser Origin on /ws/stream -> 403 (blocks CSWSH).
    let evil_stream = raw_http_head(
        addr,
        &format!(
            "GET /ws/stream?device_id=dev-1 HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ),
    )
    .await;
    assert!(
        evil_stream.starts_with("HTTP/1.1 403"),
        "cross-origin WS stream must be rejected: {evil_stream}"
    );

    // ANY browser Origin (even localhost) on /ws/devices -> 403.
    let browser_device = raw_http_head(
        addr,
        &format!(
            "GET /ws/devices HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://localhost:3000\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ),
    )
    .await;
    assert!(
        browser_device.starts_with("HTTP/1.1 403"),
        "browser Origin on /ws/devices must be rejected: {browser_device}"
    );
}
