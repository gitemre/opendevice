//! Per-device video fanout + latest-GOP cache.
//!
//! `VideoState` is shared by the device read loop (publish) and viewer acquire
//! (snapshot + subscribe). Both operations take the same mutex, so a frame is
//! either in the snapshot or delivered live — never duplicated, never lost.

use std::collections::VecDeque;

use device_farm_protocol::{Frame, frame::VideoNal};
use tokio::sync::broadcast;

/// Upper bound for one cached GOP (payload bytes).
pub const GOP_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound for one cached GOP (frames).
pub const GOP_MAX_FRAMES: usize = 240;
/// Parameter sets retained for the next IDR.
pub const PARAM_MAX_BYTES: usize = 256 * 1024;
/// Parameter-set frames retained for the next IDR.
pub const PARAM_MAX_FRAMES: usize = 8;

/// True when a `VideoNal` payload is an Annex-B access unit (as carried by
/// HEVC passthrough streams, prefixed with a 3- or 4-byte start code) rather
/// than a start-code-stripped H.264 NAL unit.
pub fn is_annexb_au(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])
}

/// Latest decodable GOP: parameter sets (6–9) + IDR + following deltas, or
/// complete Annex-B HEVC access units starting from the latest IRAP.
#[derive(Debug)]
pub struct GopCache {
    frames: VecDeque<Frame>,
    bytes: usize,
    params: VecDeque<Frame>,
    param_bytes: usize,
    started: bool,
    max_bytes: usize,
    max_frames: usize,
}

impl Default for GopCache {
    fn default() -> Self {
        Self::with_limits(GOP_MAX_BYTES, GOP_MAX_FRAMES)
    }
}

impl GopCache {
    pub fn with_limits(max_bytes: usize, max_frames: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            bytes: 0,
            params: VecDeque::new(),
            param_bytes: 0,
            started: false,
            max_bytes,
            max_frames,
        }
    }

    /// Record one video frame. Non-video frames are ignored.
    pub fn push(&mut self, frame: &Frame) {
        let Frame::VideoNal(nal) = frame else {
            return;
        };
        if is_annexb_au(&nal.data) {
            if nal.is_keyframe {
                // HEVC IRAP access units carry VPS/SPS/PPS in-band.
                self.params.clear();
                self.param_bytes = 0;
                self.frames.clear();
                self.bytes = 0;
                self.push_gop(frame.clone());
                self.started = true;
                self.enforce_cap();
            } else if self.started {
                self.push_gop(frame.clone());
                self.enforce_cap();
            }
            return;
        }
        let Some(&header) = nal.data.first() else {
            return;
        };
        let nal_type = header & 0x1F;

        if (6..=9).contains(&nal_type) {
            // Keep only the latest frame of each parameter-set type, in
            // insertion order, so an IDR never starts with a stale PPS.
            self.params
                .retain(|existing| nal_type_of(existing) != Some(nal_type));
            self.params.push_back(frame.clone());
            self.param_bytes = self.params.iter().map(frame_size).sum();
            while self.params.len() > PARAM_MAX_FRAMES || self.param_bytes > PARAM_MAX_BYTES {
                if let Some(dropped) = self.params.pop_front() {
                    self.param_bytes = self.param_bytes.saturating_sub(frame_size(&dropped));
                }
            }
            return;
        }

        let key = nal.is_keyframe || nal_type == 5;
        if key {
            // Parameters live separately so a viewer that acquires between
            // SPS/PPS and the IDR still receives them from the snapshot.
            self.frames.clear();
            self.bytes = 0;
            self.push_gop(frame.clone());
            self.started = true;
            self.enforce_cap();
        } else if self.started && (1..=4).contains(&nal_type) {
            self.push_gop(frame.clone());
            self.enforce_cap();
        }
    }

    fn push_gop(&mut self, frame: Frame) {
        self.bytes += frame_size(&frame);
        self.frames.push_back(frame);
    }

    fn enforce_cap(&mut self) {
        if self.bytes > self.max_bytes || self.frames.len() > self.max_frames {
            // A partially cached GOP is not decodable; wait for the next IDR.
            self.frames.clear();
            self.bytes = 0;
            self.started = false;
        }
    }

    /// Clone the latest parameter sets plus the current GOP for a new viewer.
    ///
    /// Parameter sets are emitted canonically (SPS, PPS, SEI, AUD) regardless
    /// of arrival order, so a key chunk never starts with a PPS or SEI.
    pub fn snapshot(&self) -> Vec<Frame> {
        let mut out: Vec<Frame> = self.params.iter().cloned().collect();
        out.sort_by_key(param_rank);
        out.extend(self.frames.iter().cloned());
        out
    }

    /// Drop cached media but keep the cache allocated.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
        self.started = false;
        self.params.clear();
        self.param_bytes = 0;
    }
}

fn frame_size(frame: &Frame) -> usize {
    match frame {
        Frame::VideoNal(nal) => nal.data.len() + 9,
        _ => 1,
    }
}

fn nal_type_of(frame: &Frame) -> Option<u8> {
    match frame {
        Frame::VideoNal(nal) => nal.data.first().map(|byte| byte & 0x1F),
        _ => None,
    }
}

fn param_rank(frame: &Frame) -> u8 {
    match nal_type_of(frame) {
        Some(7) => 0, // SPS
        Some(8) => 1, // PPS
        Some(6) => 2, // SEI
        Some(9) => 3, // AUD
        _ => 4,
    }
}

/// Video-stream shape over one reporting window. Used to choose a GOP length
/// and a fragmentation threshold from measured traffic instead of guesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamReport {
    pub frames: u64,
    pub keyframes: u64,
    pub bytes: u64,
    pub max_nal_bytes: usize,
    pub avg_nal_bytes: usize,
    /// Distance between the last two IDRs seen, in milliseconds.
    pub idr_interval_ms: Option<u64>,
}

/// Frames per report window (~10 s at 30 fps).
const REPORT_FRAMES: u64 = 300;

/// Accumulates GOP length and NAL-size statistics for one device stream.
#[derive(Debug, Default)]
pub struct StreamMetrics {
    frames: u64,
    keyframes: u64,
    bytes: u64,
    max_nal: usize,
    last_key_pts_us: Option<u64>,
    last_idr_interval_ms: Option<u64>,
}

impl StreamMetrics {
    pub fn observe(&mut self, nal: &VideoNal) -> Option<StreamReport> {
        self.frames += 1;
        self.bytes += nal.data.len() as u64;
        self.max_nal = self.max_nal.max(nal.data.len());

        let mut interval_ms = None;
        if nal.is_keyframe {
            self.keyframes += 1;
            if let Some(previous) = self.last_key_pts_us {
                let interval = nal.pts_us.saturating_sub(previous) / 1_000;
                interval_ms = Some(interval);
                self.last_idr_interval_ms = Some(interval);
            }
            self.last_key_pts_us = Some(nal.pts_us);
        }

        let due = self.frames >= REPORT_FRAMES;
        if !due {
            return None;
        }
        let report = StreamReport {
            frames: self.frames,
            keyframes: self.keyframes,
            bytes: self.bytes,
            max_nal_bytes: self.max_nal,
            avg_nal_bytes: (self.bytes / self.frames.max(1)) as usize,
            idr_interval_ms: interval_ms.or(self.last_idr_interval_ms),
        };
        self.frames = 0;
        self.keyframes = 0;
        self.bytes = 0;
        self.max_nal = 0;
        Some(report)
    }
}

/// Broadcast fanout + cache, guarded as one unit.
pub struct VideoState {
    gop: GopCache,
    capture_error: Option<Frame>,
    tx: broadcast::Sender<Frame>,
}

impl VideoState {
    pub fn new(channel_capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(channel_capacity);
        Self {
            gop: GopCache::default(),
            capture_error: None,
            tx,
        }
    }

    /// Update the GOP cache and fan out to current viewers atomically.
    pub fn publish(&mut self, frame: Frame) {
        if matches!(frame, Frame::VideoNal(_)) {
            self.capture_error = None;
        } else if matches!(
            frame.decode_control(),
            Some(
                device_farm_protocol::ControlMsg::PreparingDisplay
                    | device_farm_protocol::ControlMsg::CaptureUnavailable { .. }
            )
        ) {
            self.gop.clear();
            self.capture_error = Some(frame.clone());
        }
        self.gop.push(&frame);
        let _ = self.tx.send(frame);
    }

    /// Snapshot the cache and subscribe for live frames in one locked step.
    pub fn snapshot_and_subscribe(&mut self) -> (Vec<Frame>, broadcast::Receiver<Frame>) {
        let cached = match &self.capture_error {
            Some(error) => vec![error.clone()],
            None => self.gop.snapshot(),
        };
        (cached, self.tx.subscribe())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Frame> {
        self.tx.subscribe()
    }

    /// Close the stream to all current receivers and clear the cache. Replacing
    /// the sender drops the old one; receivers observe `Closed`.
    pub fn shutdown(&mut self) {
        self.gop.clear();
        self.capture_error = None;
        let (tx, _) = broadcast::channel(1);
        self.tx = tx;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_error_replaces_stale_gop_until_video_returns() {
        let mut video = VideoState::new(8);
        video.publish(nal(vec![0x65], true));
        let mut live = video.subscribe();
        video.publish(Frame::control(
            device_farm_protocol::ControlMsg::PreparingDisplay,
        ));
        assert!(matches!(
            live.try_recv().unwrap().decode_control(),
            Some(device_farm_protocol::ControlMsg::PreparingDisplay)
        ));
        assert!(matches!(
            video.snapshot_and_subscribe().0[0].decode_control(),
            Some(device_farm_protocol::ControlMsg::PreparingDisplay)
        ));
        video.publish(Frame::control(
            device_farm_protocol::ControlMsg::CaptureUnavailable {
                message: "Call in progress".into(),
            },
        ));
        assert!(live.try_recv().unwrap().decode_control().is_some());
        let (snapshot, _) = video.snapshot_and_subscribe();
        assert_eq!(snapshot.len(), 1);
        assert!(matches!(
            snapshot[0].decode_control(),
            Some(device_farm_protocol::ControlMsg::CaptureUnavailable { .. })
        ));
        video.publish(nal(vec![0x65], true));
        assert_eq!(types(&video.snapshot_and_subscribe().0), vec![5]);
    }

    fn nal(data: Vec<u8>, key: bool) -> Frame {
        Frame::video(data, 0, key)
    }

    fn types(frames: &[Frame]) -> Vec<u8> {
        frames
            .iter()
            .map(|frame| match frame {
                Frame::VideoNal(nal) => nal.data[0] & 0x1F,
                _ => 0,
            })
            .collect()
    }

    #[test]
    fn snapshot_starts_with_parameter_sets_and_idr() {
        let mut cache = GopCache::default();
        cache.push(&nal(vec![0x67, 0x42], false)); // SPS
        cache.push(&nal(vec![0x68, 0xce], false)); // PPS
        cache.push(&nal(vec![0x65, 0x88], true)); // IDR
        cache.push(&nal(vec![0x41, 0x01], false)); // delta

        assert_eq!(types(&cache.snapshot()), vec![7, 8, 5, 1]);
    }

    #[test]
    fn deltas_before_the_first_idr_are_not_cached() {
        let mut cache = GopCache::default();
        cache.push(&nal(vec![0x41, 0x01], false));
        cache.push(&nal(vec![0x67, 0x42], false));
        cache.push(&nal(vec![0x65, 0x88], true));
        assert_eq!(types(&cache.snapshot()), vec![7, 5]);
    }

    #[test]
    fn a_new_idr_replaces_the_previous_gop() {
        let mut cache = GopCache::default();
        cache.push(&nal(vec![0x67, 0x42], false));
        cache.push(&nal(vec![0x65, 0x01], true));
        cache.push(&nal(vec![0x41, 0x01], false));

        cache.push(&nal(vec![0x68, 0xce], false));
        cache.push(&nal(vec![0x65, 0x02], true));
        let snapshot = cache.snapshot();
        assert_eq!(types(&snapshot), vec![7, 8, 5]);
        match snapshot.last().unwrap() {
            Frame::VideoNal(nal) => assert_eq!(nal.data, vec![0x65, 0x02]),
            other => panic!("expected IDR, got {other:?}"),
        }
    }

    #[test]
    fn overflowing_gop_is_dropped_not_truncated() {
        let mut cache = GopCache::with_limits(32, 10);
        cache.push(&nal(vec![0x67, 0x42], false));
        cache.push(&nal(vec![0x65; 64], true));
        assert!(
            !types(&cache.snapshot()).contains(&5),
            "undecodable partial GOP kept"
        );

        cache.push(&nal(vec![0x41, 0x01], false));
        assert!(!types(&cache.snapshot()).contains(&5));
    }

    #[test]
    fn pending_parameters_are_snapshotted_before_the_idr() {
        let mut cache = GopCache::default();
        cache.push(&nal(vec![0x67, 0x42], false));
        cache.push(&nal(vec![0x68, 0xce], false));
        assert_eq!(types(&cache.snapshot()), vec![7, 8]);

        cache.push(&nal(vec![0x65, 0x88], true));
        assert_eq!(types(&cache.snapshot()), vec![7, 8, 5]);
    }

    #[test]
    fn snapshot_orders_parameter_sets_canonically() {
        let mut cache = GopCache::default();
        cache.push(&nal(vec![0x06, 0x01], false)); // SEI arrives first
        cache.push(&nal(vec![0x68, 0x01], false)); // PPS
        cache.push(&nal(vec![0x67, 0x01], false)); // SPS
        cache.push(&nal(vec![0x65, 0x88], true));
        assert_eq!(types(&cache.snapshot()), vec![7, 8, 6, 5]);
    }

    #[test]
    fn parameter_sets_are_deduplicated_in_order() {
        let mut cache = GopCache::default();
        cache.push(&nal(vec![0x67, 0x01], false)); // old SPS
        cache.push(&nal(vec![0x68, 0x01], false)); // old PPS
        cache.push(&nal(vec![0x67, 0x02], false)); // new SPS
        cache.push(&nal(vec![0x68, 0x02], false)); // new PPS
        cache.push(&nal(vec![0x65, 0x88], true));

        let snapshot = cache.snapshot();
        assert_eq!(types(&snapshot), vec![7, 8, 5]);
        match (&snapshot[0], &snapshot[1]) {
            (Frame::VideoNal(sps), Frame::VideoNal(pps)) => {
                assert_eq!(sps.data, vec![0x67, 0x02]);
                assert_eq!(pps.data, vec![0x68, 0x02]);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn oversized_parameter_set_is_dropped() {
        let mut cache = GopCache::default();
        cache.push(&nal(vec![0x06; PARAM_MAX_BYTES + 1], false)); // huge SEI
        cache.push(&nal(vec![0x67, 0x42], false));
        cache.push(&nal(vec![0x65, 0x88], true));
        assert_eq!(types(&cache.snapshot()), vec![7, 5]);
    }

    #[test]
    fn hevc_annexb_access_units_cache_from_latest_irap() {
        let mut cache = GopCache::default();
        let delta1 = Frame::video(vec![0, 0, 0, 1, 0x02, 0x01, 0xaa], 1, false);
        let irap = Frame::video(vec![0, 0, 0, 1, 0x26, 0x01, 0xbb], 2, true);
        let delta2 = Frame::video(vec![0, 0, 0, 1, 0x02, 0x01, 0xcc], 3, false);

        cache.push(&delta1);
        assert!(cache.snapshot().is_empty(), "deltas before IRAP ignored");

        cache.push(&irap);
        cache.push(&delta2);
        let snap = cache.snapshot();
        assert_eq!(snap.len(), 2);
        assert!(matches!(&snap[0], Frame::VideoNal(n) if n.is_keyframe));
        assert!(matches!(&snap[1], Frame::VideoNal(n) if !n.is_keyframe));
    }

    #[test]
    fn stream_metrics_reports_idr_interval_and_nal_sizes() {
        let mut metrics = StreamMetrics::default();
        let mut report = None;
        // 300 frames, IDRs at frame 0 and 150 (3 s apart at 50 fps).
        for i in 0..300u64 {
            let key = i == 0 || i == 150;
            let nal = VideoNal {
                data: vec![0x41; if key { 40 } else { 10 }],
                pts_us: i * 20_000,
                is_keyframe: key,
            };
            if let Some(r) = metrics.observe(&nal) {
                report = Some(r);
            }
        }
        let report = report.expect("the window reports after 300 frames");
        assert_eq!(report.frames, 300);
        assert_eq!(report.keyframes, 2);
        assert_eq!(report.max_nal_bytes, 40);
        assert_eq!(report.avg_nal_bytes, 10);
        assert_eq!(report.idr_interval_ms, Some(3_000));

        // The window resets; a further frame does not report immediately.
        assert!(
            metrics
                .observe(&VideoNal {
                    data: vec![0x41; 10],
                    pts_us: 6_000_000,
                    is_keyframe: false,
                })
                .is_none()
        );
    }
}
