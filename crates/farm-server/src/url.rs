//! URL helpers shared by client examples/tests.

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Percent-encode a value for a URL query string (RFC 3986 unreserved kept).
pub fn encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

/// Build the `/ws/stream` or `/ws/preview` URL for `device_id`.
pub fn viewer_url(base: &str, device_id: &str, preview: bool) -> String {
    let base = base.trim().trim_end_matches('/');
    let endpoint = if preview { "preview" } else { "stream" };
    format!(
        "{base}/ws/{endpoint}?device_id={}",
        encode_query_value(device_id)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn produces_stream_and_preview_urls_with_trimmed_base() {
        assert_eq!(
            viewer_url(" ws://127.0.0.1:8080/ ", "fake-device", false),
            "ws://127.0.0.1:8080/ws/stream?device_id=fake-device"
        );
        assert_eq!(
            viewer_url("ws://127.0.0.1:8080/base/", "a&b", true),
            "ws://127.0.0.1:8080/base/ws/preview?device_id=a%26b"
        );
    }

    #[test]
    fn percent_encodes_device_ids_for_query_strings() {
        assert_eq!(encode_query_value("Pixel 8"), "Pixel%208");
        assert_eq!(encode_query_value("a&b=+%#?/"), "a%26b%3D%2B%25%23%3F%2F");
        assert_eq!(encode_query_value("a%20b"), "a%2520b");
        assert_eq!(encode_query_value("AZaz09-_.~"), "AZaz09-_.~");
        assert_eq!(encode_query_value("ç"), "%C3%A7");
    }
}
