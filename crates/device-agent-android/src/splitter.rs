//! Re-exports of the shared streaming Annex-B → NAL splitter.

pub use device_log_util::splitter::{NalSplitter, NalUnit};

#[cfg(test)]
mod tests {
    use super::*;

    /// SPS, PPS, IDR, then a non-IDR slice (mixed 3/4-byte start codes).
    fn annex_b_stream() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e]);
        out.extend_from_slice(&[0, 0, 1, 0x68, 0xce]);
        out.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        out.extend_from_slice(&[0, 0, 1, 0x41, 0x9a]);
        // Sentinel start code: flushes the last NAL in one-shot tests. A live
        // stream would deliver the next NAL naturally.
        out.extend_from_slice(&[0, 0, 1]);
        out
    }

    #[test]
    fn whole_feed_matches_byte_at_a_time() {
        let stream = annex_b_stream();

        let mut whole = NalSplitter::new();
        let expected = whole.feed(&stream);
        assert_eq!(expected.len(), 4);
        assert_eq!(expected[0].data, vec![0x67, 0x42, 0x00, 0x1e]);
        assert!(!expected[0].is_keyframe);
        assert_eq!(expected[1].data, vec![0x68, 0xce]);
        assert_eq!(expected[2].data, vec![0x65, 0x88, 0x84]);
        assert!(expected[2].is_keyframe);
        assert_eq!(expected[3].data, vec![0x41, 0x9a]);
        assert!(!expected[3].is_keyframe);

        let mut chunked = NalSplitter::new();
        let mut got = Vec::new();
        for byte in stream {
            got.extend(chunked.feed(&[byte]));
        }
        assert_eq!(got, expected);
    }

    #[test]
    fn partial_nal_waits_for_next_start_code() {
        let mut splitter = NalSplitter::new();
        assert!(splitter.feed(&[0, 0, 1, 0x67, 0x42]).is_empty());

        let out = splitter.feed(&[0, 0, 1, 0x65]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, vec![0x67, 0x42]);

        let out = splitter.feed(&[0, 0, 1]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, vec![0x65]);
        assert!(out[0].is_keyframe);
    }

    #[test]
    fn leading_garbage_before_first_start_code_is_ignored() {
        let mut splitter = NalSplitter::new();
        let out = splitter.feed(&[0xde, 0xad, 0, 0, 1, 0x41, 0x01, 0, 0, 1, 0x65]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, vec![0x41, 0x01]);
        assert!(!out[0].is_keyframe);
    }
}
