//! Streaming Annex-B → NAL units.

/// One H.264 NAL unit (start code stripped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NalUnit {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
}

/// Streaming splitter: feed arbitrary chunks, get complete NAL units back.
#[derive(Debug, Default)]
pub struct NalSplitter {
    buf: Vec<u8>,
}

impl NalSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append `chunk`; return every NAL unit that is now complete.
    ///
    /// A NAL is complete once the next start code is observed; the trailing
    /// NAL of a chunk stays buffered until more data arrives. Leading garbage
    /// before the first start code is dropped.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<NalUnit> {
        self.buf.extend_from_slice(chunk);
        let starts = find_start_codes(&self.buf);

        if starts.is_empty() {
            // Keep a possible partial start code prefix (at most 3 bytes).
            if self.buf.len() > 3 {
                let drain = self.buf.len() - 3;
                self.buf.drain(..drain);
            }
            return Vec::new();
        }

        let mut out = Vec::with_capacity(starts.len().saturating_sub(1));
        for pair in starts.windows(2) {
            let (_, payload_start) = pair[0];
            let (next_start, _) = pair[1];
            if payload_start >= next_start {
                continue; // empty NAL between adjacent start codes
            }
            let data = self.buf[payload_start..next_start].to_vec();
            let is_keyframe = data.first().is_some_and(|byte| byte & 0x1F == 5);
            out.push(NalUnit { data, is_keyframe });
        }

        // Keep the last start code and its (still incomplete) NAL.
        let keep = starts.last().expect("starts is non-empty").0;
        self.buf.drain(..keep);
        out
    }
}

/// Find Annex-B start codes: `(start_offset, payload_offset)`.
///
/// A 4-byte code (`00 00 00 01`) is reported from its first zero so that zero
/// is not mistaken for NAL payload.
fn find_start_codes(buf: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 <= buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let start = if i > 0 && buf[i - 1] == 0 { i - 1 } else { i };
            out.push((start, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    out
}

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
