//! JavaScript-flavored number parsing and sleeping helpers.
//!
//! The original helpers fed `parseArgs` strings through `Number(...)` and then
//! checked `Number.isInteger` / `Number.isFinite`. These wrappers keep the same
//! acceptance for ordinary decimal input, including `"30.0"` and `"1e3"`.

use std::time::Duration;

/// `Number(raw)`, or `None` where JavaScript would produce `NaN`.
pub fn parse_number(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        // JavaScript's Number("") is 0.
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok()
}

/// `Number.isInteger(Number(raw))`, restricted to the `i64` range.
pub fn parse_integer(raw: &str) -> Option<i64> {
    let value = parse_number(raw)?;
    if !value.is_finite() || value.fract() != 0.0 {
        return None;
    }
    if value < i64::MIN as f64 || value > i64::MAX as f64 {
        return None;
    }
    Some(value as i64)
}

/// Sleep for `ms` milliseconds. Like `setTimeout`, a non-finite or negative
/// delay falls back to a minimal (1 ms) wait instead of panicking.
pub fn sleep_ms(ms: f64) {
    let ms = if ms.is_finite() && ms >= 0.0 { ms } else { 1.0 };
    std::thread::sleep(Duration::from_secs_f64(ms / 1000.0));
}
