//! Authenticated ECDH handshake transcript, key derivation, and proofs.

use crate::encoding::random_bytes;
use crate::pairing::{is_canonical_pairing_code, is_canonical_short_pairing_code};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

type HmacSha256 = Hmac<Sha256>;

/// Errors produced by the handshake and encrypted channel primitives.
///
/// Error messages never include secret material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityError {
    InvalidCode,
    InvalidPrivateKey,
    InvalidPublicKey,
    InvalidSignature,
    InvalidHandshakeField,
    SequenceMismatch,
    EnvelopeMalformed,
    EnvelopeTooLarge,
    EnvelopeAuth,
}

impl std::fmt::Display for SecurityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidCode => "invalid pairing code",
            Self::InvalidPrivateKey => "invalid private key",
            Self::InvalidPublicKey => "invalid public key",
            Self::InvalidSignature => "invalid signature",
            Self::InvalidHandshakeField => "invalid handshake field",
            Self::SequenceMismatch => "sequence mismatch",
            Self::EnvelopeMalformed => "malformed envelope",
            Self::EnvelopeTooLarge => "envelope too large",
            Self::EnvelopeAuth => "envelope authentication failed",
        };
        f.write_str(message)
    }
}

impl std::error::Error for SecurityError {}

/// An ephemeral P-256 key pair used for the ECDH handshake.
pub struct EphemeralSecret {
    secret: SecretKey,
}

impl EphemeralSecret {
    /// Generates a fresh ephemeral P-256 key pair using the OS random source.
    pub fn generate() -> Self {
        loop {
            if let Ok(secret) = Self::from_secret_bytes(&random_bytes::<32>()) {
                return secret;
            }
        }
    }

    /// Restores an ephemeral key pair from a 32-byte private scalar.
    pub fn from_secret_bytes(secret: &[u8; 32]) -> Result<Self, SecurityError> {
        let secret = SecretKey::from_slice(secret).map_err(|_| SecurityError::InvalidPrivateKey)?;
        Ok(Self { secret })
    }

    /// Returns the uncompressed SEC1 public key (`0x04 || x || y`).
    pub fn public_key_bytes(&self) -> [u8; 65] {
        let encoded = self.secret.public_key().to_encoded_point(false);
        let mut out = [0u8; 65];
        out.copy_from_slice(encoded.as_bytes());
        out
    }

    /// Computes the P-256 ECDH shared secret with a peer's uncompressed public
    /// key.
    pub fn shared_secret(self, peer_public_key: &[u8; 65]) -> Result<[u8; 32], SecurityError> {
        if peer_public_key[0] != 0x04 {
            return Err(SecurityError::InvalidPublicKey);
        }
        let peer = PublicKey::from_sec1_bytes(peer_public_key)
            .map_err(|_| SecurityError::InvalidPublicKey)?;
        let shared = diffie_hellman(self.secret.to_nonzero_scalar(), peer.as_affine());
        let bytes = shared.raw_secret_bytes();
        let mut out = [0u8; 32];
        out.copy_from_slice(bytes);
        if bool::from(out.ct_eq(&[0u8; 32])) {
            return Err(SecurityError::InvalidPublicKey);
        }
        Ok(out)
    }
}

impl std::fmt::Debug for EphemeralSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EphemeralSecret").finish_non_exhaustive()
    }
}

/// Canonical handshake fields covered by the transcript hash and proofs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeTranscript {
    pub version: u8,
    pub session_id: [u8; 16],
    pub device_id: String,
    pub permissions: u8,
    pub device_public_key: [u8; 32],
    pub browser_public_key: [u8; 65],
    pub agent_public_key: [u8; 65],
    pub browser_nonce: [u8; 32],
    pub agent_nonce: [u8; 32],
}

/// Encodes the canonical handshake transcript bytes.
///
/// # Panics
///
/// Panics if `device_id` is not exactly 16 ASCII bytes.
pub fn canonical_transcript(transcript: &HandshakeTranscript) -> Vec<u8> {
    let device_id = transcript.device_id.as_bytes();
    assert_eq!(
        device_id.len(),
        16,
        "handshake transcript device_id must be 16 bytes"
    );
    assert!(
        device_id.is_ascii(),
        "handshake transcript device_id must be ASCII"
    );
    let mut out = Vec::with_capacity(277);
    out.extend_from_slice(b"ldf-transcript-v1");
    out.push(transcript.version);
    out.extend_from_slice(&transcript.session_id);
    out.extend_from_slice(device_id);
    out.push(transcript.permissions);
    out.extend_from_slice(&transcript.device_public_key);
    out.extend_from_slice(&transcript.browser_public_key);
    out.extend_from_slice(&transcript.agent_public_key);
    out.extend_from_slice(&transcript.browser_nonce);
    out.extend_from_slice(&transcript.agent_nonce);
    out
}

/// Fallible SHA-256 hash of the canonical handshake transcript.
///
/// Returns [`SecurityError::InvalidHandshakeField`] when `device_id` is not
/// exactly 16 ASCII bytes.
pub fn try_transcript_hash(transcript: &HandshakeTranscript) -> Result<[u8; 32], SecurityError> {
    validate_transcript_fields(transcript)?;
    let mut hasher = Sha256::new();
    hasher.update(canonical_transcript(transcript));
    Ok(hasher.finalize().into())
}

/// SHA-256 hash of the canonical handshake transcript.
///
/// # Panics
///
/// Panics if `device_id` is not exactly 16 ASCII bytes.
pub fn transcript_hash(transcript: &HandshakeTranscript) -> [u8; 32] {
    try_transcript_hash(transcript).expect("handshake transcript device_id must be 16 ASCII bytes")
}

fn validate_canonical_code(code: &str) -> Result<(), SecurityError> {
    if is_canonical_pairing_code(code) || is_canonical_short_pairing_code(code) {
        Ok(())
    } else {
        Err(SecurityError::InvalidCode)
    }
}

fn validate_transcript_fields(transcript: &HandshakeTranscript) -> Result<(), SecurityError> {
    let device_id = transcript.device_id.as_bytes();
    if device_id.len() == 16 && device_id.is_ascii() {
        Ok(())
    } else {
        Err(SecurityError::InvalidHandshakeField)
    }
}

/// Directional AES-256-GCM keys and HMAC authentication key for a session.
pub struct SessionKeys {
    pub auth: [u8; 32],
    pub b2a: [u8; 32],
    pub a2b: [u8; 32],
}

impl std::fmt::Debug for SessionKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionKeys").finish_non_exhaustive()
    }
}

impl Drop for SessionKeys {
    fn drop(&mut self) {
        self.auth.zeroize();
        self.b2a.zeroize();
        self.a2b.zeroize();
    }
}

impl SessionKeys {
    /// Browser proof over this session's transcript hash.
    pub fn browser_proof(&self, transcript_hash: &[u8; 32]) -> [u8; 32] {
        browser_proof(&self.auth, transcript_hash)
    }

    /// Agent proof over this session's transcript hash.
    pub fn agent_proof(&self, transcript_hash: &[u8; 32]) -> [u8; 32] {
        agent_proof(&self.auth, transcript_hash)
    }
}

/// Derives session keys from the ECDH shared secret, canonical pairing code,
/// and handshake transcript.
pub fn derive_session_keys(
    shared_secret: &[u8; 32],
    canonical_code: &str,
    transcript: &HandshakeTranscript,
) -> Result<SessionKeys, SecurityError> {
    validate_canonical_code(canonical_code)?;
    let hash = try_transcript_hash(transcript)?;
    let code_bytes = canonical_code.as_bytes();
    let mut ikm = [0u8; 48];
    ikm[..32].copy_from_slice(shared_secret);
    ikm[32..32 + code_bytes.len()].copy_from_slice(code_bytes);

    let hkdf = Hkdf::<Sha256>::new(Some(&hash), &ikm[..32 + code_bytes.len()]);
    let mut auth = [0u8; 32];
    let mut b2a = [0u8; 32];
    let mut a2b = [0u8; 32];
    let expanded = hkdf
        .expand(b"ldf-auth-v1", &mut auth)
        .and_then(|()| hkdf.expand(b"ldf-b2a-key-v1", &mut b2a))
        .and_then(|()| hkdf.expand(b"ldf-a2b-key-v1", &mut a2b));
    ikm.zeroize();
    expanded.map_err(|_| SecurityError::InvalidHandshakeField)?;
    Ok(SessionKeys { auth, b2a, a2b })
}

fn proof(auth_key: &[u8; 32], label: &[u8], transcript_hash: &[u8; 32]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(auth_key).expect("HMAC accepts 32-byte keys");
    mac.update(label);
    mac.update(transcript_hash);
    mac.finalize().into_bytes().into()
}

/// Computes the browser's handshake proof.
pub fn browser_proof(auth_key: &[u8; 32], transcript_hash: &[u8; 32]) -> [u8; 32] {
    proof(auth_key, b"ldf-browser-v1", transcript_hash)
}

/// Computes the agent's handshake proof.
pub fn agent_proof(auth_key: &[u8; 32], transcript_hash: &[u8; 32]) -> [u8; 32] {
    proof(auth_key, b"ldf-agent-v1", transcript_hash)
}

/// Compares two proofs in constant time.
pub fn verify_proof(expected: &[u8; 32], actual: &[u8; 32]) -> bool {
    expected.as_slice().ct_eq(actual.as_slice()).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::{decode_hex_exact, hex_encode};

    const RFC8032_PUBLIC_HEX: &str =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const RFC8032_DEVICE_ID: &str = "6kvi5mdg4pr65n27";
    const CANONICAL_CODE: &str = "ABCDEFGHIJKLMNOP";

    const TRANSCRIPT_HASH_HEX: &str =
        "b8df0918421b878f0825c1884ebffcb3ab1d896676d83adad6e1e1684e4cfda8";
    const AUTH_KEY_HEX: &str = "8295ef76169936d22708197c4801d24354c7861837f5b673912d61660974c7c7";
    const B2A_KEY_HEX: &str = "c0418312936a0922f2564af30281a60a98cc024dace740a29e57b3a6460dd233";
    const A2B_KEY_HEX: &str = "d1f9a0fef661622927df71b1f9ed9e8997d0a66cc2a3e7d97f10730eceef171e";
    const BROWSER_PROOF_HEX: &str =
        "b3ce0658f645d7a3fbaec6361ecd9f97bad9c77bd67f9a773df75b32accb4d9b";
    const AGENT_PROOF_HEX: &str =
        "53925490ff05d09641ec316182bf8c94f62385c97e1196bc91861d92ac7a4334";

    fn kat_transcript() -> HandshakeTranscript {
        let device_public_key = decode_hex_exact::<32>(RFC8032_PUBLIC_HEX).unwrap();
        let mut browser_public_key = [0u8; 65];
        browser_public_key[0] = 0x04;
        for (i, byte) in browser_public_key[1..].iter_mut().enumerate() {
            *byte = i as u8;
        }
        let mut agent_public_key = [0u8; 65];
        agent_public_key[0] = 0x04;
        for (i, byte) in agent_public_key[1..].iter_mut().enumerate() {
            *byte = 0x40 + i as u8;
        }
        let mut session_id = [0u8; 16];
        for (i, byte) in session_id.iter_mut().enumerate() {
            *byte = (i + 1) as u8;
        }
        let mut browser_nonce = [0u8; 32];
        for (i, byte) in browser_nonce.iter_mut().enumerate() {
            *byte = 0xa0 + i as u8;
        }
        let mut agent_nonce = [0u8; 32];
        for (i, byte) in agent_nonce.iter_mut().enumerate() {
            *byte = 0xc0 + i as u8;
        }
        HandshakeTranscript {
            version: 1,
            session_id,
            device_id: RFC8032_DEVICE_ID.to_string(),
            permissions: 2,
            device_public_key,
            browser_public_key,
            agent_public_key,
            browser_nonce,
            agent_nonce,
        }
    }

    #[test]
    fn transcript_known_answer() {
        let transcript = kat_transcript();
        let canonical = canonical_transcript(&transcript);
        assert_eq!(canonical.len(), 277);
        assert!(canonical.starts_with(b"ldf-transcript-v1"));
        assert_eq!(&canonical[17..18], &[1]);
        assert_eq!(&canonical[18..34], &transcript.session_id);
        assert_eq!(&canonical[34..50], RFC8032_DEVICE_ID.as_bytes());
        assert_eq!(&canonical[50..51], &[2]);
        assert_eq!(&canonical[51..83], &transcript.device_public_key);
        assert_eq!(&canonical[83..148], &transcript.browser_public_key);
        assert_eq!(&canonical[148..213], &transcript.agent_public_key);
        assert_eq!(&canonical[213..245], &transcript.browser_nonce);
        assert_eq!(&canonical[245..277], &transcript.agent_nonce);

        let hash = transcript_hash(&transcript);
        assert_eq!(hex_encode(&hash), TRANSCRIPT_HASH_HEX);
    }

    #[test]
    fn session_keys_and_proofs_known_answer() {
        let transcript = kat_transcript();
        let keys = derive_session_keys(&[0x42; 32], CANONICAL_CODE, &transcript).unwrap();
        assert_eq!(hex_encode(&keys.auth), AUTH_KEY_HEX);
        assert_eq!(hex_encode(&keys.b2a), B2A_KEY_HEX);
        assert_eq!(hex_encode(&keys.a2b), A2B_KEY_HEX);

        let hash = transcript_hash(&transcript);
        let browser_proof = browser_proof(&keys.auth, &hash);
        let agent_proof = agent_proof(&keys.auth, &hash);
        assert_eq!(hex_encode(&browser_proof), BROWSER_PROOF_HEX);
        assert_eq!(hex_encode(&agent_proof), AGENT_PROOF_HEX);
        assert_eq!(keys.browser_proof(&hash), browser_proof);
        assert_eq!(keys.agent_proof(&hash), agent_proof);

        assert!(verify_proof(&browser_proof, &browser_proof));
        assert!(verify_proof(&agent_proof, &agent_proof));
        assert!(!verify_proof(&browser_proof, &agent_proof));
        let mut tampered = browser_proof;
        tampered[31] ^= 0x01;
        assert!(!verify_proof(&browser_proof, &tampered));
    }

    #[test]
    fn two_generated_keypairs_derive_same_shared_secret() {
        let alice = EphemeralSecret::generate();
        let alice_public = alice.public_key_bytes();
        let bob = EphemeralSecret::generate();
        let bob_public = bob.public_key_bytes();

        assert_eq!(alice_public[0], 0x04);
        assert_eq!(bob_public[0], 0x04);
        assert_ne!(alice_public, bob_public);

        let alice_shared = alice.shared_secret(&bob_public).unwrap();
        let bob_shared = bob.shared_secret(&alice_public).unwrap();
        assert_eq!(alice_shared, bob_shared);
    }

    #[test]
    fn ephemeral_secret_restores_from_secret_bytes() {
        let secret = [0x11u8; 32];
        let first = EphemeralSecret::from_secret_bytes(&secret).unwrap();
        let public = first.public_key_bytes();
        let second = EphemeralSecret::from_secret_bytes(&secret).unwrap();
        assert_eq!(second.public_key_bytes(), public);
    }

    #[test]
    fn ephemeral_secret_rejects_invalid_private_scalars() {
        assert_eq!(
            EphemeralSecret::from_secret_bytes(&[0u8; 32]).unwrap_err(),
            SecurityError::InvalidPrivateKey
        );
        // The P-256 group order and values above it are not valid scalars.
        let order = decode_hex_exact::<32>(
            "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
        )
        .unwrap();
        assert_eq!(
            EphemeralSecret::from_secret_bytes(&order).unwrap_err(),
            SecurityError::InvalidPrivateKey
        );
        assert_eq!(
            EphemeralSecret::from_secret_bytes(&[0xff; 32]).unwrap_err(),
            SecurityError::InvalidPrivateKey
        );
    }

    #[test]
    fn invalid_private_key_error_message() {
        assert_eq!(
            SecurityError::InvalidPrivateKey.to_string(),
            "invalid private key"
        );
    }

    #[test]
    fn try_transcript_hash_matches_kat_and_rejects_invalid_device_id() {
        let transcript = kat_transcript();
        assert_eq!(
            hex_encode(&try_transcript_hash(&transcript).unwrap()),
            TRANSCRIPT_HASH_HEX
        );
        assert_eq!(
            try_transcript_hash(&transcript).unwrap(),
            transcript_hash(&transcript)
        );

        let short_device_id = HandshakeTranscript {
            device_id: "6kvi5mdg4pr65n2".to_string(),
            ..kat_transcript()
        };
        assert_eq!(short_device_id.device_id.len(), 15);
        assert_eq!(
            try_transcript_hash(&short_device_id).unwrap_err(),
            SecurityError::InvalidHandshakeField
        );

        let non_ascii_device_id = HandshakeTranscript {
            device_id: "6kvi5mdg4pr65né".to_string(),
            ..kat_transcript()
        };
        assert_eq!(
            try_transcript_hash(&non_ascii_device_id).unwrap_err(),
            SecurityError::InvalidHandshakeField
        );
    }

    #[test]
    fn session_keys_zeroize_on_drop() {
        assert!(std::mem::needs_drop::<SessionKeys>());
    }

    #[test]
    fn shared_secret_rejects_invalid_peer_public_keys() {
        let invalid_keys = [[0u8; 65], [0x04; 65], [0x02; 65], {
            let mut key = [0u8; 65];
            key[0] = 0x04;
            key
        }];
        for peer in invalid_keys {
            let secret = EphemeralSecret::generate();
            assert_eq!(
                secret.shared_secret(&peer).unwrap_err(),
                SecurityError::InvalidPublicKey
            );
        }
    }

    #[test]
    fn derive_rejects_invalid_codes_and_transcript_fields() {
        let transcript = kat_transcript();
        let shared = [0x42; 32];
        for code in [
            "",
            "short",
            "abcdefghijklmnop",
            "ABCDEFGHIJKLMNO0",
            "ABCDEFGHIJKLMNOPQ",
            "ABCD-EFGH-IJKL-MNOP",
            "ABCDEFGHIJKLMNOé",
        ] {
            assert_eq!(
                derive_session_keys(&shared, code, &transcript).unwrap_err(),
                SecurityError::InvalidCode,
                "expected invalid code for {code:?}"
            );
        }

        let short_device_id = HandshakeTranscript {
            device_id: "short".to_string(),
            ..kat_transcript()
        };
        assert_eq!(
            derive_session_keys(&shared, CANONICAL_CODE, &short_device_id).unwrap_err(),
            SecurityError::InvalidHandshakeField
        );

        let non_ascii_device_id = HandshakeTranscript {
            device_id: "6kvi5mdg4pr65né".to_string(),
            ..kat_transcript()
        };
        assert_eq!(
            derive_session_keys(&shared, CANONICAL_CODE, &non_ascii_device_id).unwrap_err(),
            SecurityError::InvalidHandshakeField
        );
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let secret = EphemeralSecret::from_secret_bytes(&[0x11; 32]).unwrap();
        let debug = format!("{secret:?}");
        assert!(!debug.contains("11"));
        assert!(!debug.contains("11111111"));

        let keys = derive_session_keys(&[0x42; 32], CANONICAL_CODE, &kat_transcript()).unwrap();
        let debug = format!("{keys:?}");
        assert!(!debug.contains(AUTH_KEY_HEX));
        assert!(!debug.contains(B2A_KEY_HEX));
        assert!(!debug.contains(A2B_KEY_HEX));
    }
}
