//! Parsing, statistics and CSV formatting for the Android latency probe.
//!
//! Port of the pure functions from `apps/latency-probe/host/measure_android.mjs`
//! with the same nearest-rank percentile semantics and output shape.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Down,
    Move,
    Up,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Down => "down",
            Action::Move => "move",
            Action::Up => "up",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatencyEvent {
    pub action: Action,
    pub event_time_ms: i64,
    pub now_ms: i64,
    pub dispatch_ms: i64,
    pub x: i64,
    pub y: i64,
}

/// Parse one logcat line; returns `None` when it is not a LATENCY record.
///
/// Mirrors the unanchored JavaScript regex
/// `LATENCY action=(down|move|up) eventTimeMs=(-?\d+) ...`, including its
/// ability to match a later occurrence when an earlier one is malformed.
pub fn parse_latency_line(line: &str) -> Option<LatencyEvent> {
    const PREFIX: &str = "LATENCY action=";
    let mut search_from = 0;
    while let Some(relative) = line[search_from..].find(PREFIX) {
        let start = search_from + relative;
        if let Some(event) = parse_after_prefix(&line[start + PREFIX.len()..]) {
            return Some(event);
        }
        search_from = start + 1;
    }
    None
}

fn parse_after_prefix(rest: &str) -> Option<LatencyEvent> {
    let (action, rest) = if let Some(rest) = rest.strip_prefix("down") {
        (Action::Down, rest)
    } else if let Some(rest) = rest.strip_prefix("move") {
        (Action::Move, rest)
    } else {
        (Action::Up, rest.strip_prefix("up")?)
    };
    let rest = rest.strip_prefix(" eventTimeMs=")?;
    let (event_time_ms, rest) = take_integer(rest)?;
    let rest = rest.strip_prefix(" nowMs=")?;
    let (now_ms, rest) = take_integer(rest)?;
    let rest = rest.strip_prefix(" dispatchMs=")?;
    let (dispatch_ms, rest) = take_integer(rest)?;
    let rest = rest.strip_prefix(" x=")?;
    let (x, rest) = take_integer(rest)?;
    let rest = rest.strip_prefix(" y=")?;
    let (y, _rest) = take_integer(rest)?;
    Some(LatencyEvent {
        action,
        event_time_ms,
        now_ms,
        dispatch_ms,
        x,
        y,
    })
}

/// `-?\d+` followed by the remaining input.
fn take_integer(input: &str) -> Option<(i64, &str)> {
    let bytes = input.as_bytes();
    let mut index = 0;
    if bytes.first() == Some(&b'-') {
        index = 1;
    }
    let digits_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == digits_start {
        return None;
    }
    let value = input[..index].parse().ok()?;
    Some((value, &input[index..]))
}

/// Nearest-rank percentile on an ascending-sorted slice (p95 is conservative).
pub fn percentile(sorted: &[i64], p: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let clamped = p.clamp(0.0, 100.0);
    let rank = ((clamped / 100.0) * sorted.len() as f64).ceil() as i64 - 1;
    let rank = rank.clamp(0, sorted.len() as i64 - 1) as usize;
    Some(sorted[rank])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub count: usize,
    pub min: Option<i64>,
    pub p50: Option<i64>,
    pub p95: Option<i64>,
    pub max: Option<i64>,
}

/// count/min/p50/p95/max for a list of numbers.
pub fn summarize(values: &[i64]) -> Summary {
    if values.is_empty() {
        return Summary {
            count: 0,
            min: None,
            p50: None,
            p95: None,
            max: None,
        };
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    Summary {
        count: sorted.len(),
        min: sorted.first().copied(),
        p50: percentile(&sorted, 50.0),
        p95: percentile(&sorted, 95.0),
        max: sorted.last().copied(),
    }
}

/// CSV for a list of parsed events (`seq` is 1-based).
pub fn to_csv(events: &[LatencyEvent]) -> String {
    let mut out = String::from("seq,action,eventTimeMs,nowMs,dispatchMs,x,y\n");
    for (index, event) in events.iter().enumerate() {
        out.push_str(&format!(
            "{},{},{},{},{},{},{}\n",
            index + 1,
            event.action.as_str(),
            event.event_time_ms,
            event.now_ms,
            event.dispatch_ms,
            event.x,
            event.y
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRIEF_LINE: &str = "12-18 11:22:33.444  1234  1234 I LatencyProbe: \
        LATENCY action=down eventTimeMs=123456 nowMs=123461 dispatchMs=5 x=540 y=1200";

    fn event(
        action: Action,
        event_time_ms: i64,
        now_ms: i64,
        dispatch_ms: i64,
        x: i64,
        y: i64,
    ) -> LatencyEvent {
        LatencyEvent {
            action,
            event_time_ms,
            now_ms,
            dispatch_ms,
            x,
            y,
        }
    }

    #[test]
    fn parses_a_logcat_brief_line() {
        assert_eq!(
            parse_latency_line(BRIEF_LINE),
            Some(event(Action::Down, 123456, 123461, 5, 540, 1200))
        );
    }

    #[test]
    fn parses_a_bare_latency_line() {
        let parsed = parse_latency_line(
            "LATENCY action=move eventTimeMs=1000 nowMs=1012 dispatchMs=12 x=10 y=20",
        )
        .unwrap();
        assert_eq!(parsed.action, Action::Move);
        assert_eq!(parsed.dispatch_ms, 12);
    }

    #[test]
    fn keeps_the_clock_guard_sentinel() {
        let parsed =
            parse_latency_line("LATENCY action=up eventTimeMs=0 nowMs=999 dispatchMs=-1 x=1 y=2")
                .unwrap();
        assert_eq!(parsed.dispatch_ms, -1);
        assert_eq!(parsed.event_time_ms, 0);
    }

    #[test]
    fn ignores_unrelated_log_lines() {
        assert_eq!(
            parse_latency_line("I/ActivityManager( 999): Start proc 1234"),
            None
        );
        assert_eq!(parse_latency_line("LATENCY action=down dispatchMs=5"), None);
        assert_eq!(parse_latency_line(""), None);
    }

    #[test]
    fn percentile_uses_nearest_rank() {
        let sorted: Vec<i64> = (1..=100).collect();
        assert_eq!(percentile(&sorted, 50.0), Some(50));
        assert_eq!(percentile(&sorted, 95.0), Some(95));
        assert_eq!(percentile(&sorted, 100.0), Some(100));
        assert_eq!(percentile(&sorted, 0.0), Some(1));
        assert_eq!(percentile(&[], 50.0), None);
    }

    #[test]
    fn summarize_reports_count_min_p50_p95_max() {
        assert_eq!(
            summarize(&[30, 10, 20, 40]),
            Summary {
                count: 4,
                min: Some(10),
                p50: Some(20),
                p95: Some(40),
                max: Some(40),
            }
        );
    }

    #[test]
    fn summarize_of_an_empty_sample() {
        assert_eq!(
            summarize(&[]),
            Summary {
                count: 0,
                min: None,
                p50: None,
                p95: None,
                max: None,
            }
        );
    }

    #[test]
    fn csv_writes_a_header_and_one_row_per_event() {
        let csv = to_csv(&[
            event(Action::Down, 10, 13, 3, 5, 6),
            event(Action::Up, 11, 16, 5, 5, 6),
        ]);
        assert_eq!(
            csv,
            "seq,action,eventTimeMs,nowMs,dispatchMs,x,y\n\
             1,down,10,13,3,5,6\n\
             2,up,11,16,5,5,6\n"
        );
    }
}
