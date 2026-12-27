use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use device_farm_agent::{
    AdminServer, AgentConfig, AgentError, AgentRuntime, DeviceBackend, DeviceDescriptor,
    DeviceSession, FakeBackend, admin_cli, keystore::load_or_create_keypair_with,
    secret_store::SecretStore,
};
use device_farm_protocol::wan::{
    SCOPE_CONTROL, WAN_PROTOCOL_VERSION, WanControl, decode_wan_control, encode_wan_control,
};
use device_farm_security::{
    DeviceKeypair, EncryptedChannel, EphemeralSecret, HandshakeTranscript,
    agent_proof as compute_agent_proof, browser_proof as compute_browser_proof,
    canonicalize_pairing_code, decode_hex_exact, derive_session_keys, hex_encode,
    pairing_code_hash, random_bytes, transcript_hash, verify_proof,
};
use farm_relay::{RelayConfig, new_state, router};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const TOKEN: &str = "test-enrollment-token";
const STABLE_KEY: &str = "fake-0";

fn temp_data_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "device-farm-agent-admin-{label}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn agent_config(relay_url: String, data_dir: PathBuf) -> AgentConfig {
    let mut config = AgentConfig::new(relay_url, TOKEN, data_dir);
    config.reconnect_initial = Duration::from_millis(25);
    config.reconnect_max = Duration::from_millis(100);
    config.secret_store = Arc::new(FileOnlyStore);
    config
}

/// Keeps integration tests on the file keystore: never touches the real OS
/// keychain of the machine running the tests.
struct FileOnlyStore;

impl SecretStore for FileOnlyStore {
    fn load(&self, _account: &str) -> Result<Option<Vec<u8>>, AgentError> {
        Err(AgentError::Internal(
            "integration tests use the file keystore".to_string(),
        ))
    }

    fn store(&self, _account: &str, _secret: &[u8]) -> Result<(), AgentError> {
        Err(AgentError::Internal(
            "integration tests use the file keystore".to_string(),
        ))
    }

    fn delete(&self, _account: &str) -> Result<(), AgentError> {
        Err(AgentError::Internal(
            "integration tests use the file keystore".to_string(),
        ))
    }
}

fn load_or_create_keypair(data_dir: &Path, stable_key: &str) -> Result<DeviceKeypair, AgentError> {
    load_or_create_keypair_with(&FileOnlyStore, data_dir, stable_key)
}

struct TestRelay {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for TestRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_relay() -> TestRelay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = new_state(RelayConfig::new(TOKEN));
    let task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    TestRelay { addr, task }
}

async fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration, description: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {description}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn start_admin_on_relay(
    relay: &TestRelay,
    data_dir: PathBuf,
) -> (Arc<AgentRuntime>, AdminServer) {
    let runtime = Arc::new(
        AgentRuntime::start(
            agent_config(format!("ws://{}", relay.addr), data_dir),
            vec![Arc::new(FakeBackend::new())],
        )
        .unwrap(),
    );
    wait_until(
        || runtime.snapshot().devices.iter().any(|d| d.relay_connected),
        Duration::from_secs(3),
        "agent relay connection",
    )
    .await;
    let admin = runtime
        .start_admin("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    (runtime, admin)
}

async fn start_offline_admin(label: &str) -> (Arc<AgentRuntime>, AdminServer) {
    start_offline_admin_with_backend(label, Arc::new(FakeBackend::new())).await
}

async fn start_offline_admin_with_backend(
    label: &str,
    backend: Arc<dyn DeviceBackend>,
) -> (Arc<AgentRuntime>, AdminServer) {
    let data_dir = temp_data_dir(label);
    let mut config = agent_config("ws://127.0.0.1:1".to_string(), data_dir);
    config.reconnect_initial = Duration::from_millis(25);
    config.reconnect_max = Duration::from_millis(50);
    let runtime = Arc::new(AgentRuntime::start(config, vec![backend]).unwrap());
    let admin = runtime
        .start_admin("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    (runtime, admin)
}

struct InstallRecord {
    path: PathBuf,
    started: Instant,
    ended: Instant,
}

/// Backend that records install calls so tests can assert the path and that
/// concurrent installs never overlap.
#[derive(Clone)]
struct RecordingBackend {
    installs: Arc<Mutex<Vec<InstallRecord>>>,
    starts: Arc<AtomicUsize>,
    delay: Duration,
    fail: bool,
}

impl RecordingBackend {
    fn new(delay: Duration, fail: bool) -> Self {
        Self {
            installs: Arc::default(),
            starts: Arc::default(),
            delay,
            fail,
        }
    }

    fn records(&self) -> Vec<(PathBuf, Instant, Instant)> {
        self.installs
            .lock()
            .unwrap()
            .iter()
            .map(|record| (record.path.clone(), record.started, record.ended))
            .collect()
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }
}

impl DeviceBackend for RecordingBackend {
    fn descriptor(&self) -> DeviceDescriptor {
        FakeBackend::new().descriptor()
    }

    fn start_session(&self, device_id: &str, session_id: &str) -> DeviceSession {
        FakeBackend::new().start_session(device_id, session_id)
    }

    fn install_apk(&self, apk_path: &Path) -> Result<(), AgentError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        let ended = Instant::now();
        self.installs.lock().unwrap().push(InstallRecord {
            path: apk_path.to_path_buf(),
            started,
            ended,
        });
        if self.fail {
            return Err(AgentError::Internal(
                "adb install failed (exit status 1): Failure [INSTALL_FAILED_INVALID_APK]"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

fn temp_apk(label: &str) -> PathBuf {
    let dir = temp_data_dir(label);
    let path = dir.join("app.apk");
    std::fs::write(&path, b"fake apk").unwrap();
    path
}

fn install_body(path: &Path) -> String {
    serde_json::json!({ "apk_path": path.display().to_string() }).to_string()
}

async fn post_install(addr: SocketAddr, token: &str, device_id: &str, body: &str) -> HttpResponse {
    post_json(
        addr,
        &format!("/api/devices/{device_id}/install"),
        token,
        body,
    )
    .await
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

impl HttpResponse {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|err| panic!("response body is not JSON ({err}): {:?}", self.body))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

fn decode_chunked(mut input: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    while let Some(line_end) = input.windows(2).position(|w| w == b"\r\n") {
        let size_line = std::str::from_utf8(&input[..line_end]).unwrap();
        let size = usize::from_str_radix(size_line.split(';').next().unwrap().trim(), 16).unwrap();
        input = &input[line_end + 2..];
        if size == 0 {
            break;
        }
        output.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    output
}

fn parse_http_response(raw: &[u8]) -> HttpResponse {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let mut body = raw[split + 4..].to_vec();
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        body = decode_chunked(&body);
    }
    HttpResponse {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut raw_request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        raw_request.push_str(&format!("Host: {addr}\r\n"));
    }
    for (name, value) in headers {
        raw_request.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        raw_request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    raw_request.push_str("\r\n");
    raw_request.push_str(body);
    stream.write_all(raw_request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    parse_http_response(&raw)
}

async fn get_api(addr: SocketAddr, path: &str, token: Option<&str>) -> HttpResponse {
    let host = addr.to_string();
    let mut headers = vec![("Host", host.as_str())];
    if let Some(token) = token {
        headers.push(("X-Admin-Token", token));
    }
    request(addr, "GET", path, &headers, "").await
}

async fn post_json(addr: SocketAddr, path: &str, token: &str, body: &str) -> HttpResponse {
    let host = addr.to_string();
    request(
        addr,
        "POST",
        path,
        &[
            ("Host", host.as_str()),
            ("X-Admin-Token", token),
            ("Content-Type", "application/json"),
        ],
        body,
    )
    .await
}

async fn status_json(addr: SocketAddr, token: &str) -> serde_json::Value {
    let response = get_api(addr, "/api/status", Some(token)).await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    response.json()
}

fn device_id(runtime: &AgentRuntime) -> String {
    runtime.snapshot().devices[0].device_id.clone()
}

async fn connect_client(addr: SocketAddr) -> Ws {
    let (ws, _) = connect_async(format!("ws://{addr}/ws/client"))
        .await
        .unwrap();
    ws
}

async fn send_control(ws: &mut Ws, message: &WanControl) {
    let text = String::from_utf8(encode_wan_control(message).unwrap()).unwrap();
    ws.send(Message::Text(text)).await.unwrap();
}

async fn recv_control(ws: &mut Ws, timeout: Duration) -> WanControl {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(remaining > Duration::ZERO, "timed out waiting for control");
        let message = tokio::time::timeout(remaining, ws.next())
            .await
            .expect("timed out waiting for control")
            .expect("socket closed while waiting for control")
            .expect("websocket error while waiting for control");
        match message {
            Message::Text(text) => {
                return decode_wan_control(text.as_bytes()).expect("valid wan control message");
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected message while waiting for control: {other:?}"),
        }
    }
}

struct BrowserClient {
    _ws: Ws,
    _channel: EncryptedChannel,
    session_id: String,
}

async fn claim_and_handshake(
    addr: SocketAddr,
    device_id: &str,
    code_display: &str,
    expected_scope: u8,
    expected_device_public_key: &str,
) -> BrowserClient {
    let canonical = canonicalize_pairing_code(code_display).expect("canonical code");
    let code_hash = pairing_code_hash(device_id, &canonical).expect("code hash");
    let mut ws = connect_client(addr).await;
    send_control(
        &mut ws,
        &WanControl::Claim {
            device_id: device_id.to_string(),
            code_hash: hex_encode(&code_hash),
        },
    )
    .await;

    let accepted = recv_control(&mut ws, Duration::from_secs(2)).await;
    let (session_id, permissions, device_public_key_hex) = match accepted {
        WanControl::ClaimAccepted {
            session_id,
            device_id: accepted_device_id,
            permissions,
            device_public_key,
        } => {
            assert_eq!(accepted_device_id, device_id);
            (session_id, permissions, device_public_key)
        }
        other => panic!("expected ClaimAccepted, got {other:?}"),
    };
    assert_eq!(permissions, expected_scope);
    assert_eq!(device_public_key_hex, expected_device_public_key);

    let device_public_key =
        decode_hex_exact::<32>(&device_public_key_hex).expect("device public key hex");
    let session_id_bytes = decode_hex_exact::<16>(&session_id).expect("session id hex");

    let browser_ephemeral = EphemeralSecret::generate();
    let browser_public_key = browser_ephemeral.public_key_bytes();
    let browser_nonce = random_bytes::<32>();
    send_control(
        &mut ws,
        &WanControl::BrowserHello {
            session_id: session_id.clone(),
            ephemeral_public_key: hex_encode(&browser_public_key),
            nonce: hex_encode(&browser_nonce),
        },
    )
    .await;

    let hello = recv_control(&mut ws, Duration::from_secs(2)).await;
    let (agent_public_key_hex, agent_nonce_hex, proof_hex) = match hello {
        WanControl::AgentHello {
            session_id: hello_session_id,
            ephemeral_public_key,
            nonce,
            proof,
        } => {
            assert_eq!(hello_session_id, session_id);
            (ephemeral_public_key, nonce, proof)
        }
        other => panic!("expected AgentHello, got {other:?}"),
    };
    let agent_public_key =
        decode_hex_exact::<65>(&agent_public_key_hex).expect("agent ephemeral key hex");
    let agent_nonce = decode_hex_exact::<32>(&agent_nonce_hex).expect("agent nonce hex");
    let agent_proof_bytes = decode_hex_exact::<32>(&proof_hex).expect("agent proof hex");

    let shared_secret = browser_ephemeral
        .shared_secret(&agent_public_key)
        .expect("shared secret");
    let transcript = HandshakeTranscript {
        version: WAN_PROTOCOL_VERSION,
        session_id: session_id_bytes,
        device_id: device_id.to_string(),
        permissions,
        device_public_key,
        browser_public_key,
        agent_public_key,
        browser_nonce,
        agent_nonce,
    };
    let keys = derive_session_keys(&shared_secret, &canonical, &transcript).expect("session keys");
    let hash = transcript_hash(&transcript);
    let expected_agent_proof = compute_agent_proof(&keys.auth, &hash);
    assert!(
        verify_proof(&expected_agent_proof, &agent_proof_bytes),
        "agent proof did not verify"
    );
    let browser_proof = compute_browser_proof(&keys.auth, &hash);
    send_control(
        &mut ws,
        &WanControl::BrowserFinish {
            session_id: session_id.clone(),
            proof: hex_encode(&browser_proof),
        },
    )
    .await;

    BrowserClient {
        _ws: ws,
        _channel: EncryptedChannel::new_browser(&keys),
        session_id,
    }
}

#[tokio::test]
async fn admin_requires_token_and_validates_host_and_origin() {
    let relay = start_relay().await;
    let (_runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("auth")).await;
    let addr = admin.addr;
    assert_eq!(admin.token.len(), 64);
    assert!(admin.token.bytes().all(|b| b.is_ascii_hexdigit()));

    let no_token = get_api(addr, "/api/status", None).await;
    assert_eq!(no_token.status, 401);
    assert_eq!(
        no_token.json(),
        serde_json::json!({"error": "unauthorized"})
    );

    let wrong_token = get_api(addr, "/api/status", Some("wrong")).await;
    assert_eq!(wrong_token.status, 401);
    assert_eq!(
        wrong_token.json(),
        serde_json::json!({"error": "unauthorized"})
    );

    let host = addr.to_string();
    let bad_host = request(
        addr,
        "GET",
        "/api/status",
        &[
            ("Host", "evil.example"),
            ("X-Admin-Token", admin.token.as_str()),
        ],
        "",
    )
    .await;
    assert_eq!(bad_host.status, 403);

    let bad_host_index = request(addr, "GET", "/", &[("Host", "evil.example:80")], "").await;
    assert_eq!(bad_host_index.status, 403);

    // The port may only be omitted when the bound port is the HTTP default.
    let missing_port = request(
        addr,
        "GET",
        "/api/status",
        &[
            ("Host", "127.0.0.1"),
            ("X-Admin-Token", admin.token.as_str()),
        ],
        "",
    )
    .await;
    assert_eq!(missing_port.status, 403);

    let bad_origin = request(
        addr,
        "GET",
        "/api/status",
        &[
            ("Host", host.as_str()),
            ("Origin", "http://evil.example"),
            ("X-Admin-Token", admin.token.as_str()),
        ],
        "",
    )
    .await;
    assert_eq!(bad_origin.status, 403);

    let local_origin = format!("http://localhost:{}", addr.port());
    let local_host = format!("localhost:{}", addr.port());
    let allowed = request(
        addr,
        "GET",
        "/api/status",
        &[
            ("Host", local_host.as_str()),
            ("Origin", local_origin.as_str()),
            ("X-Admin-Token", admin.token.as_str()),
        ],
        "",
    )
    .await;
    assert_eq!(allowed.status, 200, "body: {}", allowed.body);
}

#[tokio::test]
async fn admin_status_lists_fake_device() {
    let relay = start_relay().await;
    let (runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("status")).await;
    let snapshot = status_json(admin.addr, &admin.token).await;
    assert_eq!(snapshot["relay_url"], format!("ws://{}", relay.addr));
    let devices = snapshot["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["device_id"], device_id(&runtime));
    assert_eq!(devices[0]["name"], "Fake Phone");
    assert_eq!(devices[0]["relay_connected"], true);
    assert!(devices[0]["pending_offer_expires_at_ms"].is_null());
    assert!(devices[0]["active_session"].is_null());
}

#[tokio::test]
async fn admin_api_responses_include_nosniff_and_json_content_type() {
    let relay = start_relay().await;
    let (_runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("api-headers")).await;

    let status = get_api(admin.addr, "/api/status", Some(&admin.token)).await;
    assert_eq!(status.status, 200, "body: {}", status.body);
    assert_eq!(status.header("x-content-type-options"), Some("nosniff"));
    assert!(
        status
            .header("content-type")
            .is_some_and(|value| value.starts_with("application/json")),
        "content-type was {:?}",
        status.header("content-type")
    );

    // Auth failures are JSON too and carry the same nosniff header.
    let unauthorized = get_api(admin.addr, "/api/status", None).await;
    assert_eq!(unauthorized.status, 401);
    assert_eq!(
        unauthorized.header("x-content-type-options"),
        Some("nosniff")
    );
    assert!(
        unauthorized
            .header("content-type")
            .is_some_and(|value| value.starts_with("application/json")),
        "content-type was {:?}",
        unauthorized.header("content-type")
    );
}

#[tokio::test]
async fn admin_issues_grouped_pairing_code() {
    let relay = start_relay().await;
    let (runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("code")).await;
    let device_id = device_id(&runtime);
    let path = format!("/api/devices/{device_id}/codes");

    let before = now_ms();
    let response = post_json(admin.addr, &path, &admin.token, r#"{"scope":"control"}"#).await;
    let after = now_ms();
    assert_eq!(response.status, 201, "body: {}", response.body);
    let issued = response.json();
    assert_eq!(issued["device_id"], device_id);
    assert_eq!(issued["scope"], "control");
    let code = issued["code"].as_str().unwrap();
    assert_eq!(code.len(), 19);
    assert_eq!(code.matches('-').count(), 3);
    assert!(
        code.bytes()
            .filter(|b| *b != b'-')
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
    );
    let expires_at_ms = issued["expires_at_ms"].as_u64().unwrap();
    assert!(expires_at_ms >= before + 120_000);
    assert!(expires_at_ms <= after + 120_000);

    let snapshot = status_json(admin.addr, &admin.token).await;
    assert_eq!(
        snapshot["devices"][0]["pending_offer_expires_at_ms"],
        expires_at_ms
    );
}

#[tokio::test]
async fn admin_issues_view_code_with_custom_ttl() {
    let relay = start_relay().await;
    let (runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("view-code")).await;
    let device_id = device_id(&runtime);
    let path = format!("/api/devices/{device_id}/codes");
    let before = now_ms();
    let response = post_json(
        admin.addr,
        &path,
        &admin.token,
        r#"{"scope":"view","ttl_secs":30}"#,
    )
    .await;
    assert_eq!(response.status, 201, "body: {}", response.body);
    let issued = response.json();
    assert_eq!(issued["scope"], "view");
    let expires_at_ms = issued["expires_at_ms"].as_u64().unwrap();
    assert!(expires_at_ms >= before + 30_000);
    assert!(expires_at_ms <= now_ms() + 30_000);
}

#[tokio::test]
async fn admin_rejects_invalid_code_requests() {
    let relay = start_relay().await;
    let (runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("invalid")).await;
    let device_id = device_id(&runtime);
    let path = format!("/api/devices/{device_id}/codes");

    for body in [
        r#"{"scope":"admin"}"#,
        r#"{"scope":"view","ttl_secs":0}"#,
        r#"{"scope":"view","ttl_secs":301}"#,
        r#"{"scope":"view","ttl_secs":-1}"#,
        r#"{}"#,
        "{",
        "",
    ] {
        let response = post_json(admin.addr, &path, &admin.token, body).await;
        assert_eq!(response.status, 400, "body {body:?}: {}", response.body);
        assert!(response.json()["error"].is_string());
    }
}

#[tokio::test]
async fn admin_unknown_device_returns_404() {
    let relay = start_relay().await;
    let (_runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("unknown")).await;

    let codes = post_json(
        admin.addr,
        "/api/devices/aaaaaaaaaaaaaaaa/codes",
        &admin.token,
        r#"{"scope":"view"}"#,
    )
    .await;
    assert_eq!(codes.status, 404);
    assert!(codes.json()["error"].is_string());

    let revoke = post_json(
        admin.addr,
        "/api/devices/aaaaaaaaaaaaaaaa/revoke",
        &admin.token,
        "",
    )
    .await;
    assert_eq!(revoke.status, 404);
    assert!(revoke.json()["error"].is_string());
}

#[tokio::test]
async fn admin_codes_returns_503_when_relay_offline() {
    let (runtime, admin) = start_offline_admin("offline").await;
    wait_until(
        || !runtime.snapshot().devices[0].relay_connected,
        Duration::from_secs(1),
        "offline snapshot",
    )
    .await;
    let device_id = device_id(&runtime);
    let response = post_json(
        admin.addr,
        &format!("/api/devices/{device_id}/codes"),
        &admin.token,
        r#"{"scope":"control"}"#,
    )
    .await;
    assert_eq!(response.status, 503, "body: {}", response.body);
    assert!(response.json()["error"].is_string());
}

#[tokio::test]
async fn admin_revoke_clears_pending_offer_and_ends_active_session() {
    let relay = start_relay().await;
    let data_dir = temp_data_dir("revoke");
    let (runtime, admin) = start_admin_on_relay(&relay, data_dir.clone()).await;
    let device_id = device_id(&runtime);
    let codes_path = format!("/api/devices/{device_id}/codes");
    let revoke_path = format!("/api/devices/{device_id}/revoke");

    // Revoke a pending offer.
    let issued = post_json(admin.addr, &codes_path, &admin.token, r#"{"scope":"view"}"#)
        .await
        .json();
    assert!(issued["code"].is_string());
    assert!(
        status_json(admin.addr, &admin.token).await["devices"][0]["pending_offer_expires_at_ms"]
            .is_u64()
    );
    let revoked = post_json(admin.addr, &revoke_path, &admin.token, "").await;
    assert_eq!(revoked.status, 200, "body: {}", revoked.body);
    assert_eq!(revoked.json(), serde_json::json!({"revoked": true}));
    let snapshot = status_json(admin.addr, &admin.token).await;
    assert!(snapshot["devices"][0]["pending_offer_expires_at_ms"].is_null());

    // Establish an active session through a real claim and handshake.
    let issued = post_json(
        admin.addr,
        &codes_path,
        &admin.token,
        r#"{"scope":"control"}"#,
    )
    .await
    .json();
    let code = issued["code"].as_str().unwrap().to_string();
    let keypair = load_or_create_keypair(&data_dir, STABLE_KEY).unwrap();
    let expected_public_key = hex_encode(&keypair.public_key());
    let client = claim_and_handshake(
        relay.addr,
        &device_id,
        &code,
        SCOPE_CONTROL,
        &expected_public_key,
    )
    .await;

    wait_until(
        || {
            runtime.snapshot().devices[0]
                .active_session
                .as_ref()
                .is_some_and(|active| active.session_id == client.session_id)
        },
        Duration::from_secs(2),
        "active session",
    )
    .await;
    let snapshot = status_json(admin.addr, &admin.token).await;
    assert_eq!(
        snapshot["devices"][0]["active_session"]["session_id"],
        client.session_id
    );
    assert_eq!(snapshot["devices"][0]["active_session"]["scope"], "control");

    // A view code is allowed while a control session runs: it is the
    // read-only monitor role, not a second primary.
    let monitor = post_json(admin.addr, &codes_path, &admin.token, r#"{"scope":"view"}"#).await;
    assert_eq!(monitor.status, 201, "body: {}", monitor.body);
    assert_eq!(monitor.json()["scope"], "view");

    // A second primary is still busy while a session is active.
    let busy = post_json(
        admin.addr,
        &codes_path,
        &admin.token,
        r#"{"scope":"control"}"#,
    )
    .await;
    assert_eq!(busy.status, 409, "body: {}", busy.body);
    assert!(busy.json()["error"].is_string());

    let revoked = post_json(admin.addr, &revoke_path, &admin.token, "").await;
    assert_eq!(revoked.status, 200, "body: {}", revoked.body);
    assert_eq!(revoked.json(), serde_json::json!({"revoked": true}));
    wait_until(
        || runtime.snapshot().devices[0].active_session.is_none(),
        Duration::from_secs(2),
        "active session cleared",
    )
    .await;
    let snapshot = status_json(admin.addr, &admin.token).await;
    assert!(snapshot["devices"][0]["active_session"].is_null());
    assert!(snapshot["devices"][0]["pending_offer_expires_at_ms"].is_null());
}

#[tokio::test]
async fn admin_rejects_non_loopback_bind() {
    let relay = start_relay().await;
    let runtime = Arc::new(
        AgentRuntime::start(
            agent_config(
                format!("ws://{}", relay.addr),
                temp_data_dir("non-loopback"),
            ),
            vec![Arc::new(FakeBackend::new())],
        )
        .unwrap(),
    );
    for bind in ["0.0.0.0:0", "[::1]:0"] {
        let result = runtime.start_admin(bind.parse().unwrap()).await;
        assert!(
            matches!(result, Err(AgentError::Internal(_))),
            "bind {bind} should be rejected"
        );
    }
}

#[tokio::test]
async fn admin_index_describes_the_api_without_html_or_js() {
    let relay = start_relay().await;
    let (_runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("index")).await;

    let index = request(admin.addr, "GET", "/", &[], "").await;
    assert_eq!(index.status, 200);
    assert!(
        index
            .header("content-type")
            .is_some_and(|v| v.starts_with("text/plain")),
        "content-type was {:?}",
        index.header("content-type")
    );
    assert_eq!(index.header("x-content-type-options"), Some("nosniff"));
    let lower = index.body.to_ascii_lowercase();
    for forbidden in ["<html", "<script", "<style", "admin.js", "onclick="] {
        assert!(
            !lower.contains(forbidden),
            "index must not contain {forbidden:?}: {}",
            index.body
        );
    }
    assert!(index.body.contains("/api/status"));
    assert!(index.body.contains("X-Admin-Token"));
    assert!(index.body.contains("device-farm-agent admin --url"));

    // The retired browser assets are gone.
    let script = request(admin.addr, "GET", "/admin.js", &[], "").await;
    assert_eq!(script.status, 404);
    assert!(script.json()["error"].is_string());
}

#[tokio::test]
async fn admin_install_requires_token() {
    let (runtime, admin) = start_offline_admin("install-auth").await;
    let device_id = device_id(&runtime);
    let apk = temp_apk("install-auth-apk");
    let host = admin.addr.to_string();
    let response = request(
        admin.addr,
        "POST",
        &format!("/api/devices/{device_id}/install"),
        &[
            ("Host", host.as_str()),
            ("Content-Type", "application/json"),
        ],
        &install_body(&apk),
    )
    .await;
    assert_eq!(response.status, 401);
    assert_eq!(
        response.json(),
        serde_json::json!({"error": "unauthorized"})
    );
}

#[tokio::test]
async fn admin_install_returns_501_when_backend_does_not_support_it() {
    let (runtime, admin) = start_offline_admin("install-unsupported").await;
    let device_id = device_id(&runtime);
    let apk = temp_apk("install-unsupported-apk");
    let response = post_install(admin.addr, &admin.token, &device_id, &install_body(&apk)).await;
    assert_eq!(response.status, 501, "body: {}", response.body);
    assert!(response.json()["error"].is_string());
}

#[tokio::test]
async fn admin_install_unknown_device_returns_404() {
    let (_runtime, admin) = start_offline_admin("install-unknown").await;
    let apk = temp_apk("install-unknown-apk");
    let response = post_install(
        admin.addr,
        &admin.token,
        "aaaaaaaaaaaaaaaa",
        &install_body(&apk),
    )
    .await;
    assert_eq!(response.status, 404);
    assert!(response.json()["error"].is_string());
}

#[tokio::test]
async fn admin_install_rejects_bad_body_and_paths() {
    let (runtime, admin) = start_offline_admin("install-invalid").await;
    let device_id = device_id(&runtime);
    let apk = temp_apk("install-invalid-apk");
    let base = apk.parent().unwrap();
    let directory = base.join("dir.apk");
    std::fs::create_dir_all(&directory).unwrap();
    let text = base.join("app.txt");
    std::fs::write(&text, b"apk").unwrap();

    for body in [
        "{".to_string(),
        "{}".to_string(),
        r#"{"apk_path":5}"#.to_string(),
        install_body(Path::new("")),
        install_body(Path::new("app.apk")),
        install_body(&base.join("missing.apk")),
        install_body(&directory),
        install_body(&text),
    ] {
        let response = post_install(admin.addr, &admin.token, &device_id, &body).await;
        assert_eq!(response.status, 400, "body {body:?}: {}", response.body);
        assert!(response.json()["error"].is_string());
    }
}

#[tokio::test]
async fn admin_install_records_calls_and_serializes_concurrent_installs() {
    let backend = Arc::new(RecordingBackend::new(Duration::from_millis(150), false));
    let (runtime, admin) =
        start_offline_admin_with_backend("install-serial", backend.clone()).await;
    let device_id = device_id(&runtime);
    let first = temp_apk("install-serial-a");
    let second = temp_apk("install-serial-b");

    let first_body = install_body(&first);
    let second_body = install_body(&second);
    let (a, b) = tokio::join!(
        post_install(admin.addr, &admin.token, &device_id, &first_body),
        post_install(admin.addr, &admin.token, &device_id, &second_body),
    );
    for response in [a, b] {
        assert_eq!(response.status, 200, "body: {}", response.body);
        assert_eq!(response.json(), serde_json::json!({"installed": true}));
    }

    let mut records = backend.records();
    records.sort_by_key(|(_, started, _)| *started);
    assert_eq!(records.len(), 2);
    let mut paths: Vec<PathBuf> = records.iter().map(|(path, _, _)| path.clone()).collect();
    paths.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(paths, expected);
    assert!(
        records[0].2 <= records[1].1,
        "installs overlapped: {:?}",
        records
            .iter()
            .map(|(_, started, ended)| (*started, *ended))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn install_lock_survives_request_cancellation() {
    let backend = Arc::new(RecordingBackend::new(Duration::from_millis(200), false));
    let (runtime, _admin) =
        start_offline_admin_with_backend("install-cancel", backend.clone()).await;
    let device_id = device_id(&runtime);
    let first = temp_apk("install-cancel-a");
    let second = temp_apk("install-cancel-b");

    // Start an install and abort its task (like an admin client disconnect)
    // while adb is still running.
    let task = {
        let runtime = runtime.clone();
        let device_id = device_id.clone();
        let first = first.clone();
        tokio::spawn(async move { runtime.install_apk(&device_id, &first).await })
    };
    wait_until(
        || backend.starts() == 1,
        Duration::from_secs(2),
        "first install start",
    )
    .await;
    task.abort();
    let _ = task.await;

    // The orphaned install still holds the per-device lock, so the next one
    // must wait instead of overlapping it on the same device.
    runtime.install_apk(&device_id, &second).await.unwrap();
    let mut records = backend.records();
    records.sort_by_key(|(_, started, _)| *started);
    assert_eq!(records.len(), 2);
    assert!(
        records[0].2 <= records[1].1,
        "cancelled install overlapped the next one: {:?}",
        records
            .iter()
            .map(|(_, started, ended)| (*started, *ended))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn admin_install_maps_backend_failure_to_500_without_leaking_details() {
    let backend = Arc::new(RecordingBackend::new(Duration::ZERO, true));
    let (runtime, admin) = start_offline_admin_with_backend("install-fail", backend).await;
    let device_id = device_id(&runtime);
    let apk = temp_apk("install-fail-apk");
    let response = post_install(admin.addr, &admin.token, &device_id, &install_body(&apk)).await;
    assert_eq!(response.status, 500, "body: {}", response.body);
    assert_eq!(
        response.json(),
        serde_json::json!({"error": "internal error"})
    );
}

/// Runs the admin CLI (blocking ureq) against an in-process admin server.
async fn run_admin_cli(addr: SocketAddr, token: &str, rest: &[&str]) -> Result<String, String> {
    let mut args = vec![
        "--url".to_string(),
        format!("http://{addr}"),
        "--token".to_string(),
        token.to_string(),
    ];
    args.extend(rest.iter().map(|value| value.to_string()));
    tokio::task::spawn_blocking(move || admin_cli::execute(args.into_iter()))
        .await
        .expect("admin CLI task")
        .map_err(|error| error.to_string())
}

#[tokio::test]
async fn admin_cli_status_prints_pretty_json_without_the_token() {
    let relay = start_relay().await;
    let (runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("cli-status")).await;

    let output = run_admin_cli(admin.addr, &admin.token, &["status"])
        .await
        .expect("status");
    assert!(
        !output.contains(&admin.token),
        "the CLI must never print the token: {output}"
    );
    assert!(output.contains('\n'), "output should be pretty-printed");
    let snapshot: serde_json::Value = serde_json::from_str(&output).expect("pretty JSON");
    assert_eq!(snapshot["relay_url"], format!("ws://{}", relay.addr));
    assert_eq!(snapshot["devices"][0]["device_id"], device_id(&runtime));
    assert_eq!(snapshot["devices"][0]["name"], "Fake Phone");
}

#[tokio::test]
async fn admin_cli_issues_and_revokes_a_code() {
    let relay = start_relay().await;
    let (runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("cli-code")).await;
    let device_id = device_id(&runtime);

    let output = run_admin_cli(
        admin.addr,
        &admin.token,
        &["code", &device_id, "control", "60"],
    )
    .await
    .expect("code");
    let issued: serde_json::Value = serde_json::from_str(&output).expect("issued JSON");
    assert_eq!(issued["device_id"], device_id);
    assert_eq!(issued["scope"], "control");
    assert_eq!(issued["code"].as_str().unwrap().len(), 19);
    let expires_at_ms = issued["expires_at_ms"].as_u64().unwrap();
    assert!(expires_at_ms > now_ms());
    assert!(expires_at_ms <= now_ms() + 60_000);
    assert_eq!(
        status_json(admin.addr, &admin.token).await["devices"][0]["pending_offer_expires_at_ms"],
        expires_at_ms
    );

    let output = run_admin_cli(admin.addr, &admin.token, &["revoke", &device_id])
        .await
        .expect("revoke");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output).unwrap(),
        serde_json::json!({ "revoked": true })
    );
    assert!(
        status_json(admin.addr, &admin.token).await["devices"][0]["pending_offer_expires_at_ms"]
            .is_null()
    );
}

#[tokio::test]
async fn admin_cli_reports_api_errors_without_leaking_the_token() {
    let relay = start_relay().await;
    let (_runtime, admin) = start_admin_on_relay(&relay, temp_data_dir("cli-errors")).await;

    let unknown = run_admin_cli(
        admin.addr,
        &admin.token,
        &["code", "aaaaaaaaaaaaaaaa", "view"],
    )
    .await
    .expect_err("unknown device must fail");
    assert!(unknown.contains("404"), "{unknown}");
    assert!(unknown.contains("unknown device"), "{unknown}");
    assert!(!unknown.contains(&admin.token), "{unknown}");

    let unauthorized = run_admin_cli(admin.addr, "wrong-token", &["status"])
        .await
        .expect_err("wrong token must fail");
    assert!(unauthorized.contains("401"), "{unauthorized}");
    assert!(unauthorized.contains("unauthorized"), "{unauthorized}");
    assert!(!unauthorized.contains("wrong-token"), "{unauthorized}");
}

#[tokio::test]
async fn admin_cli_install_reports_an_unsupported_backend() {
    let (runtime, admin) = start_offline_admin("cli-install").await;
    let device_id = device_id(&runtime);
    let apk = temp_apk("cli-install-apk");
    let error = run_admin_cli(
        admin.addr,
        &admin.token,
        &["install", &device_id, apk.to_str().unwrap()],
    )
    .await
    .expect_err("the fake backend cannot install");
    assert!(error.contains("501"), "{error}");
    assert!(error.contains("unsupported"), "{error}");
}
