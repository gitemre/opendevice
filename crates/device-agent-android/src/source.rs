//! Replay helpers for the host prototype: turn a raw Annex-B file into a
//! loopable list of NAL frames.

use device_farm_protocol::frame::VideoNal;

use crate::splitter::NalSplitter;

/// Nominal 30 fps timestamp step.
pub const FRAME_STEP_US: u64 = 33_333;

/// True for VCL slices (types 1–5), i.e. one coded picture/frame boundary.
pub fn is_vcl(data: &[u8]) -> bool {
    data.first()
        .is_some_and(|byte| (1..=5).contains(&(byte & 0x1f)))
}

/// Parse an Annex-B byte stream into NALs with monotonic pts.
///
/// A terminating start code flushes the last NAL (live streams deliver the
/// next NAL naturally).
pub fn parse_annex_b(bytes: &[u8]) -> Vec<VideoNal> {
    let mut splitter = NalSplitter::new();
    let mut units = splitter.feed(bytes);
    // Sentinel start code flushes the trailing NAL of the file.
    units.extend(splitter.feed(&[0, 0, 1]));

    units
        .into_iter()
        .enumerate()
        .map(|(index, unit)| VideoNal {
            data: unit.data,
            pts_us: index as u64 * FRAME_STEP_US,
            is_keyframe: unit.is_keyframe,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f]); // SPS
        out.extend_from_slice(&[0, 0, 1, 0x68, 0xce]); // PPS
        out.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]); // IDR
        out.extend_from_slice(&[0, 0, 1, 0x41, 0x9a]); // delta
        out.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f]); // SPS
        out.extend_from_slice(&[0, 0, 1, 0x68, 0xce]); // PPS
        out.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]); // IDR
        out
    }

    #[test]
    fn parses_all_nals_and_flags_keyframes() {
        let nals = parse_annex_b(&stream());
        assert_eq!(nals.len(), 7);
        assert_eq!(nals[0].data, vec![0x67, 0x42, 0xc0, 0x1f]);
        assert!(!nals[0].is_keyframe);
        assert!(nals[2].is_keyframe);
        assert!(!nals[3].is_keyframe);
        assert!(nals[6].is_keyframe);
    }

    #[test]
    fn vcl_detection() {
        assert!(is_vcl(&[0x65])); // IDR
        assert!(is_vcl(&[0x41])); // non-IDR slice
        assert!(!is_vcl(&[0x67])); // SPS
        assert!(!is_vcl(&[0x68])); // PPS
        assert!(!is_vcl(&[]));
    }

    #[test]
    fn assigns_monotonic_pts() {
        let nals = parse_annex_b(&stream());
        for pair in nals.windows(2) {
            assert!(pair[0].pts_us < pair[1].pts_us);
        }
        assert_eq!(nals[0].pts_us, 0);
        assert_eq!(nals[1].pts_us, FRAME_STEP_US);
    }
}
