//! Device identity: Ed25519 key pairs, device ID derivation, and signed
//! registration payloads.

use crate::encoding::random_bytes;
use device_farm_protocol::Platform;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

/// An Ed25519 device key pair held by the host agent.
pub struct DeviceKeypair {
    signing_key: SigningKey,
}

impl DeviceKeypair {
    /// Generates a fresh device key pair using the OS random source.
    pub fn generate() -> Self {
        Self::from_secret_bytes(random_bytes::<32>())
    }

    /// Restores a key pair from its 32-byte secret seed.
    pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
        Self {
            signing_key: SigningKey::from_bytes(&secret),
        }
    }

    /// Returns the raw 32-byte secret seed.
    pub fn secret_bytes(&self) -> [u8; 32] {
        self.signing_key.to_bytes()
    }

    /// Returns the 32-byte Ed25519 public key.
    pub fn public_key(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    /// Returns the stable device ID derived from the public key.
    pub fn device_id(&self) -> String {
        device_id_from_public_key(&self.public_key())
    }

    /// Signs a message with the device private key.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }
}

/// Derives the 16-character lowercase device ID from a 32-byte Ed25519 public
/// key.
pub fn device_id_from_public_key(public_key: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ldf-device-id-v1");
    hasher.update(public_key);
    let digest = hasher.finalize();
    data_encoding::BASE32_NOPAD
        .encode(&digest[..10])
        .to_ascii_lowercase()
}

/// Verifies a detached Ed25519 signature for `message` under `public_key`.
pub fn verify_signature(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let Ok(verifying_key) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let signature = Signature::from_bytes(signature);
    verifying_key.verify_strict(message, &signature).is_ok()
}

/// Device registration fields covered by the agent's Ed25519 signature.
pub struct RegistrationClaims<'a> {
    pub device_id: &'a str,
    pub public_key: &'a [u8; 32],
    pub name: &'a str,
    pub platform: Platform,
    pub model: Option<&'a str>,
    pub os_version: Option<&'a str>,
    pub capabilities: &'a [String],
}

fn platform_tag(platform: Platform) -> &'static str {
    match platform {
        Platform::Android => "android",
        Platform::Ios => "ios",
        Platform::EmulatorAndroid => "emulator_android",
        Platform::EmulatorIos => "emulator_ios",
    }
}

fn push_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).expect("field length exceeds u32");
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

fn push_optional(out: &mut Vec<u8>, value: Option<&[u8]>) {
    match value {
        None => out.push(0),
        Some(bytes) => {
            out.push(1);
            push_len_prefixed(out, bytes);
        }
    }
}

/// Builds the canonical byte payload signed by a device during registration.
pub fn registration_payload(challenge: &[u8; 32], claims: &RegistrationClaims<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"ldf-register-v1");
    out.extend_from_slice(challenge);
    push_len_prefixed(&mut out, claims.device_id.as_bytes());
    push_len_prefixed(&mut out, claims.public_key.as_slice());
    push_len_prefixed(&mut out, claims.name.as_bytes());
    push_len_prefixed(&mut out, platform_tag(claims.platform).as_bytes());
    push_optional(&mut out, claims.model.map(str::as_bytes));
    push_optional(&mut out, claims.os_version.map(str::as_bytes));
    let count = u32::try_from(claims.capabilities.len()).expect("capability count exceeds u32");
    out.extend_from_slice(&count.to_be_bytes());
    for capability in claims.capabilities {
        push_len_prefixed(&mut out, capability.as_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::{decode_hex_exact, hex_encode};
    use device_farm_protocol::Platform;

    const RFC8032_SECRET_HEX: &str =
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
    const RFC8032_PUBLIC_HEX: &str =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const RFC8032_DEVICE_ID: &str = "6kvi5mdg4pr65n27";

    fn rfc8032_keypair() -> DeviceKeypair {
        let secret = decode_hex_exact::<32>(RFC8032_SECRET_HEX).unwrap();
        DeviceKeypair::from_secret_bytes(secret)
    }

    fn sample_claims<'a>(
        capabilities: &'a [String],
        device_id: &'a str,
        public_key: &'a [u8; 32],
    ) -> RegistrationClaims<'a> {
        RegistrationClaims {
            device_id,
            public_key,
            name: "Pixel 8",
            platform: Platform::Android,
            model: Some("Pixel 8 Pro"),
            os_version: Some("14"),
            capabilities,
        }
    }

    #[test]
    fn rfc8032_vector_derives_expected_public_key_and_device_id() {
        let keypair = rfc8032_keypair();
        assert_eq!(hex_encode(&keypair.secret_bytes()), RFC8032_SECRET_HEX);
        assert_eq!(hex_encode(&keypair.public_key()), RFC8032_PUBLIC_HEX);
        assert_eq!(keypair.device_id(), RFC8032_DEVICE_ID);
        assert_eq!(
            device_id_from_public_key(&keypair.public_key()),
            RFC8032_DEVICE_ID
        );
    }

    #[test]
    fn generate_produces_distinct_keypairs_and_valid_ids() {
        let a = DeviceKeypair::generate();
        let b = DeviceKeypair::generate();
        assert_ne!(a.secret_bytes(), b.secret_bytes());
        assert_ne!(a.public_key(), b.public_key());
        assert_eq!(a.device_id().len(), 16);
        assert_eq!(b.device_id().len(), 16);
        assert!(
            DeviceKeypair::from_secret_bytes(a.secret_bytes()).secret_bytes() == a.secret_bytes()
        );
    }

    #[test]
    fn sign_and_verify_roundtrip_and_tamper_rejected() {
        let keypair = rfc8032_keypair();
        let message = b"registration challenge";
        let signature = keypair.sign(message);

        assert!(verify_signature(&keypair.public_key(), message, &signature));
        assert!(!verify_signature(
            &keypair.public_key(),
            b"registration challenge!",
            &signature
        ));

        let mut bad_signature = signature;
        bad_signature[0] ^= 0x01;
        assert!(!verify_signature(
            &keypair.public_key(),
            message,
            &bad_signature
        ));

        let mut bad_public_key = keypair.public_key();
        bad_public_key[0] ^= 0x01;
        assert!(!verify_signature(&bad_public_key, message, &signature));
    }

    #[test]
    fn registration_payload_is_deterministic_for_same_inputs() {
        let keypair = rfc8032_keypair();
        let challenge = [0x42u8; 32];
        let capabilities = vec!["screen".to_string(), "input".to_string()];
        let public_key = keypair.public_key();
        let claims = sample_claims(&capabilities, RFC8032_DEVICE_ID, &public_key);
        assert_eq!(
            registration_payload(&challenge, &claims),
            registration_payload(&challenge, &claims)
        );
    }

    #[test]
    fn registration_payload_changes_with_every_field() {
        let keypair = rfc8032_keypair();
        let public_key = keypair.public_key();
        let challenge = [0x42u8; 32];
        let capabilities = vec!["screen".to_string()];
        let base = sample_claims(&capabilities, RFC8032_DEVICE_ID, &public_key);
        let base_payload = registration_payload(&challenge, &base);

        let mut other_challenge = challenge;
        other_challenge[0] ^= 0x01;
        assert_ne!(registration_payload(&other_challenge, &base), base_payload);

        let changed_name = RegistrationClaims {
            name: "Pixel 9",
            ..base
        };
        assert_ne!(
            registration_payload(&challenge, &changed_name),
            base_payload
        );

        let model_none = RegistrationClaims {
            model: None,
            ..base
        };
        let model_other = RegistrationClaims {
            model: Some("Pixel 8"),
            ..base
        };
        assert_ne!(registration_payload(&challenge, &model_none), base_payload);
        assert_ne!(registration_payload(&challenge, &model_other), base_payload);
        assert_ne!(
            registration_payload(&challenge, &model_none),
            registration_payload(&challenge, &model_other)
        );

        let os_none = RegistrationClaims {
            os_version: None,
            ..base
        };
        let os_other = RegistrationClaims {
            os_version: Some("15"),
            ..base
        };
        assert_ne!(registration_payload(&challenge, &os_none), base_payload);
        assert_ne!(
            registration_payload(&challenge, &os_other),
            registration_payload(&challenge, &os_none)
        );

        let other_caps = vec!["screen".to_string(), "input".to_string()];
        let caps_changed = RegistrationClaims {
            capabilities: &other_caps,
            ..base
        };
        assert_ne!(
            registration_payload(&challenge, &caps_changed),
            base_payload
        );

        let empty_caps: Vec<String> = Vec::new();
        let caps_empty = RegistrationClaims {
            capabilities: &empty_caps,
            ..base
        };
        assert_ne!(registration_payload(&challenge, &caps_empty), base_payload);

        for platform in [
            Platform::Ios,
            Platform::EmulatorAndroid,
            Platform::EmulatorIos,
        ] {
            let claims = RegistrationClaims { platform, ..base };
            let payload = registration_payload(&challenge, &claims);
            assert_ne!(payload, base_payload);
            for previous in [
                Platform::Android,
                Platform::Ios,
                Platform::EmulatorAndroid,
                Platform::EmulatorIos,
            ] {
                if previous == platform {
                    continue;
                }
                let other = RegistrationClaims {
                    platform: previous,
                    ..base
                };
                assert_ne!(payload, registration_payload(&challenge, &other));
            }
        }
    }

    #[test]
    fn registration_payload_encodes_platform_tags_and_fields() {
        let keypair = rfc8032_keypair();
        let public_key = keypair.public_key();
        let challenge = [0x11u8; 32];
        let capabilities = vec!["screen".to_string()];
        let claims = RegistrationClaims {
            device_id: RFC8032_DEVICE_ID,
            public_key: &public_key,
            name: "Pixel 8",
            platform: Platform::EmulatorIos,
            model: None,
            os_version: Some("17.2"),
            capabilities: &capabilities,
        };
        let payload = registration_payload(&challenge, &claims);
        assert!(payload.starts_with(b"ldf-register-v1"));
        assert_eq!(&payload[15..47], &challenge);
        let rest = &payload[47..];
        let needle = b"emulator_ios";
        assert!(rest.windows(needle.len()).any(|window| window == needle));
    }
}
