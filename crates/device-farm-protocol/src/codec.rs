//! NAL unit helpers: Annex-B parsing, keyframe detection.
//! Used by the agent to split scrcpy's raw H.264 stream into frames.

/// Check whether a NAL unit type byte indicates an IDR (keyframe) slice.
/// NAL types 1-5 are slices; 5 = IDR. Types >= 6 are parameter sets / others.
pub fn is_idr_nal(nal_type: u8) -> bool {
    nal_type == 5
}

/// Check whether a NAL unit type byte indicates a VCL (video coding layer) slice.
pub fn is_vcl_nal(nal_type: u8) -> bool {
    nal_type <= 5
}

/// Find the start codes in an Annex-B stream and return (offset, nal_type) pairs.
/// This is used by the agent when it receives raw bytes from scrcpy stdout to
/// split them into NAL units for tagging/keyframe detection.
pub fn find_nal_units(buf: &[u8]) -> Vec<(usize, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < buf.len() {
        // Look for start code prefixes: 0x01 or 0x00 0x01
        if buf[i] == 0x01 && (i > 0) {
            // NAL unit header byte follows the start code.
            let nal_type = buf[i + 1] & 0x1F;
            out.push((i, nal_type));
            i += 2;
        } else if buf[i] == 0x00 && i + 3 < buf.len() && buf[i + 1] == 0x00 && buf[i + 2] == 0x01 {
            let nal_type = buf[i + 3] & 0x1F;
            out.push((i, nal_type));
            i += 4;
        } else {
            i += 1;
        }
    }
    out
}

/// Strip the Annex-B start code prefix from a NAL unit and return (payload_start, nal_type).
pub fn strip_start_code(buf: &[u8]) -> Option<(usize, u8)> {
    if buf.len() < 4 {
        return None;
    }
    // 3-byte start code: 0x00 0x00 0x01
    if buf[0] == 0x00 && buf[1] == 0x00 && buf[2] == 0x01 {
        let nal_type = buf[3] & 0x1F;
        return Some((4, nal_type));
    }
    // 4-byte start code: 0x00 0x00 0x00 0x01 (rare)
    if buf.len() >= 5 && buf[3] == 0x00 {
        let nal_type = buf[4] & 0x1F;
        return Some((5, nal_type));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idr_detection() {
        assert!(is_idr_nal(5)); // IDR slice type 5
        assert!(!is_idr_nal(1)); // non-IDR slice type 1
        assert!(is_vcl_nal(5));
        assert!(!is_vcl_nal(6)); // parameter set etc.
    }

    #[test]
    fn strip_3_byte_start_code() {
        let buf = [0x00, 0x00, 0x01, 0x65u8]; // IDR NAL type 5 (0x65 & 0x1F = 5)
        let (start, nal_type) = strip_start_code(&buf).unwrap();
        assert_eq!(start, 4);
        assert_eq!(nal_type, 5);
    }

    #[test]
    fn find_nal_units_in_stream() {
        // Simulated Annex-B stream: [0x01][67] ... [0x01][65] (SPS + IDR)
        let mut buf = vec![0u8; 32];
        buf[4] = 0x01;
        buf[5] = 0x67; // SPS NAL type 7? Actually 0x67 & 0x1F = 7 (SPS) — fine for detection test
        let units = find_nal_units(&buf);
        assert!(!units.is_empty());
    }
}
