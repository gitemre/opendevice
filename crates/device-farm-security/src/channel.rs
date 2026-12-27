//! Sequence-numbered AES-256-GCM encrypted envelope channel.

use crate::handshake::{SecurityError, SessionKeys};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};

/// Version byte at the start of every encrypted envelope.
pub const ENVELOPE_VERSION: u8 = 1;
/// Kind byte for encrypted data envelopes.
pub const ENVELOPE_KIND_DATA: u8 = 1;
/// Bytes in the authenticated envelope header (`version || kind || seq`).
pub const ENVELOPE_HEADER_BYTES: usize = 10;
/// AES-256-GCM authentication tag length.
pub const GCM_TAG_BYTES: usize = 16;
/// Maximum plaintext size accepted or emitted by the channel.
pub const MAX_PLAINTEXT_BYTES: usize = 1_048_576;
/// Maximum envelope size (`header + max plaintext + tag`).
pub const MAX_ENVELOPE_BYTES: usize = ENVELOPE_HEADER_BYTES + MAX_PLAINTEXT_BYTES + GCM_TAG_BYTES;

/// One direction-pinned encrypted channel with strict send/receive sequence
/// counters starting at zero.
pub struct EncryptedChannel {
    send_cipher: Aes256Gcm,
    recv_cipher: Aes256Gcm,
    send_seq: u64,
    recv_seq: u64,
}

impl std::fmt::Debug for EncryptedChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptedChannel")
            .field("send_seq", &self.send_seq)
            .field("recv_seq", &self.recv_seq)
            .finish_non_exhaustive()
    }
}

fn cipher_from_key(key: &[u8; 32]) -> Aes256Gcm {
    Aes256Gcm::new_from_slice(key).expect("AES-256-GCM accepts 32-byte keys")
}

fn nonce_for_sequence(sequence: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&sequence.to_be_bytes());
    nonce
}

impl EncryptedChannel {
    /// Creates a channel for the browser side: sends with `b2a`, receives with
    /// `a2b`.
    pub fn new_browser(keys: &SessionKeys) -> Self {
        Self {
            send_cipher: cipher_from_key(&keys.b2a),
            recv_cipher: cipher_from_key(&keys.a2b),
            send_seq: 0,
            recv_seq: 0,
        }
    }

    /// Creates a channel for the agent side: sends with `a2b`, receives with
    /// `b2a`.
    pub fn new_agent(keys: &SessionKeys) -> Self {
        Self {
            send_cipher: cipher_from_key(&keys.a2b),
            recv_cipher: cipher_from_key(&keys.b2a),
            send_seq: 0,
            recv_seq: 0,
        }
    }

    /// Encrypts `plaintext` into `[version][kind][seq][ciphertext + tag]`.
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, SecurityError> {
        if plaintext.len() > MAX_PLAINTEXT_BYTES {
            return Err(SecurityError::EnvelopeTooLarge);
        }
        let sequence = self.send_seq;
        let next_sequence = sequence
            .checked_add(1)
            .ok_or(SecurityError::SequenceMismatch)?;

        let mut header = [0u8; ENVELOPE_HEADER_BYTES];
        header[0] = ENVELOPE_VERSION;
        header[1] = ENVELOPE_KIND_DATA;
        header[2..].copy_from_slice(&sequence.to_be_bytes());

        let nonce_bytes = nonce_for_sequence(sequence);
        let ciphertext = self
            .send_cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &header,
                },
            )
            .map_err(|_| SecurityError::EnvelopeAuth)?;

        let mut envelope = Vec::with_capacity(ENVELOPE_HEADER_BYTES + ciphertext.len());
        envelope.extend_from_slice(&header);
        envelope.extend_from_slice(&ciphertext);
        self.send_seq = next_sequence;
        Ok(envelope)
    }

    /// Authenticates and decrypts an envelope, requiring the exact next
    /// receive sequence number.
    pub fn open(&mut self, envelope: &[u8]) -> Result<Vec<u8>, SecurityError> {
        if envelope.len() > MAX_ENVELOPE_BYTES {
            return Err(SecurityError::EnvelopeTooLarge);
        }
        if envelope.len() < ENVELOPE_HEADER_BYTES + GCM_TAG_BYTES {
            return Err(SecurityError::EnvelopeMalformed);
        }
        if envelope[0] != ENVELOPE_VERSION || envelope[1] != ENVELOPE_KIND_DATA {
            return Err(SecurityError::EnvelopeMalformed);
        }

        let header = &envelope[..ENVELOPE_HEADER_BYTES];
        let sequence = u64::from_be_bytes(
            header[2..10]
                .try_into()
                .map_err(|_| SecurityError::EnvelopeMalformed)?,
        );
        if sequence != self.recv_seq {
            return Err(SecurityError::SequenceMismatch);
        }
        let next_sequence = self
            .recv_seq
            .checked_add(1)
            .ok_or(SecurityError::SequenceMismatch)?;

        let nonce_bytes = nonce_for_sequence(sequence);
        let plaintext = self
            .recv_cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &envelope[ENVELOPE_HEADER_BYTES..],
                    aad: header,
                },
            )
            .map_err(|_| SecurityError::EnvelopeAuth)?;
        if plaintext.len() > MAX_PLAINTEXT_BYTES {
            return Err(SecurityError::EnvelopeTooLarge);
        }
        self.recv_seq = next_sequence;
        Ok(plaintext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::{decode_hex_exact, hex_encode};

    const B2A_KEY_HEX: &str = "c0418312936a0922f2564af30281a60a98cc024dace740a29e57b3a6460dd233";
    const A2B_KEY_HEX: &str = "d1f9a0fef661622927df71b1f9ed9e8997d0a66cc2a3e7d97f10730eceef171e";
    const ENVELOPE_KAT_HEX: &str = "01010000000000000000fb95d87308f6a1113ade2b4deb7fdcdb790e35d834";

    fn kat_keys() -> SessionKeys {
        SessionKeys {
            auth: [0u8; 32],
            b2a: decode_hex_exact::<32>(B2A_KEY_HEX).unwrap(),
            a2b: decode_hex_exact::<32>(A2B_KEY_HEX).unwrap(),
        }
    }

    #[test]
    fn envelope_known_answer() {
        let keys = kat_keys();
        let mut browser = EncryptedChannel::new_browser(&keys);
        let mut agent = EncryptedChannel::new_agent(&keys);

        let envelope = browser.seal(b"hello").unwrap();
        assert_eq!(hex_encode(&envelope), ENVELOPE_KAT_HEX);
        assert_eq!(agent.open(&envelope).unwrap(), b"hello");
    }

    #[test]
    fn both_directions_roundtrip_with_incrementing_sequences() {
        let keys = kat_keys();
        let mut browser = EncryptedChannel::new_browser(&keys);
        let mut agent = EncryptedChannel::new_agent(&keys);

        let first = browser.seal(b"one").unwrap();
        let second = browser.seal(b"two").unwrap();
        assert_eq!(&first[..10], &[1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&second[..10], &[1, 1, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(agent.open(&first).unwrap(), b"one");
        assert_eq!(agent.open(&second).unwrap(), b"two");

        let reply_one = agent.seal(b"alpha").unwrap();
        let reply_two = agent.seal(b"beta").unwrap();
        assert_eq!(&reply_one[..10], &[1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&reply_two[..10], &[1, 1, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(browser.open(&reply_one).unwrap(), b"alpha");
        assert_eq!(browser.open(&reply_two).unwrap(), b"beta");
    }

    #[test]
    fn empty_plaintext_roundtrips() {
        let keys = kat_keys();
        let mut browser = EncryptedChannel::new_browser(&keys);
        let mut agent = EncryptedChannel::new_agent(&keys);
        let envelope = browser.seal(b"").unwrap();
        assert_eq!(envelope.len(), 26);
        assert_eq!(agent.open(&envelope).unwrap(), b"");
    }

    #[test]
    fn tampered_envelopes_fail_authentication_without_advancing_sequence() {
        let keys = kat_keys();
        let mut browser = EncryptedChannel::new_browser(&keys);
        let valid = browser.seal(b"payload").unwrap();

        let mut cases = Vec::new();
        let mut tampered_tag = valid.clone();
        *tampered_tag.last_mut().unwrap() ^= 0x01;
        cases.push(tampered_tag);
        let mut tampered_body = valid.clone();
        tampered_body[10] ^= 0x01;
        cases.push(tampered_body);

        for envelope in cases {
            let mut agent = EncryptedChannel::new_agent(&keys);
            assert_eq!(
                agent.open(&envelope).unwrap_err(),
                SecurityError::EnvelopeAuth
            );
            assert_eq!(agent.open(&valid).unwrap(), b"payload");
        }
    }

    #[test]
    fn wrong_key_fails_authentication() {
        let mut wrong_keys = kat_keys();
        wrong_keys.b2a[0] ^= 0x01;
        let mut browser = EncryptedChannel::new_browser(&wrong_keys);
        let mut agent = EncryptedChannel::new_agent(&kat_keys());
        let envelope = browser.seal(b"hello").unwrap();
        assert_eq!(
            agent.open(&envelope).unwrap_err(),
            SecurityError::EnvelopeAuth
        );
    }

    #[test]
    fn sequence_skip_and_replay_fail() {
        let keys = kat_keys();
        let mut browser = EncryptedChannel::new_browser(&keys);
        let mut agent = EncryptedChannel::new_agent(&keys);
        let first = browser.seal(b"first").unwrap();
        let second = browser.seal(b"second").unwrap();

        assert_eq!(
            agent.open(&second).unwrap_err(),
            SecurityError::SequenceMismatch
        );
        assert_eq!(agent.open(&first).unwrap(), b"first");
        assert_eq!(
            agent.open(&first).unwrap_err(),
            SecurityError::SequenceMismatch
        );
        assert_eq!(agent.open(&second).unwrap(), b"second");
        assert_eq!(
            agent.open(&second).unwrap_err(),
            SecurityError::SequenceMismatch
        );
    }

    #[test]
    fn malformed_headers_and_truncated_envelopes_rejected() {
        let keys = kat_keys();
        let mut browser = EncryptedChannel::new_browser(&keys);
        let valid = browser.seal(b"hello").unwrap();

        let mut bad_version = valid.clone();
        bad_version[0] = 2;
        let mut bad_kind = valid.clone();
        bad_kind[1] = 2;

        for envelope in [bad_version, bad_kind] {
            let mut agent = EncryptedChannel::new_agent(&keys);
            assert_eq!(
                agent.open(&envelope).unwrap_err(),
                SecurityError::EnvelopeMalformed
            );
        }

        for len in 0..26 {
            let mut agent = EncryptedChannel::new_agent(&keys);
            let envelope = vec![0u8; len];
            assert_eq!(
                agent.open(&envelope).unwrap_err(),
                SecurityError::EnvelopeMalformed,
                "expected malformed for length {len}"
            );
        }

        let mut truncated_tag = valid.clone();
        truncated_tag.truncate(valid.len() - 1);
        let mut agent = EncryptedChannel::new_agent(&keys);
        assert_eq!(
            agent.open(&truncated_tag).unwrap_err(),
            SecurityError::EnvelopeAuth
        );

        let mut truncated_header = valid.clone();
        truncated_header.truncate(ENVELOPE_HEADER_BYTES);
        let mut agent = EncryptedChannel::new_agent(&keys);
        assert_eq!(
            agent.open(&truncated_header).unwrap_err(),
            SecurityError::EnvelopeMalformed
        );
    }

    #[test]
    fn oversize_plaintext_and_envelope_rejected() {
        let keys = kat_keys();
        let mut browser = EncryptedChannel::new_browser(&keys);
        let mut agent = EncryptedChannel::new_agent(&keys);

        let max_plaintext = vec![0x5au8; MAX_PLAINTEXT_BYTES];
        let envelope = browser.seal(&max_plaintext).unwrap();
        assert_eq!(
            envelope.len(),
            ENVELOPE_HEADER_BYTES + MAX_PLAINTEXT_BYTES + 16
        );
        assert_eq!(agent.open(&envelope).unwrap(), max_plaintext);

        assert_eq!(
            browser
                .seal(&vec![0u8; MAX_PLAINTEXT_BYTES + 1])
                .unwrap_err(),
            SecurityError::EnvelopeTooLarge
        );

        let oversized_envelope = vec![0u8; ENVELOPE_HEADER_BYTES + MAX_PLAINTEXT_BYTES + 16 + 1];
        assert_eq!(
            agent.open(&oversized_envelope).unwrap_err(),
            SecurityError::EnvelopeTooLarge
        );
    }

    #[test]
    fn debug_output_redacts_keys() {
        let debug = format!("{:?}", EncryptedChannel::new_browser(&kat_keys()));
        assert!(!debug.contains(B2A_KEY_HEX));
        assert!(!debug.contains(A2B_KEY_HEX));
    }
}
