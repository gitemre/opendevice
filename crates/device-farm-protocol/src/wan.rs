//! WAN control-plane messages and protocol constants.

use crate::types::Platform;
use serde::{Deserialize, Serialize};

pub const WAN_PROTOCOL_VERSION: u8 = 1;
pub const SCOPE_VIEW: u8 = 1;
pub const SCOPE_CONTROL: u8 = 2;
pub const DEFAULT_CODE_TTL_SECS: u64 = 120;
pub const MAX_CODE_TTL_SECS: u64 = 300;
pub const MAX_WAN_CONTROL_BYTES: usize = 65_536;
pub const MAX_WAN_PLAINTEXT_BYTES: usize = 1_048_576;
pub const WAN_ENVELOPE_VERSION: u8 = 1;
pub const WAN_ENVELOPE_KIND_DATA: u8 = 1;
pub const WAN_ENVELOPE_HEADER_BYTES: usize = 10;
pub const WAN_GCM_TAG_BYTES: usize = 16;
pub const MAX_WAN_MESSAGE_BYTES: usize = 1_048_602;

/// Control messages exchanged between browsers, agents, and the relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WanControl {
    RelayChallenge {
        challenge: String,
    },
    AgentRegister {
        enrollment_token: String,
        device_id: String,
        public_key: String,
        name: String,
        platform: Platform,
        model: Option<String>,
        os_version: Option<String>,
        capabilities: Vec<String>,
        signature: String,
    },
    AgentRegistered {
        device_id: String,
    },
    /// Registers a pairing-code offer for a device. `code_hash` is the
    /// lowercase hex encoding (64 characters) of the 32-byte code hash.
    OfferRegister {
        device_id: String,
        code_hash: String,
        permissions: u8,
        expires_at_ms: u64,
    },
    OfferRegistered {
        device_id: String,
        code_hash: String,
    },
    OfferRevoke {
        device_id: String,
        code_hash: String,
    },
    OfferRevoked {
        device_id: String,
        code_hash: String,
    },
    /// Attempts to claim a device offer. `code_hash` is the lowercase hex
    /// encoding (64 characters) of the 32-byte code hash.
    Claim {
        device_id: String,
        code_hash: String,
    },
    ClaimAccepted {
        session_id: String,
        device_id: String,
        permissions: u8,
        device_public_key: String,
    },
    ClaimRejected {
        reason: String,
    },
    SessionInvite {
        session_id: String,
        permissions: u8,
    },
    BrowserHello {
        session_id: String,
        ephemeral_public_key: String,
        nonce: String,
    },
    AgentHello {
        session_id: String,
        ephemeral_public_key: String,
        nonce: String,
        proof: String,
    },
    BrowserFinish {
        session_id: String,
        proof: String,
    },
    SessionActive {
        session_id: String,
    },
    SessionEnd {
        session_id: String,
        reason: String,
    },
    Error {
        reason: String,
    },
}

/// Returns true only for a supported session permission scope.
pub fn is_valid_scope(permissions: u8) -> bool {
    matches!(permissions, SCOPE_VIEW | SCOPE_CONTROL)
}

/// Serializes a WAN control message to JSON bytes.
pub fn encode_wan_control(message: &WanControl) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(message)
}

/// Decodes a WAN control message, rejecting empty, oversized, malformed, or
/// unknown message payloads.
pub fn decode_wan_control(bytes: &[u8]) -> Option<WanControl> {
    if bytes.is_empty() || bytes.len() > MAX_WAN_CONTROL_BYTES {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

/// URI prefix for one-click global pairing links.
pub const INVITE_LINK_PREFIX: &str = "ldf://pair?";

/// Parsed global one-time invite link (`ldf://pair?r=<relay>&d=<device>&c=<code>`).
///
/// The pairing code is redacted in [`std::fmt::Debug`] so it never reaches logs.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteLink {
    pub relay_url: String,
    pub device_id: String,
    pub code: String,
}

impl std::fmt::Debug for InviteLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InviteLink")
            .field("relay_url", &self.relay_url)
            .field("device_id", &self.device_id)
            .field("code", &"<redacted>")
            .finish()
    }
}

/// Formats a single-line copyable invite link carrying the relay URL,
/// 16-character device ID, and one-time pairing code.
pub fn format_invite_link(relay_url: &str, device_id: &str, code: &str) -> String {
    format!(
        "{INVITE_LINK_PREFIX}r={}&d={}&c={}",
        percent_encode_component(relay_url.trim()),
        percent_encode_component(device_id.trim()),
        percent_encode_component(code.trim()),
    )
}

/// Parses a single-line `ldf://pair?r=...&d=...&c=...` invite link.
pub fn parse_invite_link(raw: &str) -> Option<InviteLink> {
    let trimmed = raw.trim();
    let query = trimmed
        .strip_prefix(INVITE_LINK_PREFIX)
        .or_else(|| trimmed.strip_prefix("LDF://pair?"))?;
    let mut relay_url = None;
    let mut device_id = None;
    let mut code = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        let decoded = percent_decode_component(v)?;
        match k {
            "r" | "relay" => relay_url = Some(decoded),
            "d" | "device" => device_id = Some(decoded),
            "c" | "code" => code = Some(decoded),
            _ => {}
        }
    }
    let relay_url = relay_url?.trim().to_string();
    let device_id = device_id?.trim().to_ascii_lowercase();
    let code = code?.trim().to_string();
    if relay_url.is_empty() || device_id.is_empty() || code.is_empty() {
        return None;
    }
    Some(InviteLink {
        relay_url,
        device_id,
        code,
    })
}

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0F) as usize] as char);
            }
        }
    }
    out
}

fn percent_decode_component(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_nibble(bytes[i + 1])?;
                let lo = hex_nibble(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Platform;

    #[test]
    fn claim_json_uses_tag_and_expected_field_names() {
        let msg = WanControl::Claim {
            device_id: "device-1".to_string(),
            code_hash: "hash-1".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"claim\""), "json was {json}");
        assert!(
            json.contains("\"device_id\":\"device-1\""),
            "json was {json}"
        );
        assert!(json.contains("\"code_hash\":\"hash-1\""), "json was {json}");

        let decoded: WanControl = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn claim_accepted_json_roundtrips() {
        let msg = WanControl::ClaimAccepted {
            session_id: "session-1".to_string(),
            device_id: "device-1".to_string(),
            permissions: SCOPE_CONTROL,
            device_public_key: "pubkey".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            json.contains("\"type\":\"claim_accepted\""),
            "json was {json}"
        );
        assert_eq!(serde_json::from_str::<WanControl>(&json).unwrap(), msg);
    }

    #[test]
    fn agent_register_json_roundtrips() {
        let msg = WanControl::AgentRegister {
            enrollment_token: "token".to_string(),
            device_id: "device-1".to_string(),
            public_key: "public-key".to_string(),
            name: "Test Device".to_string(),
            platform: Platform::Android,
            model: Some("Pixel".to_string()),
            os_version: Some("15".to_string()),
            capabilities: vec!["view".to_string(), "control".to_string()],
            signature: "sig".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            json.contains("\"type\":\"agent_register\""),
            "json was {json}"
        );
        assert!(
            json.contains("\"enrollment_token\":\"token\""),
            "json was {json}"
        );
        assert_eq!(serde_json::from_str::<WanControl>(&json).unwrap(), msg);
    }

    #[test]
    fn agent_hello_json_roundtrips() {
        let msg = WanControl::AgentHello {
            session_id: "session-1".to_string(),
            ephemeral_public_key: "ephemeral".to_string(),
            nonce: "nonce".to_string(),
            proof: "proof".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"agent_hello\""), "json was {json}");
        assert_eq!(serde_json::from_str::<WanControl>(&json).unwrap(), msg);
    }

    #[test]
    fn is_valid_scope_accepts_only_view_and_control() {
        assert!(is_valid_scope(SCOPE_VIEW));
        assert!(is_valid_scope(SCOPE_CONTROL));
        assert!(!is_valid_scope(0));
        assert!(!is_valid_scope(3));
        assert!(!is_valid_scope(255));
    }

    #[test]
    fn decode_rejects_empty_and_malformed_json() {
        assert!(decode_wan_control(b"").is_none());
        assert!(decode_wan_control(b"{not json").is_none());
    }

    #[test]
    fn decode_rejects_unknown_or_missing_type() {
        assert!(decode_wan_control(br#"{"type":"unknown","device_id":"d"}"#).is_none());
        assert!(decode_wan_control(br#"{"device_id":"d","code_hash":"h"}"#).is_none());
    }

    #[test]
    fn decode_rejects_oversized_control_message() {
        let bytes = vec![b' '; MAX_WAN_CONTROL_BYTES + 1];
        assert!(decode_wan_control(&bytes).is_none());
    }

    #[test]
    fn encode_and_decode_roundtrip() {
        let msg = WanControl::OfferRegister {
            device_id: "device-1".to_string(),
            code_hash: "hash-1".to_string(),
            permissions: SCOPE_VIEW,
            expires_at_ms: 1_700_000_000_000,
        };
        let bytes = encode_wan_control(&msg).unwrap();
        assert_eq!(decode_wan_control(&bytes), Some(msg));
    }

    #[test]
    fn invite_link_roundtrips_and_redacts_code_in_debug() {
        let link = format_invite_link(
            "wss://relay.example.com:8443",
            "abcdefghijklmnop",
            "AAAA-BBBB-CCCC-DDDD",
        );
        assert!(link.starts_with(INVITE_LINK_PREFIX));
        let parsed = parse_invite_link(&format!("  {link}\n")).expect("valid invite link");
        assert_eq!(parsed.relay_url, "wss://relay.example.com:8443");
        assert_eq!(parsed.device_id, "abcdefghijklmnop");
        assert_eq!(parsed.code, "AAAA-BBBB-CCCC-DDDD");
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("AAAA"), "debug must redact code: {debug}");

        assert!(parse_invite_link("https://example.com").is_none());
        assert!(parse_invite_link("ldf://pair?r=wss://a&d=abc").is_none());
        assert!(parse_invite_link("ldf://pair?r=%ZZ&d=abc&c=123").is_none());
    }
}
