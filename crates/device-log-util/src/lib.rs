//! Shared device log helpers: bounded line reading, sanitizing, syslog
//! parsing, rate limiting, and Annex-B NAL splitting.

pub mod splitter;

pub use splitter::{NalSplitter, NalUnit};

use std::time::{Duration, Instant};

use device_farm_protocol::frame::MAX_LOG_LINE_BYTES;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

/// Bounded source → client log channel capacity. Full channels drop lines
/// instead of applying backpressure to video capture.
pub const LOG_CHANNEL_CAPACITY: usize = 256;
/// Default per-source log rate (lines/second) used to protect video/input.
pub const LOG_LINES_PER_SECOND: u32 = 40;
/// Maximum raw bytes buffered for one source log line before discarding the
/// rest of the line. Twice the wire limit leaves room for JSON wrappers.
pub const LOG_SOURCE_MAX_LINE_BYTES: usize = 8 * 1024;

/// Newline-delimited reader over arbitrary bytes with a hard per-line byte cap.
/// Invalid UTF-8 is replaced rather than treated as an I/O error (native
/// logcat output is not guaranteed to be UTF-8), and overlong lines are
/// truncated while the remainder is drained through the newline.
pub struct BoundedLineReader<R> {
    reader: BufReader<R>,
    max_line_bytes: usize,
}

impl<R: AsyncRead + Unpin> BoundedLineReader<R> {
    pub fn new(reader: R, max_line_bytes: usize) -> Self {
        Self {
            reader: BufReader::new(reader),
            max_line_bytes: max_line_bytes.max(1),
        }
    }

    pub async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        let mut out = Vec::new();
        let mut saw_any = false;
        let mut truncated = false;
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if !saw_any {
                    return Ok(None);
                }
                return Ok(Some(String::from_utf8_lossy(&out).into_owned()));
            }
            saw_any = true;
            let (take, found_newline) = match available.iter().position(|&b| b == b'\n') {
                Some(pos) => (pos, true),
                None => (available.len(), false),
            };
            if !truncated {
                let room = self.max_line_bytes.saturating_sub(out.len());
                let keep = take.min(room);
                out.extend_from_slice(&available[..keep]);
                if keep < take {
                    truncated = true;
                }
            }
            let consumed = if found_newline { take + 1 } else { take };
            self.reader.consume(consumed);
            if found_newline {
                return Ok(Some(String::from_utf8_lossy(&out).into_owned()));
            }
        }
    }
}

/// Normalize one raw log line: strip trailing CR/LF, collapse embedded
/// newlines/tabs/control chars into spaces so one `DeviceLog` frame is always a
/// single line, drop blank lines, and truncate at `MAX_LOG_LINE_BYTES` on a
/// UTF-8 character boundary.
pub fn sanitize_log_line(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return None;
    }
    let single_line: std::borrow::Cow<'_, str> = if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        let cleaned: String = trimmed
            .chars()
            .map(|ch| {
                if ch == '\r' || ch == '\n' || ch == '\t' || ch.is_control() {
                    ' '
                } else {
                    ch
                }
            })
            .collect();
        std::borrow::Cow::Owned(cleaned)
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    let line = single_line.trim_end();
    if line.trim().is_empty() {
        return None;
    }
    if line.len() <= MAX_LOG_LINE_BYTES {
        return Some(line.to_string());
    }
    let mut end = MAX_LOG_LINE_BYTES;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        None
    } else {
        Some(line[..end].to_string())
    }
}

/// Parse one `go-ios syslog` JSON line (`{"msg":"..."}`) into its message.
/// Non-JSON lines are passed through so plain syslog output still works.
pub fn parse_ios_syslog_line(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(msg) = value.get("msg").and_then(serde_json::Value::as_str)
    {
        return sanitize_log_line(msg);
    }
    sanitize_log_line(trimmed)
}

/// Token-bucket limiter for log sources: a burst of up to `lines_per_second`
/// lines is allowed, then the bucket refills at that rate. Excess lines are
/// dropped rather than slept on, so log volume never stalls video forwarding.
#[derive(Debug)]
pub struct LogRateLimiter {
    tokens: f64,
    capacity: f64,
    refill_per_second: f64,
    last: Instant,
}

impl LogRateLimiter {
    pub fn new(lines_per_second: u32) -> Self {
        let rate = f64::from(lines_per_second.max(1));
        Self {
            tokens: rate,
            capacity: rate,
            refill_per_second: rate,
            last: Instant::now(),
        }
    }

    pub fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    pub fn allow_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last);
        if elapsed > Duration::ZERO {
            self.tokens =
                (self.tokens + elapsed.as_secs_f64() * self.refill_per_second).min(self.capacity);
            self.last = now;
        }
        // Tolerate float rounding at exact refill boundaries (e.g. 25 ms at 40/s).
        if self.tokens + 1e-9 >= 1.0 {
            self.tokens = (self.tokens - 1.0).max(0.0);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_trims_newlines_and_drops_blank_lines() {
        assert_eq!(
            sanitize_log_line("hello world\r\n").as_deref(),
            Some("hello world")
        );
        assert_eq!(sanitize_log_line("\n\r").as_deref(), None);
        assert_eq!(sanitize_log_line("   ").as_deref(), None);
    }

    #[test]
    fn sanitize_collapses_embedded_newlines_into_single_line() {
        let multi = "bluetoothd: peers: (\n    item1,\r\n    item2\n) mode: 10\n";
        let cleaned = sanitize_log_line(multi).expect("cleaned line");
        assert!(!cleaned.contains('\n'), "{cleaned:?}");
        assert!(!cleaned.contains('\r'), "{cleaned:?}");
        assert!(cleaned.contains("item1"), "{cleaned:?}");
        assert!(cleaned.contains("mode: 10"), "{cleaned:?}");
    }

    #[test]
    fn sanitize_truncates_on_utf8_boundary() {
        let ascii = "a".repeat(MAX_LOG_LINE_BYTES);
        assert_eq!(
            sanitize_log_line(&ascii).as_deref().map(str::len),
            Some(MAX_LOG_LINE_BYTES)
        );
        let mixed = format!("{}é", "a".repeat(MAX_LOG_LINE_BYTES - 1));
        let truncated = sanitize_log_line(&mixed).expect("truncated line");
        assert_eq!(truncated.len(), MAX_LOG_LINE_BYTES - 1);
        assert!(truncated.is_char_boundary(truncated.len()));
        assert_eq!(truncated, "a".repeat(MAX_LOG_LINE_BYTES - 1));
    }

    #[test]
    fn parse_ios_syslog_extracts_msg_and_falls_back_to_raw() {
        let json = r#"{"msg":"Dec 15 15:23:16 iPhone app[42] <Notice>: merhaba 👋"}"#;
        assert_eq!(
            parse_ios_syslog_line(json).as_deref(),
            Some("Dec 15 15:23:16 iPhone app[42] <Notice>: merhaba 👋")
        );
        assert_eq!(
            parse_ios_syslog_line("plain raw line").as_deref(),
            Some("plain raw line")
        );
        assert_eq!(parse_ios_syslog_line("  "), None);
        assert_eq!(
            parse_ios_syslog_line(r#"{"other":1}"#).as_deref(),
            Some(r#"{"other":1}"#)
        );
    }

    #[tokio::test]
    async fn bounded_line_reader_handles_invalid_utf8_and_partial_eof() {
        let mut data = Vec::new();
        data.extend_from_slice(b"first\r\n");
        data.extend_from_slice(b"bad \xff\xfe bytes\n");
        data.extend_from_slice(b"last without newline");
        let mut reader = BoundedLineReader::new(&data[..], 64);
        assert_eq!(
            reader.next_line().await.unwrap().as_deref(),
            Some("first\r")
        );
        assert_eq!(
            reader.next_line().await.unwrap().as_deref(),
            Some("bad \u{fffd}\u{fffd} bytes")
        );
        assert_eq!(
            reader.next_line().await.unwrap().as_deref(),
            Some("last without newline")
        );
        assert_eq!(reader.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn bounded_line_reader_truncates_and_drains_overlong_lines() {
        let data = b"0123456789ABCDEFGHIJKLMNOP\nshort\n";
        let mut reader = BoundedLineReader::new(&data[..], 16);
        assert_eq!(
            reader.next_line().await.unwrap().as_deref(),
            Some("0123456789ABCDEF")
        );
        assert_eq!(reader.next_line().await.unwrap().as_deref(), Some("short"));
        assert_eq!(reader.next_line().await.unwrap(), None);

        // A line exactly at the cap and a blank line still behave normally.
        let data = b"0123456789abcdef\n\n";
        let mut reader = BoundedLineReader::new(&data[..], 16);
        assert_eq!(
            reader.next_line().await.unwrap().as_deref(),
            Some("0123456789abcdef")
        );
        assert_eq!(reader.next_line().await.unwrap().as_deref(), Some(""));
        assert_eq!(reader.next_line().await.unwrap(), None);
    }

    #[test]
    fn rate_limiter_allows_burst_drops_excess_and_refills() {
        let mut limiter = LogRateLimiter::new(LOG_LINES_PER_SECOND);
        let start = Instant::now();
        for _ in 0..LOG_LINES_PER_SECOND {
            assert!(limiter.allow_at(start));
        }
        assert!(!limiter.allow_at(start));
        assert!(limiter.allow_at(start + Duration::from_millis(25)));
        assert!(!limiter.allow_at(start + Duration::from_millis(25)));
        assert!(limiter.allow_at(start + Duration::from_secs(10)));
        for _ in 1..LOG_LINES_PER_SECOND {
            assert!(limiter.allow_at(start + Duration::from_secs(10)));
        }
        assert!(!limiter.allow_at(start + Duration::from_secs(10)));
    }
}
