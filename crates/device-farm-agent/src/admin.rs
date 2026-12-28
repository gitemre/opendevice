//! Loopback-only local admin HTTP server for the host agent.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    serve::ListenerExt,
};
use device_farm_protocol::wan::{SCOPE_CONTROL, SCOPE_VIEW};
use device_farm_security::{hex_encode, random_bytes};
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;

use crate::{AgentError, AgentRuntime};

/// Plain-text index. The browser admin page is retired, so this only
/// documents the JSON API and the admin CLI.
const INDEX: &str = r#"device-farm-agent local admin API

No browser UI is served. Use the admin CLI instead:

  device-farm-agent admin --url http://127.0.0.1:<port> --token <token> status
  device-farm-agent admin --url http://127.0.0.1:<port> --token <token> code <device-id> [view|control] [ttl-secs]
  device-farm-agent admin --url http://127.0.0.1:<port> --token <token> revoke <device-id>
  device-farm-agent admin --url http://127.0.0.1:<port> --token <token> install <device-id> <apk-path>

The same operations are available as JSON over HTTP. Every /api request must
carry the per-launch token in the X-Admin-Token header:

  GET  /api/status
  POST /api/devices/{device_id}/codes    {"scope":"view|control","ttl_secs":120}
  POST /api/devices/{device_id}/revoke
  POST /api/devices/{device_id}/install  {"apk_path":"/path/to/app.apk"}
"#;

/// Handle to the running loopback admin server.
#[derive(Clone)]
pub struct AdminServer {
    pub addr: SocketAddr,
    pub token: String,
}

impl fmt::Debug for AdminServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminServer")
            .field("addr", &self.addr)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Clone)]
struct AdminState {
    runtime: Arc<AgentRuntime>,
    token: Arc<str>,
    port: u16,
}

impl AgentRuntime {
    /// Starts the loopback admin server on `bind`, using a fresh random
    /// per-launch admin token.
    pub async fn start_admin(
        self: &Arc<Self>,
        bind: SocketAddr,
    ) -> Result<AdminServer, AgentError> {
        if bind.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err(AgentError::Internal(
                "admin bind address must be 127.0.0.1".to_string(),
            ));
        }
        let token = hex_encode(&random_bytes::<32>());
        let listener = tokio::net::TcpListener::bind(bind).await?;
        let addr = listener.local_addr()?;
        let state = AdminState {
            runtime: Arc::clone(self),
            token: Arc::from(token.as_str()),
            port: addr.port(),
        };
        let app = router(state);
        let listener = listener.tap_io(|stream| {
            let _ = stream.set_nodelay(true);
        });
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                tracing::debug!(error = %error, "admin server stopped");
            }
        });
        Ok(AdminServer { addr, token })
    }
}

fn router(state: AdminState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/status", get(status))
        .route("/api/devices/{device_id}/codes", post(create_code))
        .route("/api/devices/{device_id}/revoke", post(revoke))
        .route("/api/devices/{device_id}/install", post(install))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(state.clone(), authorize))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// Adds `X-Content-Type-Options: nosniff` to every admin response, including
/// JSON API payloads and error responses.
async fn security_headers(request: Request<axum::body::Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}

async fn authorize(
    State(state): State<AdminState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let host_ok = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| is_local_host(host, state.port));
    if !host_ok {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    if let Some(origin) = request.headers().get(header::ORIGIN) {
        let origin_ok = origin
            .to_str()
            .ok()
            .is_some_and(|origin| is_local_origin(origin, state.port));
        if !origin_ok {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        }
    }
    let path = request.uri().path();
    if path == "/api" || path.starts_with("/api/") {
        let token_ok = request
            .headers()
            .get("x-admin-token")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|provided| tokens_match(state.token.as_ref(), provided));
        if !token_ok {
            return error_response(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    }
    next.run(request).await
}

/// True for the loopback `Host` values this admin server answers to.
///
/// The port may be omitted only when it is the HTTP default (80), which is
/// how browsers send `Host` for `http://127.0.0.1` / `http://localhost`.
fn is_local_host(host: &str, port: u16) -> bool {
    let host = host.trim();
    [("127.0.0.1", port), ("localhost", port)]
        .iter()
        .any(|(name, bound)| {
            host.eq_ignore_ascii_case(&format!("{name}:{bound}"))
                || (port == 80 && host.eq_ignore_ascii_case(name))
        })
}

/// True for the loopback `Origin` values this admin server accepts, with the
/// same default-port omission as [`is_local_host`].
fn is_local_origin(origin: &str, port: u16) -> bool {
    let origin = origin.trim();
    [("http://127.0.0.1", port), ("http://localhost", port)]
        .iter()
        .any(|(prefix, bound)| {
            origin.eq_ignore_ascii_case(&format!("{prefix}:{bound}"))
                || (port == 80 && origin.eq_ignore_ascii_case(prefix))
        })
}

fn tokens_match(expected: &str, provided: &str) -> bool {
    bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn agent_error_response(error: AgentError) -> Response {
    match error {
        AgentError::UnknownDevice => error_response(StatusCode::NOT_FOUND, "unknown device"),
        AgentError::InvalidScope => error_response(StatusCode::BAD_REQUEST, "invalid scope"),
        AgentError::InvalidTtl => error_response(StatusCode::BAD_REQUEST, "invalid TTL"),
        AgentError::Busy => error_response(StatusCode::CONFLICT, "device is busy"),
        AgentError::RelayRejected(_) => {
            error_response(StatusCode::CONFLICT, "relay rejected request")
        }
        AgentError::RelayUnavailable => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, "relay unavailable")
        }
        AgentError::InvalidPath(message) => error_response(StatusCode::BAD_REQUEST, &message),
        AgentError::Unsupported(feature) => error_response(
            StatusCode::NOT_IMPLEMENTED,
            &format!("unsupported: {feature}"),
        ),
        AgentError::IosDisplayUnavailable(_) | AgentError::IosDdi(_) | AgentError::Internal(_) => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

async fn index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        INDEX,
    )
        .into_response()
}

async fn status(State(state): State<AdminState>) -> Response {
    Json(state.runtime.snapshot()).into_response()
}

#[derive(Deserialize)]
struct CreateCodeRequest {
    scope: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

async fn create_code(
    State(state): State<AdminState>,
    Path(device_id): Path<String>,
    body: Bytes,
) -> Response {
    let request: CreateCodeRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid request body"),
    };
    let scope = match request.scope.as_str() {
        "view" => SCOPE_VIEW,
        "control" => SCOPE_CONTROL,
        _ => return error_response(StatusCode::BAD_REQUEST, "invalid scope"),
    };
    match state
        .runtime
        .create_code(&device_id, scope, request.ttl_secs)
        .await
    {
        Ok(issued) => (StatusCode::CREATED, Json(issued)).into_response(),
        Err(error) => agent_error_response(error),
    }
}

async fn revoke(State(state): State<AdminState>, Path(device_id): Path<String>) -> Response {
    match state.runtime.revoke(&device_id).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "revoked": true }))).into_response(),
        Err(error) => agent_error_response(error),
    }
}

#[derive(Deserialize)]
struct InstallRequest {
    apk_path: String,
}

async fn install(
    State(state): State<AdminState>,
    Path(device_id): Path<String>,
    body: Bytes,
) -> Response {
    let request: InstallRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid request body"),
    };
    match state
        .runtime
        .install_apk(&device_id, std::path::Path::new(&request.apk_path))
        .await
    {
        Ok(()) => (StatusCode::OK, Json(json!({ "installed": true }))).into_response(),
        Err(error) => agent_error_response(error),
    }
}

async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_host_and_origin_accept_the_default_http_port_omitted() {
        assert!(is_local_host("127.0.0.1", 80));
        assert!(is_local_host("localhost", 80));
        assert!(is_local_host("LOCALHOST", 80));
        assert!(is_local_host("127.0.0.1:80", 80));
        assert!(is_local_host("localhost:80", 80));
        assert!(is_local_origin("http://127.0.0.1", 80));
        assert!(is_local_origin("http://localhost", 80));
        assert!(is_local_origin("http://LOCALHOST", 80));
        assert!(is_local_origin("http://127.0.0.1:80", 80));
        assert!(is_local_origin("http://localhost:80", 80));
    }

    #[test]
    fn admin_host_and_origin_require_the_port_when_it_is_not_80() {
        assert!(!is_local_host("127.0.0.1", 8080));
        assert!(!is_local_host("localhost", 8080));
        assert!(is_local_host("127.0.0.1:8080", 8080));
        assert!(is_local_host("localhost:8080", 8080));
        assert!(!is_local_origin("http://127.0.0.1", 8080));
        assert!(!is_local_origin("http://localhost", 8080));
        assert!(is_local_origin("http://127.0.0.1:8080", 8080));
        assert!(is_local_origin("http://localhost:8080", 8080));
    }

    #[test]
    fn admin_host_and_origin_reject_non_loopback_names() {
        for port in [80, 8080] {
            assert!(!is_local_host("evil.example", port));
            assert!(!is_local_host("evil.example:80", port));
            assert!(!is_local_host("127.0.0.1.evil.example", port));
            assert!(!is_local_host("localhost.evil.example", port));
            assert!(!is_local_origin("http://evil.example", port));
            assert!(!is_local_origin("http://127.0.0.1.evil.example", port));
            assert!(!is_local_origin("https://127.0.0.1", port));
        }
    }
}
