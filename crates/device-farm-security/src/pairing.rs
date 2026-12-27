//! One-time pairing code generation, canonicalization, formatting, and
//! domain-separated hashing.

use crate::encoding::random_bytes;
use sha2::{Digest, Sha256};

/// Number of random bytes in a pairing code (80 bits).
pub const CODE_RANDOM_BYTES: usize = 10;
/// Number of base32 characters in a canonical pairing code.
pub const CODE_CHARS: usize = 16;
/// Number of decimal digits in an AnyDesk-style short pairing code (`XXX XXX XXX`).
pub const SHORT_CODE_DIGITS: usize = 9;

/// Generates a cryptographically uniform 9-digit pairing code (`000000000`–`999999999`)
/// using rejection sampling over OS randomness (zero modulo bias).
pub fn generate_short_pairing_code() -> String {
    const MODULUS: u32 = 1_000_000_000;
    const LIMIT: u32 = u32::MAX - (u32::MAX % MODULUS);
    loop {
        let raw = u32::from_be_bytes(random_bytes::<4>());
        if raw < LIMIT {
            return format!("{:09}", raw % MODULUS);
        }
    }
}

/// Canonicalizes a user-entered 9-digit short pairing code.
///
/// ASCII spaces, tabs, and `-` are ignored; requires exactly 9 ASCII digits.
pub fn canonicalize_short_pairing_code(input: &str) -> Option<String> {
    let mut canonical = String::with_capacity(SHORT_CODE_DIGITS);
    for byte in input.bytes() {
        match byte {
            b' ' | b'\t' | b'-' => {}
            b'0'..=b'9' => {
                if canonical.len() == SHORT_CODE_DIGITS {
                    return None;
                }
                canonical.push(byte as char);
            }
            _ => return None,
        }
    }
    (canonical.len() == SHORT_CODE_DIGITS).then_some(canonical)
}

/// Returns true when `code` is exactly 9 ASCII digits.
pub fn is_canonical_short_pairing_code(code: &str) -> bool {
    code.len() == SHORT_CODE_DIGITS && code.bytes().all(|b| b.is_ascii_digit())
}

/// Formats a canonical 9-digit code as `XXX XXX XXX` (e.g. `482 917 305`).
pub fn format_short_pairing_code(input: &str) -> Option<String> {
    let canonical = canonicalize_short_pairing_code(input)?;
    Some(format!(
        "{} {} {}",
        &canonical[0..3],
        &canonical[3..6],
        &canonical[6..9]
    ))
}

/// Domain-separated hash of a 9-digit short code for relay offer/claim lookup
/// without requiring the guest to enter a separate Device ID.
pub fn short_code_hash(code_input: &str) -> Option<[u8; 32]> {
    let canonical = canonicalize_short_pairing_code(code_input)?;
    let mut hasher = Sha256::new();
    hasher.update(b"ldf-short-code-v1");
    hasher.update([0u8]);
    hasher.update(canonical.as_bytes());
    Some(hasher.finalize().into())
}

/// Generates a canonical 16-character uppercase pairing code.
pub fn generate_canonical_pairing_code() -> String {
    encode_canonical_pairing_code(&random_bytes::<CODE_RANDOM_BYTES>())
}

/// Encodes 10 random bytes as a canonical 16-character uppercase base32 code.
pub fn encode_canonical_pairing_code(bytes: &[u8; CODE_RANDOM_BYTES]) -> String {
    data_encoding::BASE32_NOPAD.encode(bytes)
}

/// Canonicalizes user-entered pairing code text.
///
/// ASCII spaces, tabs, and `-` are ignored anywhere, lowercase letters are
/// uppercased, and exactly 16 characters from `[A-Z2-7]` are required.
pub fn canonicalize_pairing_code(input: &str) -> Option<String> {
    let mut canonical = String::with_capacity(CODE_CHARS);
    for byte in input.bytes() {
        match byte {
            b' ' | b'\t' | b'-' => {}
            b'A'..=b'Z' | b'a'..=b'z' | b'2'..=b'7' => {
                if canonical.len() == CODE_CHARS {
                    return None;
                }
                canonical.push(byte.to_ascii_uppercase() as char);
            }
            _ => return None,
        }
    }
    if canonical.len() == CODE_CHARS {
        Some(canonical)
    } else {
        None
    }
}

/// Returns true when `code` is exactly 16 uppercase base32 characters
/// (`[A-Z2-7]`), i.e. a canonical pairing code.
pub fn is_canonical_pairing_code(code: &str) -> bool {
    code.len() == CODE_CHARS
        && code
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || (b'2'..=b'7').contains(&byte))
}

/// Formats a canonical 16-character pairing code as `XXXX-XXXX-XXXX-XXXX`.
pub fn format_pairing_code(input: &str) -> Option<String> {
    if !is_canonical_pairing_code(input) {
        return None;
    }
    Some(format!(
        "{}-{}-{}-{}",
        &input[0..4],
        &input[4..8],
        &input[8..12],
        &input[12..16]
    ))
}

/// Hashes a pairing code for relay offer/claim matching.
///
/// Returns `None` if `device_id` is not a canonical 16-character lowercase
/// base32 device ID or `code_input` is not a valid pairing code.
pub fn pairing_code_hash(device_id: &str, code_input: &str) -> Option<[u8; 32]> {
    if !is_valid_device_id(device_id) {
        return None;
    }
    let canonical_code = canonicalize_pairing_code(code_input)?;
    let mut hasher = Sha256::new();
    hasher.update(b"ldf-code-v1");
    hasher.update(device_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(canonical_code.as_bytes());
    Some(hasher.finalize().into())
}

fn is_valid_device_id(device_id: &str) -> bool {
    device_id.len() == CODE_CHARS
        && device_id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || (b'2'..=b'7').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::hex_encode;

    const RFC8032_DEVICE_ID: &str = "6kvi5mdg4pr65n27";
    const CODE_HASH_HEX: &str = "b684e5196ef3236bd850fe93d17cc77f7baba05f8670d05e8378e2fa12c6e3c4";

    #[test]
    fn constants_match_specification() {
        assert_eq!(CODE_RANDOM_BYTES, 10);
        assert_eq!(CODE_CHARS, 16);
    }

    #[test]
    fn encode_canonical_pairing_code_known_answers() {
        assert_eq!(
            encode_canonical_pairing_code(&[0u8; 10]),
            "AAAAAAAAAAAAAAAA"
        );
        assert_eq!(
            encode_canonical_pairing_code(&[0xFF; 10]),
            "7777777777777777"
        );
    }

    #[test]
    fn generate_canonical_pairing_code_is_valid_and_random() {
        let a = generate_canonical_pairing_code();
        let b = generate_canonical_pairing_code();
        assert_eq!(a.len(), CODE_CHARS);
        assert_eq!(b.len(), CODE_CHARS);
        assert_eq!(canonicalize_pairing_code(&a), Some(a.clone()));
        assert_eq!(canonicalize_pairing_code(&b), Some(b.clone()));
        assert_ne!(a, b);
    }

    #[test]
    fn short_pairing_codes_generate_format_canonicalize_and_hash() {
        let a = generate_short_pairing_code();
        let b = generate_short_pairing_code();
        assert!(is_canonical_short_pairing_code(&a));
        assert!(is_canonical_short_pairing_code(&b));
        assert_ne!(a, b);
        let formatted = format_short_pairing_code(&a).expect("formatted");
        assert_eq!(formatted.len(), 11);
        assert_eq!(canonicalize_short_pairing_code(&formatted), Some(a.clone()));
        assert_eq!(
            canonicalize_short_pairing_code("482-917-305"),
            Some("482917305".to_string())
        );
        assert_eq!(
            format_short_pairing_code("482917305"),
            Some("482 917 305".to_string())
        );
        assert!(canonicalize_short_pairing_code("482 917 30").is_none());
        assert!(canonicalize_short_pairing_code("482 917 3051").is_none());
        assert!(canonicalize_short_pairing_code("482 917 30A").is_none());
        let h1 = short_code_hash("482 917 305").expect("hash");
        let h2 = short_code_hash("482917305").expect("hash");
        assert_eq!(h1, h2);
        assert_ne!(h1, short_code_hash("482 917 306").expect("hash"));
    }

    #[test]
    fn canonicalize_ignores_spaces_tabs_dashes_and_case() {
        assert_eq!(
            canonicalize_pairing_code(" abcd-efgh-ijkl-mnop "),
            Some("ABCDEFGHIJKLMNOP".to_string())
        );
        assert_eq!(
            canonicalize_pairing_code("ab cd\tefgh-ijkl-mnop"),
            Some("ABCDEFGHIJKLMNOP".to_string())
        );
        assert_eq!(
            canonicalize_pairing_code("ABCDEFGHIJKLMNOP"),
            Some("ABCDEFGHIJKLMNOP".to_string())
        );
    }

    #[test]
    fn canonicalize_rejects_invalid_lengths_alphabet_and_non_ascii() {
        for input in [
            "",
            "ABCDEFGHIJKLMNO",
            "ABCDEFGHIJKLMNOPQ",
            "AAAAAAAAAAAAAAA0",
            "AAAAAAAAAAAAAAA1",
            "AAAAAAAAAAAAAAA8",
            "AAAAAAAAAAAAAAA9",
            "ABCDEFGHIJKLMNOé",
            "ABCD!EFGHIJKLMNO",
            "ABCDEFGHIJKLMNO.",
            "ABCDEFGHIJKLMNOP\n",
            "ABCDEFGHIJKLMNOPQ",
            &"A".repeat(1000),
            &"A".repeat(10_000),
            &"a".repeat(10_000),
        ] {
            assert_eq!(
                canonicalize_pairing_code(input),
                None,
                "expected rejection for {input:?}"
            );
        }
    }

    #[test]
    fn is_canonical_pairing_code_accepts_only_16_uppercase_base32() {
        assert!(is_canonical_pairing_code("ABCDEFGHIJKLMNOP"));
        assert!(is_canonical_pairing_code("AAAAAAAAAAAAAAAA"));
        assert!(is_canonical_pairing_code("7777777777777777"));
        for input in [
            "",
            "abcdefghijklmnop",
            "Abcdefghijklmnop",
            "ABCDEFGHIJKLMNO",
            "ABCDEFGHIJKLMNOPQ",
            "ABCDEFGHIJKLMNO0",
            "ABCDEFGHIJKLMNO1",
            "ABCDEFGHIJKLMNO8",
            "ABCDEFGHIJKLMNO9",
            "ABCD-EFGH-IJKL-MNOP",
            "ABCDEFGHIJKLMNé",
            "ABCDEFGHIJKLMNOé",
        ] {
            assert!(
                !is_canonical_pairing_code(input),
                "expected rejection for {input:?}"
            );
        }
    }

    #[test]
    fn format_pairing_code_requires_valid_canonical_input() {
        assert_eq!(
            format_pairing_code("AAAAAAAAAAAAAAAA"),
            Some("AAAA-AAAA-AAAA-AAAA".to_string())
        );
        assert_eq!(
            format_pairing_code("ABCDEFGHIJKLMNOP"),
            Some("ABCD-EFGH-IJKL-MNOP".to_string())
        );
        for input in [
            "",
            "AAAAAAAA-AAAAAAAA",
            "aaaaaaaaaaaaaaaa",
            "AAAAAAAAAAAAAAA",
            "AAAAAAAAAAAAAAAAA",
            "AAAAAAAAAAAAAAA0",
            "ABCDEFGHIJKLMNOé",
        ] {
            assert_eq!(
                format_pairing_code(input),
                None,
                "expected rejection for {input:?}"
            );
        }
    }

    #[test]
    fn pairing_code_hash_known_answer() {
        let hash = pairing_code_hash(RFC8032_DEVICE_ID, "ABCDEFGHIJKLMNOP").unwrap();
        assert_eq!(hex_encode(&hash), CODE_HASH_HEX);
        assert_eq!(
            pairing_code_hash(RFC8032_DEVICE_ID, " abcd-efgh-ijkl-mnop "),
            Some(hash)
        );
    }

    #[test]
    fn pairing_code_hash_rejects_invalid_code() {
        assert_eq!(pairing_code_hash(RFC8032_DEVICE_ID, "short"), None);
        assert_eq!(
            pairing_code_hash(RFC8032_DEVICE_ID, "AAAAAAAAAAAAAAA0"),
            None
        );
        assert_eq!(
            pairing_code_hash(RFC8032_DEVICE_ID, "ABCDEFGHIJKLMNOé"),
            None
        );
    }

    #[test]
    fn pairing_code_hash_rejects_invalid_device_id() {
        for device_id in [
            "",
            "6kvi5mdg4pr65n2",
            "6kvi5mdg4pr65n278",
            "6kvi5mdg4pr65n28",
            "6KVI5MDG4PR65N27",
            "6kvi5mdg4pr65n0",
            "6kvi5mdg4pr65né",
        ] {
            assert_eq!(
                pairing_code_hash(device_id, "ABCDEFGHIJKLMNOP"),
                None,
                "expected rejection for device id {device_id:?}"
            );
        }
    }
}
