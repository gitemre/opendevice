//! farm-server library: registry state, REST endpoints, device WebSocket endpoint.
//!
//! The binary (`main.rs`) is thin — tracing init, bind address, serve. Router
//! assembly lives here so integration tests can boot the same app on an
//! ephemeral port.

pub mod device_conn;
pub mod discovery;
pub mod http;
pub mod logs;
pub mod reaper;
pub mod recordings;
pub mod remote_share;
pub mod state;
pub mod url;
pub mod video;
pub mod viewer_conn;

use std::{net::IpAddr, sync::Arc};

use axum::{
    Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use state::Hub;
use subtle::ConstantTimeEq;
use tower_http::{
    cors::{AllowOrigin, Any, CorsLayer},
    trace::TraceLayer,
};

/// Assemble the full app: REST + `/ws/devices` + `/ws/stream` + `/ws/preview`,
/// Host header validation (DNS rebinding defense), LAN sharing gate, optional
/// token / per-launch local token auth, safe CORS defaults, and query-redacted
/// request tracing.
pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .merge(http::router(hub.clone()))
        .merge(device_conn::router(hub.clone()))
        .merge(viewer_conn::router(hub.clone()))
        .layer(middleware::from_fn_with_state(hub.clone(), require_auth))
        .layer(middleware::from_fn_with_state(
            hub.clone(),
            enforce_lan_sharing,
        ))
        .layer(middleware::from_fn_with_state(hub, validate_host_header))
        .layer(build_cors_layer())
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request| {
                tracing::info_span!(
                    "http_request",
                    method = %request.method(),
                    path = %request.uri().path(),
                )
            }),
        )
}

/// Validates the HTTP `Host` header (or HTTP/2 `:authority`) to defeat DNS
/// rebinding attacks where an external web origin (`evil.example`) resolves to
/// `127.0.0.1` and silently drives the local device farm API.
async fn validate_host_header(State(hub): State<Arc<Hub>>, req: Request, next: Next) -> Response {
    let raw_host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()));
    let Some(raw_host) = raw_host else {
        return (StatusCode::FORBIDDEN, "missing Host header").into_response();
    };
    if !is_allowed_host(raw_host, hub.lan_shared(), hub.server_name()) {
        tracing::warn!(host = %raw_host, "rejected request with disallowed Host header");
        return (StatusCode::FORBIDDEN, "disallowed Host header").into_response();
    }
    next.run(req).await
}

fn extract_host_without_port(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let after = &rest[end + 1..];
        if !after.is_empty() && !after.starts_with(':') {
            return None;
        }
        Some(&rest[..end])
    } else {
        let host = match trimmed.rsplit_once(':') {
            Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
            _ => trimmed,
        };
        if host.is_empty() { None } else { Some(host) }
    }
}

fn is_allowed_host(raw_host: &str, lan_shared: bool, server_name: &str) -> bool {
    let Some(host) = extract_host_without_port(raw_host) else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1" {
        return true;
    }
    if let Ok(extra) = std::env::var("FARM_ALLOWED_HOSTS") {
        for allowed in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if host.eq_ignore_ascii_case(allowed) {
                return true;
            }
        }
    }
    if lan_shared {
        if host.parse::<IpAddr>().is_ok() {
            return true;
        }
        if !server_name.is_empty()
            && (host.eq_ignore_ascii_case(server_name)
                || host
                    .strip_suffix(".local")
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(server_name)))
        {
            return true;
        }
    }
    false
}

/// Rejects non-loopback LAN clients when LAN sharing is turned off on this host.
/// When `ConnectInfo` is absent (such as in unit tests), requests pass through.
async fn enforce_lan_sharing(State(hub): State<Arc<Hub>>, req: Request, next: Next) -> Response {
    if hub.lan_shared() {
        return next.run(req).await;
    }
    if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<std::net::SocketAddr>>()
        && !addr.ip().is_loopback()
    {
        return (
            StatusCode::FORBIDDEN,
            "LAN sharing is disabled on this host",
        )
            .into_response();
    }
    next.run(req).await
}

/// Optional bearer/query token gate for `Hub::auth_token` and per-launch
/// loopback-only `Hub::local_token`. `/health` and CORS preflight `OPTIONS`
/// remain accessible without a token.
async fn require_auth(State(hub): State<Arc<Hub>>, req: Request, next: Next) -> Response {
    if req.method() == Method::OPTIONS || req.uri().path() == "/health" {
        return next.run(req).await;
    }

    let is_remote = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|ConnectInfo(addr)| !addr.ip().is_loopback());

    // 1. Global shared token (`FARM_AUTH_TOKEN`): protects all clients (LAN + loopback).
    if let Some(expected) = hub.auth_token() {
        let provided = bearer_token(&req).or_else(|| query_token(req.uri().query()));
        if let Some(presented) = provided
            && (constant_time_eq(expected, &presented)
                || (!is_remote
                    && hub
                        .local_token()
                        .is_some_and(|local| constant_time_eq(local, &presented))))
        {
            return next.run(req).await;
        }
        return unauthorized_response();
    }

    // 2. Per-launch local token (all-in-one desktop mode): protects all
    // loopback calls against same-machine browser attacks / DNS rebinding /
    // CSWSH while keeping 1-click LAN sharing frictionless for teammates.
    if !is_remote
        && let Some(expected_local) = hub.local_token()
    {
        let provided = bearer_token(&req).or_else(|| query_token(req.uri().query()));
        if let Some(presented) = provided
            && constant_time_eq(expected_local, &presented)
        {
            return next.run(req).await;
        }
        return unauthorized_response();
    }

    next.run(req).await
}

fn unauthorized_response() -> Response {
    let mut response = (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

/// Validates the `Origin` header on WebSocket upgrades to stop Cross-Site
/// WebSocket Hijacking (CSWSH).
///
/// - Native clients (no `Origin` header) are allowed.
/// - When `allow_browser_origins` is `false` (e.g. `/ws/devices`), any browser
///   `Origin` header is rejected outright.
/// - Otherwise, respects `FARM_CORS_ORIGIN` or defaults to loopback origins.
pub(crate) fn is_ws_origin_allowed(headers: &HeaderMap, allow_browser_origins: bool) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    if !allow_browser_origins {
        return false;
    }
    let configured = std::env::var("FARM_CORS_ORIGIN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    match configured.as_deref() {
        Some("*") => true,
        Some(list) => {
            let Ok(text) = origin.to_str() else {
                return false;
            };
            list.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .any(|item| item.eq_ignore_ascii_case(text))
        }
        None => is_loopback_origin_value(origin),
    }
}

fn bearer_token(req: &Request) -> Option<String> {
    let raw = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Some(token.trim().to_string())
    } else {
        None
    }
}

fn query_token(query: Option<&str>) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=')
            && key == "token"
            && !value.is_empty()
        {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// CORS policy: respects `FARM_CORS_ORIGIN` (comma-separated origins, or `*`),
/// defaulting to loopback origins (`localhost`, `127.0.0.1`, `[::1]`) so
/// arbitrary internet web pages cannot query a developer's local device farm.
fn build_cors_layer() -> CorsLayer {
    let configured = std::env::var("FARM_CORS_ORIGIN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    let origin_rule = match configured.as_deref() {
        Some("*") => AllowOrigin::any(),
        Some(list) => {
            let allowed: Vec<HeaderValue> = list
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .filter_map(|item| HeaderValue::from_str(item).ok())
                .collect();
            if allowed.is_empty() {
                AllowOrigin::predicate(is_loopback_origin)
            } else {
                AllowOrigin::list(allowed)
            }
        }
        None => AllowOrigin::predicate(is_loopback_origin),
    };

    CorsLayer::new()
        .allow_origin(origin_rule)
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers(Any)
}

fn is_loopback_origin(origin: &HeaderValue, _parts: &axum::http::request::Parts) -> bool {
    is_loopback_origin_value(origin)
}

fn is_loopback_origin_value(origin: &HeaderValue) -> bool {
    let Ok(text) = origin.to_str() else {
        return false;
    };
    let Some(rest) = text
        .strip_prefix("http://")
        .or_else(|| text.strip_prefix("https://"))
    else {
        return false;
    };
    let host = if let Some(bracketed) = rest.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        rest.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}
