//! Per-target bearer authentication and UDP beacon HMAC verification.
//!
//! Security invariants:
//! - A per-launch `local_token` (passed from `farm` all-in-one or read from
//!   `0600` `<log_dir>/local-session-<port>.json`) is ONLY sent to the local
//!   configured loopback server — never to discovered LAN servers.
//! - A shared `FARM_WALL_TOKEN` / `FARM_AUTH_TOKEN` is ONLY sent to the
//!   configured server, loopback servers, or LAN servers whose UDP beacon
//!   proved knowledge of the token via HMAC-SHA256 (`auth_tag`), preventing a
//!   rogue UDP broadcaster on the LAN from harvesting the team's bearer token.

use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
};

use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

#[derive(Default)]
struct AuthState {
    configured_host_port: Option<String>,
    local_token: Option<String>,
    verified_servers: HashSet<String>,
}

static AUTH_STATE: OnceLock<Mutex<AuthState>> = OnceLock::new();

fn state() -> &'static Mutex<AuthState> {
    AUTH_STATE.get_or_init(|| Mutex::new(AuthState::default()))
}

/// Records the wall's configured server URL and optional per-launch loopback
/// `local_token`.
pub(crate) fn configure_local_server(base_url: &str, local_token: Option<String>) {
    let hp = authority_host_port(base_url);
    let resolved_local = local_token
        .filter(|t| !t.trim().is_empty())
        .or_else(|| read_local_session_token(base_url));
    let mut guard = state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.configured_host_port = Some(hp.clone());
    guard.local_token = resolved_local;
    guard.verified_servers.insert(hp);
}

/// Marks a discovered LAN server as cryptographically verified by HMAC-SHA256
/// beacon tag so the shared bearer token may be sent to it.
pub(crate) fn mark_verified_server(base_url: &str) {
    let hp = authority_host_port(base_url);
    let mut guard = state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.verified_servers.insert(hp);
}

/// Shared operator token from `FARM_WALL_TOKEN` or `FARM_AUTH_TOKEN`.
pub(crate) fn shared_auth_token() -> Option<String> {
    std::env::var("FARM_WALL_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::var("FARM_AUTH_TOKEN")
                .ok()
                .filter(|v| !v.is_empty())
        })
}

/// Returns the bearer token authorized for `url`, if any.
pub(crate) fn bearer_token_for_url(url: &str) -> Option<String> {
    let target_hp = authority_host_port(url);
    let loopback = is_loopback_authority(&target_hp);

    if let Some(shared) = shared_auth_token() {
        let guard = state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let trusted = loopback
            || guard.configured_host_port.as_deref() == Some(target_hp.as_str())
            || guard.verified_servers.contains(&target_hp);
        return trusted.then_some(shared);
    }

    if loopback {
        let guard = state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.configured_host_port.as_deref() == Some(target_hp.as_str())
            && let Some(local) = guard.local_token.clone()
        {
            return Some(local);
        }
        drop(guard);
        return read_local_session_token(url);
    }

    None
}

/// Computes the expected hex HMAC-SHA256 tag for a UDP discovery beacon and
/// compares it in constant time with `auth_tag`.
pub(crate) fn verify_beacon_hmac(
    name: &str,
    port: u16,
    server_id: Option<&str>,
    auth_tag: Option<&str>,
    token: &str,
) -> bool {
    let Some(presented) = auth_tag else {
        return false;
    };
    let mut mac =
        HmacSha256::new_from_slice(token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"ldf-beacon-v1:");
    mac.update(server_id.unwrap_or("").as_bytes());
    mac.update(b":");
    mac.update(port.to_string().as_bytes());
    mac.update(b":");
    mac.update(name.as_bytes());
    let expected = hex::encode(mac.finalize().into_bytes());
    presented.as_bytes().ct_eq(expected.as_bytes()).into()
}

pub(crate) fn authority_host_port(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let rest = trimmed
        .split_once("://")
        .map_or(trimmed, |(_, after)| after);
    rest.split(['/', '?'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn is_loopback_authority(authority: &str) -> bool {
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => h,
            _ => authority,
        }
    };
    host == "127.0.0.1" || host == "localhost" || host == "::1"
}

fn authority_port(url: &str) -> Option<u16> {
    let authority = authority_host_port(url);
    if !is_loopback_authority(&authority) {
        return None;
    }
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (_, after) = bracketed.split_once(']')?;
        after.strip_prefix(':')?.parse::<u16>().ok()
    } else if let Some((_, p)) = authority.rsplit_once(':') {
        p.parse::<u16>().ok()
    } else if url.trim().starts_with("https://") || url.trim().starts_with("wss://") {
        Some(443)
    } else {
        Some(80)
    }
}

fn read_local_session_token(url: &str) -> Option<String> {
    let port = authority_port(url)?;
    let path = crate::report::log_dir().join(format!("local-session-{port}.json"));
    let text = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    if val.get("port")?.as_u64()? != u64::from(port) {
        return None;
    }
    val.get("local_token")?
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_hmac_matches_farm_server_format_and_rejects_forgeries() {
        let mut mac = HmacSha256::new_from_slice(b"team-secret").unwrap();
        mac.update(b"ldf-beacon-v1:srv-1:8080:studio");
        let tag = hex::encode(mac.finalize().into_bytes());

        assert!(verify_beacon_hmac(
            "studio",
            8080,
            Some("srv-1"),
            Some(&tag),
            "team-secret"
        ));
        assert!(!verify_beacon_hmac(
            "studio",
            8080,
            Some("srv-1"),
            Some(&tag),
            "wrong-secret"
        ));
        assert!(!verify_beacon_hmac(
            "evil",
            8080,
            Some("srv-1"),
            Some(&tag),
            "team-secret"
        ));
        assert!(!verify_beacon_hmac(
            "studio",
            8080,
            Some("srv-1"),
            None,
            "team-secret"
        ));
    }

    #[test]
    fn local_token_never_leaks_to_remote_lan_urls() {
        configure_local_server("http://127.0.0.1:18080", Some("secret-local".to_string()));
        assert_eq!(
            bearer_token_for_url("http://127.0.0.1:18080/api/devices").as_deref(),
            Some("secret-local")
        );
        assert_eq!(
            bearer_token_for_url("http://192.168.1.99:8080/api/devices"),
            None
        );
    }
}
