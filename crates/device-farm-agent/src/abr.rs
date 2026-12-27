//! Adaptive bitrate controller fed by browser media stats.
//!
//! The controller is deliberately small and deterministic: it consumes the
//! viewer's decode-queue depth, render delay and drop counter, and emits a
//! bounded [`AbrDecision`] with hysteresis. It never touches the encoder
//! itself; a backend applies the parts it supports and reports which ones in
//! the [`EncoderHint`] sent back to the viewer.
//!
//! Policy (kept in one place so the simulation tests and the field logs agree):
//! - congestion needs either one severe sample or three confirmed samples;
//! - cuts are multiplicative (20 %, or 50 % when severe) and never below the
//!   floor;
//! - recovery needs five clean samples and raises the target slowly;
//! - changes are rate-limited, more strictly for small cuts than for severe
//!   ones.

use std::time::{Duration, Instant};

use device_farm_protocol::{EncoderHint, HintReason, ViewerStats};

/// Lowest target the controller will ask for.
pub const MIN_BITRATE_BPS: u32 = 400_000;
/// Lowest FPS target; below this the stream is useless for interaction.
pub const MIN_FPS: u16 = 5;
/// Environment switch for A/B measurements: `LDF_ABR=0` keeps the stats and
/// logging but stops applying controller decisions.
pub const ABR_ENV: &str = "LDF_ABR";

/// Parses [`ABR_ENV`]; anything except an explicit off value enables ABR.
pub fn abr_enabled(value: Option<&str>) -> bool {
    !matches!(
        value.map(str::trim),
        Some("0") | Some("off") | Some("false")
    )
}

const CONGESTION_SAMPLES: u8 = 3;
const RECOVERY_SAMPLES: u8 = 5;
const NORMAL_CHANGE_INTERVAL: Duration = Duration::from_secs(2);
const SEVERE_CHANGE_INTERVAL: Duration = Duration::from_millis(500);

const QUEUE_DELAY_CUT_MS: u16 = 150;
const QUEUE_DELAY_SEVERE_MS: u16 = 500;
const DECODE_QUEUE_CUT: u16 = 8;
const DECODE_QUEUE_SEVERE: u16 = 24;

/// One controller output. `reason` explains the change to the viewer; the
/// applied flags are filled in by the backend that enforces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    pub target_bitrate_bps: u32,
    pub max_fps: u16,
    pub force_idr: bool,
    pub reason: HintReason,
}

impl AbrDecision {
    /// Build the wire hint, marking which parts the backend really applied.
    pub fn hint(self, fps_applied: bool, bitrate_applied: bool) -> EncoderHint {
        EncoderHint {
            target_bitrate_bps: self.target_bitrate_bps,
            max_fps: self.max_fps,
            force_idr: self.force_idr,
            fps_applied,
            bitrate_applied,
            reason: self.reason,
        }
    }
}

/// Hysteretic ABR state for one video stream.
#[derive(Debug)]
pub struct AbrController {
    base_bitrate: u32,
    target_bitrate: u32,
    base_fps: u16,
    target_fps: u16,
    floor_bitrate: u32,
    bad_samples: u8,
    good_samples: u8,
    last_change: Option<Instant>,
    last_dropped: u32,
    started: bool,
}

impl AbrController {
    /// `base_bitrate` is the operator-configured cap, `base_fps` the encoder's
    /// nominal frame rate.
    pub fn new(base_bitrate: u32, base_fps: u16) -> Self {
        let base_bitrate = base_bitrate.max(MIN_BITRATE_BPS);
        let base_fps = base_fps.max(MIN_FPS);
        Self {
            base_bitrate,
            target_bitrate: base_bitrate,
            base_fps,
            target_fps: base_fps,
            floor_bitrate: MIN_BITRATE_BPS.min(base_bitrate),
            bad_samples: 0,
            good_samples: 0,
            last_change: None,
            last_dropped: 0,
            started: false,
        }
    }

    pub fn target_bitrate_bps(&self) -> u32 {
        self.target_bitrate
    }

    pub fn target_fps(&self) -> u16 {
        self.target_fps
    }

    /// Feed one viewer sample. Returns a decision only when the target
    /// actually changes (or on the first sample).
    pub fn observe(&mut self, stats: &ViewerStats, now: Instant) -> Option<AbrDecision> {
        // Hostile or buggy viewers must not be able to overflow the math or
        // poison the state with absurd values.
        let decode_queue = stats.decode_queue.min(1_000);
        let queue_delay = stats.queue_delay_ms.min(60_000);
        let dropped_delta = stats.dropped_frames.saturating_sub(self.last_dropped);
        self.last_dropped = stats.dropped_frames;

        let severe = decode_queue >= DECODE_QUEUE_SEVERE || queue_delay >= QUEUE_DELAY_SEVERE_MS;
        let congested = severe
            || decode_queue >= DECODE_QUEUE_CUT
            || queue_delay >= QUEUE_DELAY_CUT_MS
            || dropped_delta > 0;

        if congested {
            self.bad_samples = self.bad_samples.saturating_add(1);
            self.good_samples = 0;
        } else {
            self.good_samples = self.good_samples.saturating_add(1);
            self.bad_samples = 0;
        }

        if !self.started {
            self.started = true;
            return Some(AbrDecision {
                target_bitrate_bps: self.target_bitrate,
                max_fps: self.target_fps,
                force_idr: false,
                reason: HintReason::Startup,
            });
        }

        let interval = if severe {
            SEVERE_CHANGE_INTERVAL
        } else {
            NORMAL_CHANGE_INTERVAL
        };
        let may_change = self
            .last_change
            .is_none_or(|last| now.duration_since(last) >= interval);

        if may_change && (severe || self.bad_samples >= CONGESTION_SAMPLES) {
            let next_bitrate = if severe {
                self.target_bitrate / 2
            } else {
                self.target_bitrate * 4 / 5
            }
            .max(self.floor_bitrate);
            let next_fps = if severe {
                (self.target_fps / 2).max(MIN_FPS)
            } else {
                self.target_fps
            };
            // An IDR costs a lot of bandwidth: only ask when the viewer is
            // actually dropping frames (its decoder is broken, not merely
            // behind) and the cut is severe.
            let force_idr = severe && dropped_delta > 0;
            if next_bitrate == self.target_bitrate && next_fps == self.target_fps && !force_idr {
                return None;
            }
            self.target_bitrate = next_bitrate;
            self.target_fps = next_fps;
            self.last_change = Some(now);
            self.bad_samples = 0;
            let reason = if next_bitrate == self.floor_bitrate {
                HintReason::Floor
            } else {
                HintReason::Congested
            };
            return Some(AbrDecision {
                target_bitrate_bps: next_bitrate,
                max_fps: next_fps,
                force_idr,
                reason,
            });
        }

        if may_change && self.good_samples >= RECOVERY_SAMPLES {
            let next_bitrate = (self.target_bitrate * 11 / 10).min(self.base_bitrate);
            let next_fps = (self.target_fps + 2).min(self.base_fps);
            if next_bitrate != self.target_bitrate || next_fps != self.target_fps {
                self.target_bitrate = next_bitrate;
                self.target_fps = next_fps;
                self.last_change = Some(now);
                self.good_samples = 0;
                return Some(AbrDecision {
                    target_bitrate_bps: next_bitrate,
                    max_fps: next_fps,
                    force_idr: false,
                    reason: HintReason::Recovered,
                });
            }
            self.good_samples = 0;
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(queue: u16, delay: u16, dropped: u32) -> ViewerStats {
        ViewerStats {
            version: 1,
            last_pts_us: 0,
            decode_queue: queue,
            rendered_fps_x100: 3_000,
            dropped_frames: dropped,
            queue_delay_ms: delay,
        }
    }

    fn good() -> ViewerStats {
        stats(0, 30, 0)
    }

    #[test]
    fn abr_switch_only_disables_on_explicit_off_values() {
        assert!(abr_enabled(None));
        assert!(abr_enabled(Some("1")));
        assert!(abr_enabled(Some("on")));
        assert!(!abr_enabled(Some("0")));
        assert!(!abr_enabled(Some(" off ")));
        assert!(!abr_enabled(Some("false")));
    }

    #[test]
    fn startup_reports_the_base_targets() {
        let mut abr = AbrController::new(4_000_000, 30);
        let decision = abr.observe(&good(), Instant::now()).expect("startup hint");
        assert_eq!(decision.target_bitrate_bps, 4_000_000);
        assert_eq!(decision.max_fps, 30);
        assert_eq!(decision.reason, HintReason::Startup);
        assert!(!decision.force_idr);
    }

    #[test]
    fn three_congested_samples_cut_twenty_percent() {
        let mut abr = AbrController::new(4_000_000, 30);
        let t0 = Instant::now();
        abr.observe(&good(), t0);
        let congested = stats(10, 200, 0);
        assert!(
            abr.observe(&congested, t0 + Duration::from_millis(500))
                .is_none()
        );
        assert!(
            abr.observe(&congested, t0 + Duration::from_millis(1_000))
                .is_none()
        );
        let decision = abr
            .observe(&congested, t0 + Duration::from_millis(2_500))
            .expect("cut after confirmation");
        assert_eq!(decision.target_bitrate_bps, 3_200_000);
        assert_eq!(decision.max_fps, 30);
        assert_eq!(decision.reason, HintReason::Congested);
        assert!(!decision.force_idr);
    }

    #[test]
    fn severe_sample_halves_and_requests_idr_only_when_dropping() {
        let mut abr = AbrController::new(4_000_000, 30);
        let t0 = Instant::now();
        abr.observe(&good(), t0);
        let severe = stats(30, 800, 4);
        let decision = abr
            .observe(&severe, t0 + Duration::from_millis(600))
            .expect("severe cut");
        assert_eq!(decision.target_bitrate_bps, 2_000_000);
        assert_eq!(decision.max_fps, 15);
        assert!(decision.force_idr);

        let t1 = t0 + Duration::from_secs(2);
        let decision = abr
            .observe(&stats(30, 800, 8), t1)
            .expect("second severe cut");
        assert_eq!(decision.target_bitrate_bps, 1_000_000);
        assert!(decision.force_idr);
    }

    #[test]
    fn never_below_the_floor() {
        let mut abr = AbrController::new(500_000, 30);
        let mut now = Instant::now();
        abr.observe(&good(), now);
        for _ in 0..20 {
            now += Duration::from_secs(1);
            abr.observe(&stats(40, 900, 1), now);
        }
        assert_eq!(abr.target_bitrate_bps(), MIN_BITRATE_BPS.min(500_000));
        assert!(abr.target_fps() >= MIN_FPS);
    }

    #[test]
    fn recovers_slowly_after_clean_samples() {
        let mut abr = AbrController::new(4_000_000, 30);
        let t0 = Instant::now();
        abr.observe(&good(), t0);
        abr.observe(&stats(30, 800, 0), t0 + Duration::from_millis(600));
        assert_eq!(abr.target_bitrate_bps(), 2_000_000);
        let mut now = t0 + Duration::from_secs(2);
        let mut decision = None;
        for _ in 0..5 {
            now += Duration::from_millis(500);
            decision = abr.observe(&good(), now);
        }
        let decision = decision.expect("recovery hint");
        assert_eq!(decision.reason, HintReason::Recovered);
        assert!(decision.target_bitrate_bps > 2_000_000);
        assert!(!decision.force_idr);
    }

    #[test]
    fn changes_inside_the_interval_are_suppressed() {
        let mut abr = AbrController::new(4_000_000, 30);
        let t0 = Instant::now();
        abr.observe(&good(), t0);
        let cut = abr
            .observe(&stats(30, 800, 0), t0 + Duration::from_millis(600))
            .expect("severe cut");
        assert_eq!(cut.target_bitrate_bps, 2_000_000);
        // A second severe sample 100 ms later must not cut again.
        assert!(
            abr.observe(&stats(30, 800, 0), t0 + Duration::from_millis(700))
                .is_none()
        );
        assert_eq!(abr.target_bitrate_bps(), 2_000_000);
    }

    #[test]
    fn hostile_values_are_clamped_and_do_not_underflow() {
        let mut abr = AbrController::new(4_000_000, 30);
        let t0 = Instant::now();
        abr.observe(&stats(0, 0, 10), t0);
        // A viewer that restarts its counter must not wrap the drop delta.
        let decision = abr.observe(&stats(u16::MAX, u16::MAX, 0), t0 + Duration::from_secs(1));
        assert!(decision.is_some());
        assert!(abr.target_bitrate_bps() >= MIN_BITRATE_BPS);
        assert!(abr.target_fps() >= MIN_FPS);
    }
}
