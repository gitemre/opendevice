//! Pure multipart/x-mixed-replace MJPEG parser.
//!
//! This is a byte-for-byte port of `MjpegParser` from the former
//! `scripts/ios-mjpeg.mjs`: it scans for boundary tokens, skips malformed
//! parts, resynchronizes on the next boundary, and forwards JPEG payloads
//! whole (no JPEG decoding). It keeps at most one frame plus a partial header
//! buffered.

pub const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_BOUNDARY: &str = "--BoundaryString";

/// True for bytes that may legally follow a boundary token.
fn is_boundary_delimiter(byte: u8) -> bool {
    matches!(byte, b'\r' | b'\n' | b' ' | b'\t')
}

/// A complete JPEG frame: SOI marker first, EOI marker last.
fn is_jpeg(frame: &[u8]) -> bool {
    frame.len() >= 4
        && frame[0] == 0xff
        && frame[1] == 0xd8
        && frame[frame.len() - 2] == 0xff
        && frame[frame.len() - 1] == 0xd9
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_from(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > haystack.len() {
        return None;
    }
    find(&haystack[from..], needle).map(|index| index + from)
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// Extract a valid `Content-Length` from a header block, mirroring the
/// `/content-length:\s*([^\r\n]*)/i` + `^\d+$` + `Number.isSafeInteger`
/// checks from the Node implementation.
fn content_length(header: &[u8]) -> Option<usize> {
    const NEEDLE: &[u8] = b"content-length:";
    let position = find_ascii_case_insensitive(header, NEEDLE)?;
    let mut index = position + NEEDLE.len();
    while index < header.len() && header[index].is_ascii_whitespace() {
        index += 1;
    }
    let mut end = index;
    while end < header.len() && header[end] != b'\r' && header[end] != b'\n' {
        end += 1;
    }
    let value = header[index..end].trim_ascii();
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut length: usize = 0;
    for digit in value {
        length = length
            .checked_mul(10)?
            .checked_add(usize::from(digit - b'0'))?;
    }
    Some(length)
}

#[derive(Debug)]
pub struct MjpegParser {
    boundary: Vec<u8>,
    buffer: Vec<u8>,
}

impl Default for MjpegParser {
    fn default() -> Self {
        Self::new(DEFAULT_BOUNDARY)
    }
}

impl MjpegParser {
    pub fn new(boundary: &str) -> Self {
        Self {
            boundary: boundary.as_bytes().to_vec(),
            buffer: Vec::new(),
        }
    }

    /// Bytes held for the next parse step (exposed for tests).
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Feed an arbitrary chunk, returning every complete JPEG frame found.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();

        loop {
            let Some(start) = find(&self.buffer, &self.boundary) else {
                // No boundary: keep only a possible partial boundary suffix.
                let keep = self.boundary.len().saturating_sub(1);
                if self.buffer.len() > keep {
                    let cut = self.buffer.len() - keep;
                    self.buffer.drain(..cut);
                }
                return frames;
            };

            let after_boundary = start + self.boundary.len();
            let Some(&next) = self.buffer.get(after_boundary) else {
                if start > 0 {
                    self.buffer.drain(..start);
                }
                return frames;
            };
            if next == b'-' {
                let Some(&after_dash) = self.buffer.get(after_boundary + 1) else {
                    if start > 0 {
                        self.buffer.drain(..start);
                    }
                    return frames;
                };
                if after_dash == b'-' {
                    // Closing boundary (`--BoundaryString--`): discard and resync.
                    self.buffer.drain(..after_boundary + 2);
                    continue;
                }
                // A single dash is not a valid boundary suffix.
                self.buffer.drain(..after_boundary + 1);
                continue;
            }
            if !is_boundary_delimiter(next) {
                // Token with an invalid suffix (e.g. --BoundaryStringXYZ).
                self.buffer.drain(..after_boundary);
                continue;
            }

            let mut cursor = after_boundary;
            if self.buffer.get(cursor) == Some(&b'\r')
                && self.buffer.get(cursor + 1) == Some(&b'\n')
            {
                cursor += 2;
            } else if self.buffer.get(cursor) == Some(&b'\n') {
                cursor += 1;
            }

            let crlf = find_from(&self.buffer, b"\r\n\r\n", cursor);
            let lf = find_from(&self.buffer, b"\n\n", cursor);
            let (header_end, header_terminator) = match (crlf, lf) {
                (Some(crlf), Some(lf)) if crlf <= lf => (crlf, 4),
                (Some(crlf), None) => (crlf, 4),
                (Some(_), Some(lf)) => (lf, 2),
                (None, Some(lf)) => (lf, 2),
                (None, None) => {
                    if self.buffer.len().saturating_sub(cursor) > MAX_HEADER_BYTES {
                        // Never let an unterminated header grow without bound.
                        self.buffer.drain(..cursor);
                        continue;
                    }
                    if start > 0 {
                        self.buffer.drain(..start);
                    }
                    return frames;
                }
            };
            if header_end.saturating_sub(cursor) > MAX_HEADER_BYTES {
                self.buffer.drain(..header_end + header_terminator);
                continue;
            }

            let length = content_length(&self.buffer[cursor..header_end]);
            let payload_start = header_end + header_terminator;
            let Some(length) = length else {
                // Malformed part: drop this header and resync on the next boundary.
                self.buffer.drain(..payload_start);
                continue;
            };
            if length == 0 || length > MAX_FRAME_BYTES {
                self.buffer.drain(..payload_start);
                continue;
            }
            if self.buffer.len() < payload_start + length {
                if start > 0 {
                    self.buffer.drain(..start);
                }
                return frames;
            }

            let frame = &self.buffer[payload_start..payload_start + length];
            if !is_jpeg(frame) {
                // Declared length was wrong (or truncated): resync from payload.
                self.buffer.drain(..payload_start);
                continue;
            }
            frames.push(frame.to_vec());
            self.buffer.drain(..payload_start + length);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0xff, 0xd8];
        frame.extend_from_slice(payload);
        frame.extend_from_slice(&[0xff, 0xd9]);
        frame
    }

    fn part(headers: &str, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(DEFAULT_BOUNDARY.as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(headers.as_bytes());
        out.extend_from_slice(b"\r\n\r\n");
        out.extend_from_slice(body);
        out.extend_from_slice(b"\r\n");
        out
    }

    fn image_part(body: &[u8]) -> Vec<u8> {
        part(
            &format!("Content-Type: image/jpg\r\nContent-Length: {}", body.len()),
            body,
        )
    }

    fn closing() -> Vec<u8> {
        format!("{DEFAULT_BOUNDARY}--\r\n").into_bytes()
    }

    fn feed_in_chunks(data: &[u8], chunk_size: usize) -> Vec<Vec<u8>> {
        let mut parser = MjpegParser::default();
        let mut frames = Vec::new();
        for chunk in data.chunks(chunk_size.max(1)) {
            frames.extend(parser.feed(chunk));
        }
        frames
    }

    #[test]
    fn parses_a_part_one_byte_at_a_time() {
        let frame = jpeg(b"one-byte-at-a-time payload");
        let mut stream = image_part(&frame);
        stream.extend_from_slice(&closing());
        assert_eq!(feed_in_chunks(&stream, 1), vec![frame]);
    }

    #[test]
    fn parses_arbitrary_chunk_splits() {
        let frame = jpeg(b"split me anywhere");
        let mut stream = image_part(&frame);
        stream.extend_from_slice(&closing());
        for chunk_size in 1..=stream.len() {
            assert_eq!(
                feed_in_chunks(&stream, chunk_size),
                vec![frame.clone()],
                "chunk size {chunk_size}"
            );
        }
        // Every single-cut split, including cuts inside the boundary token.
        for cut in 0..=stream.len() {
            let mut parser = MjpegParser::default();
            let mut frames = parser.feed(&stream[..cut]);
            frames.extend(parser.feed(&stream[cut..]));
            assert_eq!(frames, vec![frame.clone()], "cut at {cut}");
        }
    }

    #[test]
    fn ignores_parts_without_content_length() {
        let good = jpeg(b"good");
        let mut stream = part("Content-Type: image/jpg", &jpeg(b"no length"));
        stream.extend_from_slice(&image_part(&good));
        assert_eq!(feed_in_chunks(&stream, 3), vec![good]);
    }

    #[test]
    fn rejects_malformed_content_lengths() {
        let good = jpeg(b"good");
        for headers in [
            "Content-Length: abc",
            "Content-Length: 0",
            "Content-Length: -5",
            "Content-Length: 99999999",
        ] {
            let mut stream = part(headers, &jpeg(b"bad"));
            stream.extend_from_slice(&image_part(&good));
            assert_eq!(
                feed_in_chunks(&stream, 5),
                vec![good.clone()],
                "headers {headers}"
            );
        }
    }

    #[test]
    fn resyncs_after_a_wrong_declared_length() {
        let body = jpeg(b"wrong length");
        let good = jpeg(b"good");
        let mut stream = part(&format!("Content-Length: {}", body.len() + 2), &body);
        stream.extend_from_slice(&image_part(&good));
        assert_eq!(feed_in_chunks(&stream, 7), vec![good]);
    }

    #[test]
    fn skips_invalid_boundary_suffixes() {
        let good = jpeg(b"good");
        let mut stream = b"--BoundaryStringXYZ garbage\r\n".to_vec();
        stream.extend_from_slice(&image_part(&good));
        assert_eq!(feed_in_chunks(&stream, 4), vec![good]);
    }

    #[test]
    fn handles_empty_and_garbage_input() {
        let mut parser = MjpegParser::default();
        assert!(parser.feed(b"").is_empty());
        assert!(parser.feed(b"garbage without a boundary").is_empty());
        assert!(parser.feed(&vec![b'x'; 1024 * 1024]).is_empty());
        // Without a boundary only a possible partial boundary is retained.
        assert!(parser.buffered_len() < DEFAULT_BOUNDARY.len());
        let frame = jpeg(b"still alive");
        assert_eq!(parser.feed(&image_part(&frame)), vec![frame]);
    }

    #[test]
    fn handles_lf_only_headers() {
        let frame = jpeg(b"lf headers");
        let mut stream = Vec::new();
        stream.extend_from_slice(DEFAULT_BOUNDARY.as_bytes());
        stream.extend_from_slice(b"\nContent-Type: image/jpg\nContent-Length: ");
        stream.extend_from_slice(frame.len().to_string().as_bytes());
        stream.extend_from_slice(b"\n\n");
        stream.extend_from_slice(&frame);
        assert_eq!(feed_in_chunks(&stream, 2), vec![frame]);
    }

    #[test]
    fn forwards_multiple_frames_in_one_chunk() {
        let first = jpeg(b"first");
        let second = jpeg(b"second");
        let mut stream = image_part(&first);
        stream.extend_from_slice(&image_part(&second));
        stream.extend_from_slice(&closing());
        assert_eq!(feed_in_chunks(&stream, 64), vec![first, second]);
    }
}
