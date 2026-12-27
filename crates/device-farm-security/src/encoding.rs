//! Hex and cryptographically secure random-byte helpers.

use rand::RngCore;
use rand::rngs::OsRng;

/// Encodes bytes as lowercase hexadecimal.
pub fn hex_encode(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// Decodes exactly `N` bytes from hexadecimal, rejecting wrong lengths and
/// non-hex characters.
pub fn decode_hex_exact<const N: usize>(input: &str) -> Option<[u8; N]> {
    if input.len() != N.checked_mul(2)? {
        return None;
    }
    let decoded = hex::decode(input).ok()?;
    decoded.try_into().ok()
}

/// Returns `N` cryptographically secure random bytes from the OS RNG.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    let mut rng = OsRng;
    rng.fill_bytes(&mut bytes);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_encode_and_decode_exact_roundtrip() {
        assert_eq!(hex_encode(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(
            decode_hex_exact::<4>("000fa5ff"),
            Some([0x00, 0x0f, 0xa5, 0xff])
        );
        assert_eq!(decode_hex_exact::<0>(""), Some([]));
    }

    #[test]
    fn decode_hex_exact_rejects_wrong_length_and_invalid_chars() {
        assert_eq!(decode_hex_exact::<4>("000fa5"), None);
        assert_eq!(decode_hex_exact::<4>("000fa5fff"), None);
        assert_eq!(decode_hex_exact::<2>("000"), None);
        assert_eq!(decode_hex_exact::<2>("zzzz"), None);
        assert_eq!(decode_hex_exact::<2>("00 0"), None);
        assert_eq!(decode_hex_exact::<2>(" 000"), None);
    }

    #[test]
    fn random_bytes_fills_requested_length() {
        let a = random_bytes::<32>();
        let b = random_bytes::<32>();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert_ne!(a, b);
        assert_eq!(random_bytes::<0>(), [] as [u8; 0]);
    }
}
