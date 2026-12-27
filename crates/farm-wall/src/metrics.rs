//! Decode-path counters shared between the socket tasks, the decoder thread
//! and the Rune UI.
//!
//! The socket task that reports `ViewerStats` must never block on the decoder,
//! so every counter is a relaxed atomic and the snapshot is a plain read. The
//! numbers are advisory: a torn or stale read only nudges ABR, it cannot break
//! the stream.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use device_farm_protocol::ViewerStats;

#[derive(Debug, Default)]
struct Inner {
    pushed: AtomicU64,
    dropped: AtomicU64,
    decoded: AtomicU64,
    delay_us_total: AtomicU64,
    delay_samples: AtomicU64,
    last_pts_us: AtomicU64,
}

/// Cheap cloneable handle to one tile's decode counters.
#[derive(Clone, Debug, Default)]
pub struct MediaMetrics {
    inner: Arc<Inner>,
}

/// Point-in-time view of [`MediaMetrics`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaSnapshot {
    /// NALs accepted but not decoded yet (approximate queue depth).
    pub queued: u64,
    /// NALs rejected because the decode queue was full.
    pub dropped: u64,
    /// NALs the decoder processed.
    pub decoded: u64,
    /// Average enqueue→decode delay, in milliseconds.
    pub avg_delay_ms: u16,
    /// PTS of the newest decoded NAL.
    pub last_pts_us: u64,
}

impl MediaMetrics {
    /// A NAL was accepted into the decode queue.
    pub fn record_push(&self) {
        self.inner.pushed.fetch_add(1, Ordering::Relaxed);
    }

    /// A NAL was dropped because the decode queue was full.
    pub fn record_drop(&self) {
        self.inner.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// The decoder finished one NAL.
    pub fn record_decoded(&self, delay: Duration, pts_us: u64) {
        self.inner.decoded.fetch_add(1, Ordering::Relaxed);
        self.inner.delay_us_total.fetch_add(
            delay.as_micros().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );
        self.inner.delay_samples.fetch_add(1, Ordering::Relaxed);
        self.inner.last_pts_us.store(pts_us, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MediaSnapshot {
        let pushed = self.inner.pushed.load(Ordering::Relaxed);
        let dropped = self.inner.dropped.load(Ordering::Relaxed);
        let decoded = self.inner.decoded.load(Ordering::Relaxed);
        let samples = self.inner.delay_samples.load(Ordering::Relaxed);
        let total_us = self.inner.delay_us_total.load(Ordering::Relaxed);
        let avg_delay_ms = total_us
            .checked_div(samples)
            .map(|avg_us| (avg_us / 1_000).min(u64::from(u16::MAX)) as u16)
            .unwrap_or(0);
        MediaSnapshot {
            queued: pushed.saturating_sub(decoded).saturating_sub(dropped),
            dropped,
            decoded,
            avg_delay_ms,
            last_pts_us: self.inner.last_pts_us.load(Ordering::Relaxed),
        }
    }
}

/// Per-connection window used to turn cumulative counters into one
/// `ViewerStats` sample (FPS needs a delta, the rest are totals).
#[derive(Debug)]
pub struct StatsWindow {
    last_decoded: u64,
    last_at: Instant,
}

impl StatsWindow {
    pub fn new(now: Instant) -> Self {
        Self {
            last_decoded: 0,
            last_at: now,
        }
    }

    /// Builds one sample. `queue_extra` and `dropped_extra` let the caller add
    /// backlog it measures itself (for example the relay's event channel).
    pub fn sample(
        &mut self,
        metrics: &MediaMetrics,
        queue_extra: u64,
        dropped_extra: u64,
        now: Instant,
    ) -> ViewerStats {
        let snapshot = metrics.snapshot();
        let elapsed_ms = now.duration_since(self.last_at).as_millis().max(1) as u64;
        let decoded_delta = snapshot.decoded.saturating_sub(self.last_decoded);
        let fps_x100 = (decoded_delta * 100_000 / elapsed_ms).min(u64::from(u16::MAX)) as u16;
        self.last_decoded = snapshot.decoded;
        self.last_at = now;
        ViewerStats {
            version: 1,
            last_pts_us: snapshot.last_pts_us,
            decode_queue: snapshot
                .queued
                .saturating_add(queue_extra)
                .min(u64::from(u16::MAX)) as u16,
            rendered_fps_x100: fps_x100,
            dropped_frames: snapshot
                .dropped
                .saturating_add(dropped_extra)
                .min(u64::from(u32::MAX)) as u32,
            queue_delay_ms: snapshot.avg_delay_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_depth_drops_and_delay_are_derived_from_counters() {
        let metrics = MediaMetrics::default();
        metrics.record_push();
        metrics.record_push();
        metrics.record_push();
        metrics.record_push();
        metrics.record_drop();
        metrics.record_decoded(Duration::from_millis(40), 111);
        metrics.record_decoded(Duration::from_millis(60), 222);

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.queued, 1);
        assert_eq!(snapshot.dropped, 1);
        assert_eq!(snapshot.decoded, 2);
        assert_eq!(snapshot.avg_delay_ms, 50);
        assert_eq!(snapshot.last_pts_us, 222);
    }

    #[test]
    fn empty_metrics_report_zeroes() {
        let snapshot = MediaMetrics::default().snapshot();
        assert_eq!(snapshot, MediaSnapshot::default());
    }

    #[test]
    fn stats_window_derives_fps_and_clamps_extra_backlog() {
        let metrics = MediaMetrics::default();
        let start = Instant::now();
        let mut window = StatsWindow::new(start);
        for _ in 0..15 {
            metrics.record_push();
            metrics.record_decoded(Duration::from_millis(10), 500);
        }
        let stats = window.sample(&metrics, 5, 2, start + Duration::from_millis(500));
        assert_eq!(stats.version, 1);
        assert_eq!(stats.rendered_fps_x100, 3_000);
        assert_eq!(stats.decode_queue, 5);
        assert_eq!(stats.dropped_frames, 2);
        assert_eq!(stats.queue_delay_ms, 10);
        assert_eq!(stats.last_pts_us, 500);

        // The next window starts from the previous counters, so FPS is a delta.
        let stats = window.sample(&metrics, 0, 0, start + Duration::from_secs(1));
        assert_eq!(stats.rendered_fps_x100, 0);
    }

    #[test]
    fn hostile_totals_saturate_instead_of_wrapping() {
        let metrics = MediaMetrics::default();
        let mut window = StatsWindow::new(Instant::now());
        let stats = window.sample(&metrics, u64::MAX, u64::MAX, Instant::now());
        assert_eq!(stats.decode_queue, u16::MAX);
        assert_eq!(stats.dropped_frames, u32::MAX);
    }
}
