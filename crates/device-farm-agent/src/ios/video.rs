//! HEVC → H.264 normalization for the iOS display stream.
//!
//! The CoreDevice display stream is HEVC-only (spike §5), while the browser
//! contract is H.264 Annex-B, so the host decodes HEVC in pure Rust
//! ([`rusty_h265`]) and re-encodes H.264 with OpenH264. The pipeline is fed
//! one Annex-B HEVC access unit at a time on the video task and produces
//! individual H.264 NAL units for `Frame::video`.
//!
//! Every buffer on the path is bounded: the access-unit channel between the
//! display receiver and the decoder drops deltas after congestion until the
//! next IRAP ([`IrapDropper`]), and the encoded-NAL queue drops deltas after
//! overflow until the next keyframe ([`VideoQueue`]), asking the encoder for
//! an IDR so the viewer recovers quickly.
//!
//! `LDF_IOS_PASSTHROUGH=hevc` opts out of normalization: [`VideoPipeline`]
//! then forwards the original HEVC access units ([`HevcPassthrough`]) for a
//! viewer that can decode them in hardware, and `StreamInfo` advertises
//! `codec: "hevc"`.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use device_farm_protocol::frame::VideoNal;
use openh264::{
    encoder::{
        BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, RateControlMode,
        UsageType, VuiConfig,
    },
    formats::YUVSource,
};
use rusty_h265::Decoder;

use crate::h264::{MAX_SCREEN_DIMENSION, MIN_SCREEN_DIMENSION};

/// Default cap on the outbound H.264 bitrate (browser contract: ≤4 Mbps).
pub const DEFAULT_BITRATE_BPS: u32 = 4_000_000;
/// Width the stream is scaled down to before encoding; the aspect ratio is
/// kept. 720 is readable on a phone-sized canvas and keeps software encoding
/// affordable.
pub const MAX_ENCODE_WIDTH: u32 = 720;
/// Tallest frame the H.264 encoder accepts (its vertical limit is 3840).
pub const MAX_ENCODE_HEIGHT: u32 = 3840;
/// Frame rate the encoder is fed at most; the device streams at 60 fps.
pub const TARGET_FPS: u32 = 30;
/// Keyframe interval requested from the encoder (2 s at [`TARGET_FPS`]).
pub const INTRA_PERIOD_FRAMES: u32 = 60;
/// Environment override for the encoder IDR period, used by the GOP-length
/// experiment.
pub const GOP_ENV: &str = "LDF_IOS_GOP_FRAMES";

/// Parses [`GOP_ENV`]; out-of-range or malformed values keep the default.
pub fn gop_frames(value: Option<&str>) -> u32 {
    value
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|frames| (1..=600).contains(frames))
        .unwrap_or(INTRA_PERIOD_FRAMES)
}
/// Capacity of the encoded-NAL queue in front of the outbound channel.
pub const VIDEO_QUEUE_CAPACITY: usize = 32;
/// HEVC access-unit queue capacity between the display receiver and the
/// video pipeline. Sized to absorb brief OS scheduling jitter without tripping
/// unnecessary IRAP recovery drops while draining in microseconds.
pub const ACCESS_UNIT_QUEUE_CAPACITY: usize = 16;

/// Error from an HEVC decoder backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The backend cannot decode this stream (missing parameter sets, no
    /// session, unsupported pixel format).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Unavailable(String),
    /// The backend rejected the stream data.
    Decode(String),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(message) => write!(f, "decoder unavailable: {message}"),
            Self::Decode(message) => write!(f, "decode failed: {message}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// One HEVC decoder backend: software everywhere, VideoToolbox on macOS.
///
/// `nal` is one Annex-B HEVC access unit. The returned frames are 8-bit I420
/// at the picture's visible size, before geometry reconciliation.
pub trait HevcDecoder: Send {
    fn decode(&mut self, nal: &[u8]) -> Result<Vec<I420Frame>, DecodeError>;
    fn flush(&mut self) -> Result<Vec<I420Frame>, DecodeError>;
    /// True for the macOS VideoToolbox backend.
    fn is_hardware(&self) -> bool {
        false
    }
}

/// Pure-Rust HEVC decoder (the cross-platform path).
pub struct SoftwareHevcDecoder {
    decoder: Decoder,
    /// Range declared by the latest SPS VUI (full until an SPS says
    /// otherwise).
    range: ColorRange,
}

impl SoftwareHevcDecoder {
    pub fn new() -> Self {
        Self {
            decoder: Decoder::new(),
            range: ColorRange::Full,
        }
    }

    fn drain(&mut self) -> Result<Vec<I420Frame>, DecodeError> {
        let range = self.range;
        let mut out = Vec::new();
        loop {
            match self.decoder.next_frame() {
                Ok(frame) => out.extend(I420Frame::from_picture_raw(&frame.picture, range)),
                Err(rusty_h265::Error::Again | rusty_h265::Error::Eof) => break,
                Err(error) => {
                    if out.is_empty() {
                        return Err(DecodeError::Decode(error.to_string()));
                    }
                    tracing::debug!(%error, "HEVC decode error after output");
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Adopts the colour range of any SPS carried by this access unit.
    ///
    /// `rusty_h265` parses the SPS VUI but does not expose it, so the range is
    /// read here; an unparseable SPS keeps the last known range.
    fn update_range(&mut self, nal: &[u8]) {
        for unit in split_annexb_units(nal) {
            if hevc_nal_type(&unit) != Some(33) {
                continue;
            }
            match sps_color_range(&unit) {
                Some(range) if range != self.range => {
                    tracing::debug!(?range, "HEVC SPS declared a new colour range");
                    self.range = range;
                }
                Some(_) => {}
                None => {
                    tracing::debug!(
                        "HEVC SPS colour range could not be parsed; keeping the last one"
                    );
                }
            }
        }
    }
}

impl Default for SoftwareHevcDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl HevcDecoder for SoftwareHevcDecoder {
    fn decode(&mut self, nal: &[u8]) -> Result<Vec<I420Frame>, DecodeError> {
        self.update_range(nal);
        self.decoder
            .push_annexb(nal, None)
            .map_err(|error| DecodeError::Decode(error.to_string()))?;
        self.drain()
    }

    fn flush(&mut self) -> Result<Vec<I420Frame>, DecodeError> {
        self.decoder.flush();
        self.drain()
    }
}

#[cfg(target_os = "macos")]
mod hardware {
    //! VideoToolbox HEVC decoder.
    //!
    //! The decoder is fed Annex-B access units, rebuilds the `hvc1` format
    //! description from the stream's VPS/SPS/PPS, and submits length-prefixed
    //! sample buffers to a `VTDecompressionSession`. Decoded `CVPixelBuffer`s
    //! are copied into 8-bit I420 frames; the session and format description
    //! are invalidated on drop or when the parameter sets change.

    use std::{
        collections::VecDeque,
        ptr,
        sync::{Arc, Mutex},
    };

    use apple_cf::{
        cf::{CFDictionary, CFNumber, CFString},
        cm::{CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime},
        cv::CVPixelBuffer,
    };
    use videotoolbox::{decompression::DecompressionSession, session::Codec};

    use super::{
        ColorRange, DecodeError, HevcDecoder, I420Frame, hevc_nal_type, split_annexb_units,
    };

    /// NAL length prefix VideoToolbox expects for `hvc1` sample data.
    const NAL_LENGTH_SIZE: u32 = 4;

    /// 8-bit bi-planar NV12, video range ('420v').
    const PIXEL_FORMAT_420V: u32 = u32::from_be_bytes(*b"420v");
    /// 8-bit bi-planar NV12, full range ('420f').
    const PIXEL_FORMAT_420F: u32 = u32::from_be_bytes(*b"420f");
    /// 10-bit bi-planar, video range ('x420').
    const PIXEL_FORMAT_X420: u32 = u32::from_be_bytes(*b"x420");
    /// 10-bit bi-planar, full range ('xf20').
    const PIXEL_FORMAT_XF20: u32 = u32::from_be_bytes(*b"xf20");
    /// VideoToolbox HEVC decoder.
    pub struct HardwareHevcDecoder {
        width_hint: u32,
        height_hint: u32,
        /// Latest VPS, SPS, PPS, in that order.
        parameter_sets: [Option<Vec<u8>>; 3],
        format: Option<CMFormatDescription>,
        session: Option<DecompressionSession>,
        /// Frames handed back from the decode callback.
        frames: Arc<Mutex<VecDeque<I420Frame>>>,
        /// First error reported by the decode callback.
        decode_error: Arc<Mutex<Option<String>>>,
        pts: i64,
    }

    impl HardwareHevcDecoder {
        /// Creates the decoder when this Mac supports hardware HEVC decode.
        ///
        /// The `width_hint`/`height_hint` are the advertised screen size, used
        /// only for diagnostics: the real dimensions come from the SPS.
        pub fn new(width_hint: u32, height_hint: u32) -> Option<Self> {
            if !DecompressionSession::is_hardware_decode_supported(Codec::HEVC) {
                return None;
            }
            Some(Self {
                width_hint,
                height_hint,
                parameter_sets: Default::default(),
                format: None,
                session: None,
                frames: Arc::new(Mutex::new(VecDeque::new())),
                decode_error: Arc::new(Mutex::new(None)),
                pts: 0,
            })
        }

        /// Builds the `hvc1` format description from the cached parameter sets.
        fn create_format_description(&self) -> Result<CMFormatDescription, DecodeError> {
            let parameter_sets: Vec<&Vec<u8>> = self.parameter_sets.iter().flatten().collect();
            let pointers: Vec<*const u8> = parameter_sets.iter().map(|set| set.as_ptr()).collect();
            let sizes: Vec<usize> = parameter_sets.iter().map(|set| set.len()).collect();
            let mut format: apple_cf::raw::CMFormatDescriptionRef = ptr::null();
            let status = unsafe {
                apple_cf::raw::CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    apple_cf::raw::kCFAllocatorDefault,
                    pointers.len(),
                    pointers.as_ptr(),
                    sizes.as_ptr(),
                    NAL_LENGTH_SIZE.cast_signed(),
                    ptr::null(),
                    &mut format,
                )
            };
            if status != 0 {
                return Err(DecodeError::Unavailable(format!(
                    "CMVideoFormatDescriptionCreateFromHEVCParameterSets failed: {status}"
                )));
            }
            let format = unsafe { CMFormatDescription::from_raw(format.cast_mut().cast()) }
                .ok_or_else(|| DecodeError::Unavailable("null HEVC format description".into()))?;
            if let Some((width, height)) = format.video_dimensions()
                && self.width_hint != 0
                && self.height_hint != 0
                && (width as u32, height as u32) != (self.width_hint, self.height_hint)
            {
                tracing::debug!(
                    width,
                    height,
                    hinted_width = self.width_hint,
                    hinted_height = self.height_hint,
                    "VideoToolbox picture size differs from the advertised screen size"
                );
            }
            Ok(format)
        }

        /// Creates the decompression session on first use.
        fn ensure_session(&mut self) -> Result<(), DecodeError> {
            if self.session.is_some() {
                return Ok(());
            }
            if self.format.is_none() {
                self.format = Some(self.create_format_description()?);
            }
            let frames = Arc::clone(&self.frames);
            let decode_error = Arc::clone(&self.decode_error);
            let attributes = pixel_buffer_attributes();
            let session = DecompressionSession::new_with_image_buffer_attributes(
                self.format.as_ref().expect("format description"),
                Some(&attributes),
                move |frame| {
                    if frame.status != 0 {
                        *decode_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(format!("VideoToolbox decode status {}", frame.status));
                        return;
                    }
                    let Some(buffer) = frame.image_buffer.as_ref() else {
                        return;
                    };
                    match i420_from_pixel_buffer(buffer) {
                        Some(frame) => frames
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push_back(frame),
                        None => {
                            *decode_error
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(format!(
                                    "unsupported VideoToolbox pixel format {:#x}",
                                    buffer.pixel_format()
                                ));
                        }
                    }
                },
            )
            .map_err(|error| {
                DecodeError::Unavailable(format!("VTDecompressionSessionCreate failed: {error}"))
            })?;
            self.session = Some(session);
            Ok(())
        }

        /// Wraps one access unit's NALs in a length-prefixed sample buffer.
        fn build_sample(&mut self, units: &[Vec<u8>]) -> Result<CMSampleBuffer, DecodeError> {
            let mut avcc = Vec::new();
            for unit in units {
                // Parameter sets live in the format description; the
                // access-unit delimiter carries no picture data.
                if matches!(hevc_nal_type(unit), Some(32..=35)) {
                    continue;
                }
                let length = u32::try_from(unit.len())
                    .map_err(|_| DecodeError::Decode("HEVC NAL unit too large".into()))?;
                avcc.extend_from_slice(&length.to_be_bytes());
                avcc.extend_from_slice(unit);
            }
            let block = CMBlockBuffer::create(&avcc)
                .ok_or_else(|| DecodeError::Decode("CMBlockBuffer creation failed".into()))?;
            let timing = apple_cf::raw::CMSampleTimingInfo {
                duration: raw_cm_time(CMTime::new(1, 60)),
                presentationTimeStamp: raw_cm_time(CMTime::new(self.pts, 60)),
                decodeTimeStamp: raw_cm_time(CMTime::INVALID),
            };
            self.pts = self.pts.saturating_add(1);
            let format = self.format.as_ref().expect("format description");
            let mut sample: apple_cf::raw::CMSampleBufferRef = ptr::null_mut();
            let sample_size = avcc.len();
            let status = unsafe {
                apple_cf::raw::CMSampleBufferCreateReady(
                    apple_cf::raw::kCFAllocatorDefault,
                    block.as_ptr().cast(),
                    format.as_ptr().cast_const().cast(),
                    1,
                    1,
                    &timing,
                    1,
                    &sample_size,
                    &mut sample,
                )
            };
            if status != 0 {
                return Err(DecodeError::Decode(format!(
                    "CMSampleBufferCreateReady failed: {status}"
                )));
            }
            unsafe { CMSampleBuffer::from_raw(sample.cast()) }
                .ok_or_else(|| DecodeError::Decode("null HEVC sample buffer".into()))
        }

        /// Moves frames and the first callback error out of the shared slots.
        fn drain(&mut self) -> Result<Vec<I420Frame>, DecodeError> {
            let frames: Vec<I420Frame> = self
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .collect();
            let error = self
                .decode_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(error) = error {
                if frames.is_empty() {
                    return Err(DecodeError::Decode(error));
                }
                tracing::debug!(%error, "VideoToolbox frame error");
            }
            Ok(frames)
        }
    }

    impl HevcDecoder for HardwareHevcDecoder {
        fn decode(&mut self, nal: &[u8]) -> Result<Vec<I420Frame>, DecodeError> {
            let units = split_annexb_units(nal);
            let mut parameter_changed = false;
            let mut has_slice = false;
            for unit in &units {
                match hevc_nal_type(unit) {
                    Some(nal_type @ 32..=34) => {
                        let slot = &mut self.parameter_sets[usize::from(nal_type - 32)];
                        if slot.as_ref() != Some(unit) {
                            *slot = Some(unit.clone());
                            parameter_changed = true;
                        }
                    }
                    Some(nal_type) if nal_type < 32 => has_slice = true,
                    _ => {}
                }
            }
            if parameter_changed {
                // The format description embeds the parameter sets.
                self.session = None;
                self.format = None;
                // Frames decoded for the old parameter sets belong to the
                // old geometry; a stale callback error would mislabel the
                // rebuilt session.
                self.frames
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                *self
                    .decode_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
            if !has_slice {
                return Ok(Vec::new());
            }
            if self.parameter_sets.iter().any(Option::is_none) {
                return Err(DecodeError::Unavailable(
                    "HEVC parameter sets (VPS/SPS/PPS) not received yet".into(),
                ));
            }
            self.ensure_session()?;
            let sample = self.build_sample(&units)?;
            let session = self.session.as_ref().expect("session");
            session.decode(&sample).map_err(|error| {
                DecodeError::Decode(format!("VTDecompressionSessionDecodeFrame failed: {error}"))
            })?;
            session.wait_for_async_frames().map_err(|error| {
                DecodeError::Decode(format!(
                    "VTDecompressionSessionWaitForAsynchronousFrames failed: {error}"
                ))
            })?;
            self.drain()
        }

        fn flush(&mut self) -> Result<Vec<I420Frame>, DecodeError> {
            if let Some(session) = &self.session {
                // Reordered pictures still held by the decoder are emitted
                // before the drain; a failure only costs those frames.
                if let Err(error) = session.finish_delayed_frames() {
                    tracing::debug!(%error, "VTDecompressionSessionFinishDelayedFrames failed");
                }
                session.wait_for_async_frames().map_err(|error| {
                    DecodeError::Decode(format!(
                        "VTDecompressionSessionWaitForAsynchronousFrames failed: {error}"
                    ))
                })?;
            }
            self.drain()
        }

        fn is_hardware(&self) -> bool {
            true
        }
    }

    /// Lowers an `apple_cf` time to the raw CoreMedia layout.
    fn raw_cm_time(time: CMTime) -> apple_cf::raw::CMTime {
        apple_cf::raw::CMTime {
            value: time.value,
            timescale: time.timescale,
            flags: time.flags,
            epoch: time.epoch,
        }
    }

    /// 10-bit sample to 8-bit, rounding to nearest (matches the software
    /// decoder's bit-depth narrowing).
    ///
    /// VideoToolbox's 10-bit bi-planar formats are P010-style: the 10-bit
    /// value is MSB-aligned in the 16-bit container (video-range black is
    /// `64 << 6`), unlike the software decoder's right-aligned samples.
    /// Narrowing is range-agnostic: both limited and full samples scale by
    /// the same factor.
    fn narrow_sample(sample: u16, bytes_per_sample: usize) -> u8 {
        if bytes_per_sample == 1 {
            sample as u8
        } else {
            (((sample >> 6) + 2) >> 2).min(255) as u8
        }
    }

    /// Decoder output attributes: 8-bit 4:2:0 full-range NV12 ('420f'), the
    /// range the pipeline declares to the H.264 encoder. VideoToolbox
    /// converts 4:4:4, higher-bit-depth or video-range pictures itself.
    fn pixel_buffer_attributes() -> CFDictionary {
        // SAFETY: the key is a framework constant; reading its pointer value
        // creates no reference to the static.
        let key = unsafe {
            CFString::from_raw_borrowed(
                apple_cf::raw::kCVPixelBufferPixelFormatTypeKey
                    .cast_mut()
                    .cast(),
            )
        };
        let value = CFNumber::from_u64(u64::from(PIXEL_FORMAT_420F));
        match key {
            Some(key) => CFDictionary::from_pairs(&[(&key, &value)]),
            None => CFDictionary::from_pairs(&[]),
        }
    }

    /// Copies a luma plane row by row, honoring its stride.
    fn copy_luma(
        base: *const u8,
        stride: usize,
        width: usize,
        height: usize,
        bytes_per_sample: usize,
    ) -> Option<Vec<u8>> {
        let row_bytes = width.checked_mul(bytes_per_sample)?;
        if stride < row_bytes {
            return None;
        }
        let mut out = Vec::with_capacity(width * height);
        for row in 0..height {
            // SAFETY: the pixel buffer is locked for the guard's lifetime and
            // the caller checked the plane covers `stride * height` bytes.
            let row_ptr = unsafe { base.add(row * stride) };
            for column in 0..width {
                let sample = if bytes_per_sample == 1 {
                    // SAFETY: within the row's `row_bytes`.
                    u16::from(unsafe { *row_ptr.add(column) })
                } else {
                    // SAFETY: within the row's `row_bytes`.
                    unsafe {
                        u16::from_le_bytes([*row_ptr.add(2 * column), *row_ptr.add(2 * column + 1)])
                    }
                };
                out.push(narrow_sample(sample, bytes_per_sample));
            }
        }
        Some(out)
    }

    /// De-interleaves a bi-planar CbCr plane into separate U and V planes.
    fn copy_chroma(
        base: *const u8,
        stride: usize,
        width: usize,
        height: usize,
        bytes_per_sample: usize,
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        let row_bytes = width.checked_mul(2 * bytes_per_sample)?;
        if stride < row_bytes {
            return None;
        }
        let mut u = Vec::with_capacity(width * height);
        let mut v = Vec::with_capacity(width * height);
        for row in 0..height {
            // SAFETY: the pixel buffer is locked for the guard's lifetime and
            // the caller checked the plane covers `stride * height` bytes.
            let row_ptr = unsafe { base.add(row * stride) };
            for column in 0..width {
                let offset = 2 * column * bytes_per_sample;
                let (cb, cr) = if bytes_per_sample == 1 {
                    // SAFETY: within the row's `row_bytes`.
                    unsafe {
                        (
                            u16::from(*row_ptr.add(offset)),
                            u16::from(*row_ptr.add(offset + 1)),
                        )
                    }
                } else {
                    // SAFETY: within the row's `row_bytes`.
                    unsafe {
                        (
                            u16::from_le_bytes([*row_ptr.add(offset), *row_ptr.add(offset + 1)]),
                            u16::from_le_bytes([
                                *row_ptr.add(offset + 2),
                                *row_ptr.add(offset + 3),
                            ]),
                        )
                    }
                };
                u.push(narrow_sample(cb, bytes_per_sample));
                v.push(narrow_sample(cr, bytes_per_sample));
            }
        }
        Some((u, v))
    }

    /// Copies one decoded `CVPixelBuffer` into 8-bit I420.
    ///
    /// Handles the bi-planar NV12 formats VideoToolbox produces for HEVC
    /// (8-bit and 10-bit, full or video range). Samples are passed through
    /// unchanged and the buffer's range is recorded on the frame; the
    /// pipeline converts video-range frames to full range before encoding.
    fn i420_from_pixel_buffer(buffer: &CVPixelBuffer) -> Option<I420Frame> {
        let (bytes_per_sample, range) = match buffer.pixel_format() {
            PIXEL_FORMAT_420V => (1, ColorRange::Limited),
            PIXEL_FORMAT_420F => (1, ColorRange::Full),
            PIXEL_FORMAT_X420 => (2, ColorRange::Limited),
            PIXEL_FORMAT_XF20 => (2, ColorRange::Full),
            _ => return None,
        };
        if buffer.plane_count() < 2 {
            return None;
        }
        let guard = buffer.lock_read_only().ok()?;
        let width = guard.width();
        let height = guard.height();
        if width == 0 || height == 0 {
            return None;
        }
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        if guard.width_of_plane(0) < width
            || guard.height_of_plane(0) < height
            || guard.width_of_plane(1) < chroma_width
            || guard.height_of_plane(1) < chroma_height
        {
            return None;
        }
        let y = copy_luma(
            guard.base_address_of_plane(0)?,
            guard.bytes_per_row_of_plane(0),
            width,
            height,
            bytes_per_sample,
        )?;
        let (u, v) = copy_chroma(
            guard.base_address_of_plane(1)?,
            guard.bytes_per_row_of_plane(1),
            chroma_width,
            chroma_height,
            bytes_per_sample,
        )?;
        I420Frame::from_decoded_planes(width, height, y, u, v, range)
    }

    #[cfg(test)]
    mod tests {
        use super::narrow_sample;

        #[test]
        fn narrows_left_aligned_p010_samples() {
            // P010 keeps the 10-bit value in the high bits of the 16-bit
            // sample: black is 64 << 6 (0x1000), white is 940 << 6 (0xEB00).
            assert_eq!(narrow_sample(64 << 6, 2), 16);
            assert_eq!(narrow_sample(940 << 6, 2), 235);
            // 1023 << 6 (0xFFC0) rounds past 255 and saturates.
            assert_eq!(narrow_sample(1023 << 6, 2), 255);
            // 8-bit samples pass through untouched.
            assert_eq!(narrow_sample(0x3F, 1), 0x3F);
        }
    }
}

#[cfg(target_os = "macos")]
pub use hardware::HardwareHevcDecoder;

/// Environment variable that forces the software HEVC decoder.
pub const FORCE_SOFTWARE_DECODE_ENV: &str = "LDF_FORCE_SOFTWARE_DECODE";

/// Environment variable that selects HEVC passthrough instead of the H.264
/// transcode (`=hevc`). Unset keeps the browser H.264 contract.
pub const PASSTHROUGH_ENV: &str = "LDF_IOS_PASSTHROUGH";

/// Codec name advertised in `StreamInfo` for passthrough streams.
pub const HEVC_CODEC: &str = "hevc";

/// Environment variable that logs luma statistics for the first encoded
/// frames (`=1`), used to tell limited-range from full-range samples.
pub const VIDEO_STATS_ENV: &str = "LDF_VIDEO_STATS";

/// Frames logged when [`VIDEO_STATS_ENV`] is enabled.
pub const VIDEO_STATS_FRAMES: usize = 30;

/// Number of frames to log for an override value: [`VIDEO_STATS_FRAMES`]
/// when it is `1`, none otherwise.
fn video_stats_frames(value: Option<&str>) -> usize {
    if value.is_some_and(|value| value.trim() == "1") {
        VIDEO_STATS_FRAMES
    } else {
        0
    }
}

/// True when the override value disables hardware decode (`=1`).
pub fn force_software_decode(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim() == "1")
}

/// True when the stream should forward native HEVC access units without
/// CPU decode/re-encode.
///
/// Defaults to `true` (native 60 fps zero-transcode streaming) when unset or
/// empty; explicit opt-out values (`h264`, `0`, `false`, `off`, `no`) select
/// the legacy H.264 transcode path.
pub fn hevc_passthrough(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => true,
        Some(v) => !matches!(
            v.to_ascii_lowercase().as_str(),
            "h264" | "0" | "false" | "off" | "no"
        ),
    }
}

/// True when the environment selects HEVC passthrough.
pub fn hevc_passthrough_enabled() -> bool {
    hevc_passthrough(std::env::var(PASSTHROUGH_ENV).ok().as_deref())
}

/// Codec advertised in `StreamInfo`: `Some("hevc")` for passthrough, absent
/// for the default H.264 contract (old viewers then see the old shape).
pub fn stream_codec(passthrough: bool) -> Option<String> {
    passthrough.then(|| HEVC_CODEC.to_string())
}

/// Picks a decoder from a forced-software flag and an optional hardware one.
fn select_decoder_with(
    force_software: bool,
    hardware: Option<Box<dyn HevcDecoder>>,
) -> Box<dyn HevcDecoder> {
    match hardware {
        Some(hardware) if !force_software => hardware,
        _ => Box::new(SoftwareHevcDecoder::new()),
    }
}

/// Picks the HEVC decoder: VideoToolbox on macOS when the hardware supports
/// the stream, software otherwise (and when `LDF_FORCE_SOFTWARE_DECODE=1`).
pub fn select_decoder(width_hint: u32, height_hint: u32) -> Box<dyn HevcDecoder> {
    let force_software =
        force_software_decode(std::env::var(FORCE_SOFTWARE_DECODE_ENV).ok().as_deref());
    #[cfg(target_os = "macos")]
    let hardware = if force_software {
        None
    } else {
        HardwareHevcDecoder::new(width_hint, height_hint)
            .map(|decoder| Box::new(decoder) as Box<dyn HevcDecoder>)
    };
    #[cfg(not(target_os = "macos"))]
    let hardware = {
        let _ = (width_hint, height_hint);
        None
    };
    select_decoder_with(force_software, hardware)
}

/// Strips one leading Annex-B start code (`00 00 01` or `00 00 00 01`).
pub fn strip_start_code(nal: &[u8]) -> &[u8] {
    if let Some(rest) = nal.strip_prefix(&[0, 0, 0, 1]) {
        rest
    } else if let Some(rest) = nal.strip_prefix(&[0, 0, 1]) {
        rest
    } else {
        nal
    }
}

/// Annex-B start codes as `(start_offset, payload_offset)`.
///
/// A 4-byte code is reported from its first zero so that zero is not
/// mistaken for NAL payload.
fn start_codes(buf: &[u8]) -> Vec<(usize, usize)> {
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

/// Splits a complete Annex-B buffer into NAL units (start codes stripped).
///
/// Unlike a streaming splitter, the trailing NAL is emitted too: encoded
/// frames end at the last NAL of the buffer.
pub fn split_annexb_units(stream: &[u8]) -> Vec<Vec<u8>> {
    let starts = start_codes(stream);
    let mut out = Vec::with_capacity(starts.len());
    for (index, &(_, payload)) in starts.iter().enumerate() {
        let end = starts
            .get(index + 1)
            .map(|&(start, _)| start)
            .unwrap_or(stream.len());
        if payload < end {
            out.push(stream[payload..end].to_vec());
        }
    }
    out
}

/// H.264 NAL type of one NAL unit (first payload byte & 0x1F).
pub fn h264_nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|byte| byte & 0x1F)
}

/// True for an H.264 IDR slice (NAL type 5), the only decodable start point.
pub fn is_h264_keyframe(nal: &[u8]) -> bool {
    h264_nal_type(nal) == Some(5)
}

/// HEVC NAL type of one NAL unit (bits 1..=6 of the first byte).
pub fn hevc_nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|byte| (byte >> 1) & 0x3F)
}

/// HEVC NAL types that are IRAP pictures (IDR/CRA/BLA, a decodable start).
const HEVC_IRAP: std::ops::RangeInclusive<u8> = 16..=23;
/// HEVC access-unit delimiter NAL type.
const HEVC_AUD: u8 = 35;

/// True when an Annex-B HEVC access unit contains an IRAP slice.
pub fn hevc_au_is_irap(au: &[u8]) -> bool {
    split_annexb_units(au)
        .iter()
        .any(|nal| hevc_nal_type(nal).is_some_and(|nal_type| HEVC_IRAP.contains(&nal_type)))
}

/// Cap on the buffered partial access unit; a stream that never terminates a
/// unit is dropped rather than growing without bound.
pub const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;

/// Splits Annex-B HEVC bytes into complete access units at AUD boundaries.
///
/// The display depacketizer writes an AUD before every new access unit, so
/// everything before an AUD (other than a leading one) is one complete unit.
/// A partial trailing unit stays buffered until more data arrives, capped at
/// [`MAX_PENDING_BYTES`].
#[derive(Debug, Default)]
pub struct AccessUnitSplitter {
    pending: Vec<u8>,
    overflowed: bool,
}

impl AccessUnitSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `bytes` and returns every access unit that is now complete.
    ///
    /// When the buffered partial unit exceeds [`MAX_PENDING_BYTES`] it is
    /// discarded (the stream is out of sync); [`take_overflow`] reports it so
    /// the caller can wait for a fresh IRAP.
    ///
    /// [`take_overflow`]: Self::take_overflow
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(boundary) = self.next_aud_boundary() {
            out.push(self.pending.drain(..boundary).collect());
        }
        if self.pending.len() > MAX_PENDING_BYTES {
            self.pending.clear();
            self.overflowed = true;
        }
        out
    }

    /// Start offset of the next AUD that follows buffered data.
    fn next_aud_boundary(&self) -> Option<usize> {
        start_codes(&self.pending)
            .into_iter()
            .find_map(|(start, payload)| {
                (start > 0
                    && hevc_nal_type(self.pending.get(payload..).unwrap_or(&[])) == Some(HEVC_AUD))
                .then_some(start)
            })
    }

    /// Complete units still buffered (the trailing one is incomplete).
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Emits any buffered partial access unit immediately (called when the
    /// RTP marker bit signals the end of the current frame, avoiding a
    /// full-frame stall waiting for the next AUD).
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.pending))
        }
    }

    /// True when the last feed discarded an oversized partial unit. Clears
    /// the flag.
    pub fn take_overflow(&mut self) -> bool {
        std::mem::take(&mut self.overflowed)
    }
}

/// Drops HEVC access units after congestion until the next IRAP.
///
/// Dropping an arbitrary delta breaks the decoder's reference chain, so the
/// only safe resume point is an IRAP, which resets the picture state.
#[derive(Debug, Default)]
pub struct IrapDropper {
    awaiting_irap: bool,
    dropped: u64,
}

impl IrapDropper {
    /// True when the access unit should be forwarded to the decoder.
    pub fn admit(&mut self, au_is_irap: bool) -> bool {
        if !self.awaiting_irap {
            return true;
        }
        if au_is_irap {
            self.awaiting_irap = false;
            true
        } else {
            self.dropped += 1;
            false
        }
    }

    /// Marks the consumer as behind: drop deltas until the next IRAP.
    pub fn congest(&mut self) {
        self.awaiting_irap = true;
    }

    /// Access units dropped since the last reset.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// True while deltas are being dropped.
    pub fn awaiting_irap(&self) -> bool {
        self.awaiting_irap
    }
}

/// Bounded queue of encoded H.264 NAL units for the outbound channel.
///
/// On overflow the queued deltas are dropped and the queue stays closed until
/// the next keyframe, so a slow viewer never accumulates a backlog of frames
/// that can no longer be decoded. [`VideoQueue::needs_keyframe`] tells the
/// pipeline to force an IDR.
#[derive(Debug)]
pub struct VideoQueue {
    capacity: usize,
    frames: VecDeque<VideoNal>,
    dropping: bool,
    dropped: u64,
}

impl VideoQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            frames: VecDeque::new(),
            dropping: false,
            dropped: 0,
        }
    }

    /// Offers one NAL unit. Returns false when it was dropped.
    pub fn push(&mut self, nal: VideoNal) -> bool {
        if self.dropping {
            if nal.is_keyframe {
                self.frames.push_back(nal);
                while self.frames.len() > self.capacity {
                    self.frames.pop_front();
                }
                self.dropping = false;
                return true;
            }
            // Parameter sets are tiny and the next IDR is undecodable
            // without them, so they survive the drop window (latest wins).
            if let Some(nal_type @ 7..=8) = h264_nal_type(&nal.data) {
                self.frames
                    .retain(|queued| h264_nal_type(&queued.data) != Some(nal_type));
                if self.frames.len() == self.capacity {
                    self.frames.pop_front();
                }
                self.frames.push_back(nal);
                return true;
            }
            self.dropped += 1;
            return false;
        }
        if self.frames.len() < self.capacity {
            self.frames.push_back(nal);
            return true;
        }
        // Overflow: everything queued is undecodable after the gap. A fresh
        // keyframe supersedes it; otherwise wait for the next one.
        self.dropped += self.frames.len() as u64;
        self.frames.clear();
        if nal.is_keyframe {
            self.frames.push_back(nal);
            true
        } else {
            self.dropped += 1;
            self.dropping = true;
            false
        }
    }

    pub fn pop(&mut self) -> Option<VideoNal> {
        self.frames.pop_front()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Drops every queued NAL unit.
    ///
    /// Used when the stream geometry changes: units encoded for the old size
    /// are undecodable once the viewer resets, and the new parameter sets and
    /// IDR must be the first thing it sees.
    pub fn clear(&mut self) {
        self.frames.clear();
    }

    /// Marks the consumer as behind: drop deltas until the next keyframe.
    pub fn congest(&mut self) {
        self.dropping = true;
    }

    /// NAL units dropped since the last reset.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// True while waiting for a keyframe to reopen the queue.
    pub fn needs_keyframe(&self) -> bool {
        self.dropping
    }
}

/// Minimum spacing between encoded frames for `fps`.
pub fn frame_interval(fps: u32) -> Duration {
    if fps == 0 {
        Duration::ZERO
    } else {
        Duration::from_micros(1_000_000 / u64::from(fps))
    }
}

/// True when a decoded frame should be encoded at `now`.
pub fn should_encode(last: Option<Instant>, now: Instant, interval: Duration) -> bool {
    match last {
        None => true,
        Some(last) => interval.is_zero() || now.saturating_duration_since(last) >= interval,
    }
}

/// Output size for a picture scaled down to at most `max_width`.
///
/// Keeps the aspect ratio, never upscales, and rounds to even dimensions
/// (chroma is subsampled).
pub fn scale_plan(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let out_w = (width.min(max_width.max(2)).max(2)) & !1;
    let out_h = ((u64::from(height) * u64::from(out_w) + u64::from(width) / 2) / u64::from(width))
        .max(2) as u32
        & !1;
    (out_w, out_h)
}

/// How a decoded picture relates to the geometry advertised in `StreamInfo`.
///
/// The CoreDevice stream is the device UI padded to encoder alignment on the
/// right and bottom (measured: for a 1170x2532 display the stream is
/// 1184x2576, content ends at column 1169, and rows past 2532 are black or
/// encoder noise), so the advertised size is the authoritative content
/// rectangle and the input coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryMatch {
    /// Same size, or no advertised size to compare against.
    Exact,
    /// The picture is the advertised size plus a small right/bottom pad.
    Padded,
    /// The picture differs in a way padding cannot explain.
    Mismatched,
}

/// Largest accepted pad, as a divisor of the advertised size (5%).
const GEOMETRY_PAD_FRACTION: u64 = 20;

/// Classifies a decoded picture against the advertised `StreamInfo` size.
pub fn classify_geometry(advertised: (u32, u32), picture: (u32, u32)) -> GeometryMatch {
    if advertised.0 == 0 || advertised.1 == 0 || picture.0 == 0 || picture.1 == 0 {
        return GeometryMatch::Exact;
    }
    if advertised == picture {
        return GeometryMatch::Exact;
    }
    if picture.0 >= advertised.0
        && picture.1 >= advertised.1
        && u64::from(picture.0 - advertised.0) * GEOMETRY_PAD_FRACTION <= u64::from(advertised.0)
        && u64::from(picture.1 - advertised.1) * GEOMETRY_PAD_FRACTION <= u64::from(advertised.1)
    {
        return GeometryMatch::Padded;
    }
    GeometryMatch::Mismatched
}

/// YUV sample range of a frame, mirroring the `video_full_range_flag` of the
/// H.264/H.265 VUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorRange {
    /// Studio swing: luma `16..=235`, chroma `16..=240` (neutral 128).
    Limited,
    /// Full swing: every 8-bit value is used (neutral chroma 128).
    Full,
}

impl ColorRange {
    /// Expands one limited-range luma sample to full range. Full-range
    /// samples pass through unchanged, so a frame tagged full is never
    /// converted twice.
    pub fn expand_luma(self, sample: u8) -> u8 {
        match self {
            Self::Full => sample,
            Self::Limited => {
                let expanded = (u16::from(sample).saturating_sub(16) * 255 + 109) / 219;
                expanded.min(255) as u8
            }
        }
    }

    /// Expands one limited-range chroma sample to full range around the 128
    /// neutral point. Full-range samples pass through unchanged.
    pub fn expand_chroma(self, sample: u8) -> u8 {
        match self {
            Self::Full => sample,
            Self::Limited => {
                let centred = i32::from(sample) - 128;
                let scaled = if centred >= 0 {
                    (centred * 255 + 112) / 224
                } else {
                    -((-centred * 255 + 112) / 224)
                };
                (scaled + 128).clamp(0, 255) as u8
            }
        }
    }
}

/// Range implied by a VUI: full range when the VUI is absent (the iPhone
/// display stream is full range and `rusty_h265` does not expose the parsed
/// VUI), otherwise the signaled flag; a VUI without `video_signal_type`
/// follows the H.265 default of limited range.
fn vui_color_range(vui_present: bool, video_full_range: Option<bool>) -> ColorRange {
    match (vui_present, video_full_range) {
        (false, _) => ColorRange::Full,
        (true, Some(true)) => ColorRange::Full,
        (true, _) => ColorRange::Limited,
    }
}

/// Bounded MSB-first bit reader over an RBSP.
struct RbspBits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> RbspBits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let bit = u32::from((byte >> (7 - (self.pos % 8))) & 1);
        self.pos += 1;
        Some(bit)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.bit()? == 1)
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Some(value)
    }

    /// Unsigned Exp-Golomb, bounded so a corrupt stream cannot loop.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    /// Signed Exp-Golomb.
    fn se(&mut self) -> Option<i32> {
        let value = self.ue()?;
        Some(if value % 2 == 1 {
            value.div_ceil(2) as i32
        } else {
            -((value / 2) as i32)
        })
    }
}

/// Strips emulation prevention bytes after two zero bytes.
fn unescape_rbsp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            // The zero run belongs to the escaped bytes, not the RBSP: the
            // byte after an emulation prevention byte starts a fresh run.
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Skips `profile_tier_level()` (H.265 §7.3.3).
fn skip_profile_tier_level(
    r: &mut RbspBits,
    profile_present: bool,
    max_sub_layers_minus1: u32,
) -> Option<()> {
    if profile_present {
        r.bits(2)?; // general_profile_space
        r.bit()?; // general_tier_flag
        r.bits(5)?; // general_profile_idc
        r.bits(32)?; // general_profile_compatibility_flags
        r.bit()?; // general_progressive_source_flag
        r.bit()?; // general_interlaced_source_flag
        r.bit()?; // general_non_packed_constraint_flag
        r.bit()?; // general_frame_only_constraint_flag
        r.bits(32)?; // general_reserved_zero_43bits (low 32)
        r.bits(12)?; // general_reserved_zero_43bits (high 12 + general_inbld_flag/reserved bit)
    }
    r.bits(8)?; // general_level_idc
    let n = max_sub_layers_minus1 as usize;
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for item in sub_profile.iter_mut().take(n) {
        *item = r.flag()?;
    }
    for item in sub_level.iter_mut().take(n) {
        *item = r.flag()?;
    }
    if n > 0 {
        for _ in n..8 {
            r.bits(2)?; // reserved_zero_2bits
        }
    }
    for i in 0..n {
        if sub_profile[i] {
            r.bits(32)?;
            r.bits(32)?;
            r.bits(24)?;
        }
        if sub_level[i] {
            r.bits(8)?;
        }
    }
    Some(())
}

/// Skips `scaling_list_data()` (H.265 §7.3.4).
fn skip_scaling_list_data(r: &mut RbspBits) -> Option<()> {
    for size_id in 0..4 {
        let step = if size_id == 3 { 3 } else { 1 };
        let coef_num = 64.min(1 << (4 + (size_id << 1)));
        let mut matrix_id = 0;
        while matrix_id < 6 {
            if r.flag()? {
                if size_id > 1 {
                    r.se()?; // scaling_list_dc_coef_minus8
                }
                for _ in 0..coef_num {
                    r.se()?; // scaling_list_delta_coef
                }
            } else {
                r.ue()?; // scaling_list_pred_matrix_id_delta
            }
            matrix_id += step;
        }
    }
    Some(())
}

/// One short-term reference picture set, kept only as signed POC deltas so
/// predicted sets can be skipped with the right bit count.
#[derive(Default, Clone)]
struct RefPicSet {
    neg: Vec<i32>,
    pos: Vec<i32>,
}

impl RefPicSet {
    fn num_delta_pocs(&self) -> usize {
        self.neg.len() + self.pos.len()
    }
}

/// Skips `st_ref_pic_set(idx)` (H.265 §7.3.7), tracking the derived sets
/// because a predicted set's syntax length depends on the referenced set.
fn skip_st_ref_pic_set(r: &mut RbspBits, index: usize, sets: &mut Vec<RefPicSet>) -> Option<()> {
    let inter = if index != 0 { r.flag()? } else { false };
    let mut set = RefPicSet::default();
    if inter {
        // delta_idx_minus1 is only present in slice headers, not the SPS.
        let delta_rps_sign = r.flag()?;
        let abs_delta_rps_minus1 = r.ue()?;
        if abs_delta_rps_minus1 > 32767 {
            return None;
        }
        let delta_rps = (1 - 2 * i32::from(delta_rps_sign)) * (abs_delta_rps_minus1 as i32 + 1);
        let reference = sets.get(index - 1)?.clone();
        let n = reference.num_delta_pocs();
        if n > 16 {
            return None;
        }
        let mut used = vec![false; n + 1];
        let mut use_delta = vec![true; n + 1];
        for j in 0..=n {
            used[j] = r.flag()?;
            if !used[j] {
                use_delta[j] = r.flag()?;
            }
        }
        // (7-61) and (7-62): keep only the deltas, not the used flags.
        for j in (0..reference.pos.len()).rev() {
            let delta = reference.pos[j] + delta_rps;
            let k = reference.neg.len() + j;
            if delta < 0 && use_delta[k] {
                set.neg.push(delta);
            }
        }
        if delta_rps < 0 && use_delta[n] {
            set.neg.push(delta_rps);
        }
        for j in 0..reference.neg.len() {
            let delta = reference.neg[j] + delta_rps;
            if delta < 0 && use_delta[j] {
                set.neg.push(delta);
            }
        }
        for j in (0..reference.neg.len()).rev() {
            let delta = reference.neg[j] + delta_rps;
            if delta > 0 && use_delta[j] {
                set.pos.push(delta);
            }
        }
        if delta_rps > 0 && use_delta[n] {
            set.pos.push(delta_rps);
        }
        for j in 0..reference.pos.len() {
            let delta = reference.pos[j] + delta_rps;
            let k = reference.neg.len() + j;
            if delta > 0 && use_delta[k] {
                set.pos.push(delta);
            }
        }
    } else {
        let num_negative = r.ue()?;
        let num_positive = r.ue()?;
        if num_negative > 16 || num_positive > 16 {
            return None;
        }
        let mut prev = 0i32;
        for _ in 0..num_negative {
            let delta = r.ue()?;
            if delta > 32767 {
                return None;
            }
            r.bit()?; // used_by_curr_pic_flag
            prev -= delta as i32 + 1;
            set.neg.push(prev);
        }
        prev = 0;
        for _ in 0..num_positive {
            let delta = r.ue()?;
            if delta > 32767 {
                return None;
            }
            r.bit()?; // used_by_curr_pic_flag
            prev += delta as i32 + 1;
            set.pos.push(prev);
        }
    }
    if set.num_delta_pocs() > 16 {
        return None;
    }
    sets.push(set);
    Some(())
}

/// Visible picture dimensions `(width, height)` declared by one HEVC SPS NAL
/// unit (start code stripped), applying conformance window cropping per
/// ITU-T H.265 §7.4.3.2.1.
pub fn hevc_sps_dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    if sps.len() < 2 || hevc_nal_type(sps) != Some(33) {
        return None;
    }
    let rbsp = unescape_rbsp(&sps[2..]);
    let mut r = RbspBits::new(&rbsp);
    r.bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.bits(3)?;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    r.bit()?; // sps_temporal_id_nesting_flag
    skip_profile_tier_level(&mut r, true, max_sub_layers_minus1)?;
    r.ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.ue()?;
    if chroma_format_idc > 3 {
        return None;
    }
    if chroma_format_idc == 3 {
        r.bit()?; // separate_colour_plane_flag
    }
    let width = r.ue()?;
    let height = r.ue()?;
    if width == 0 || height == 0 {
        return None;
    }
    let (crop_w, crop_h) = if r.flag()? {
        let left = r.ue()?;
        let right = r.ue()?;
        let top = r.ue()?;
        let bottom = r.ue()?;
        let (sub_w, sub_h) = match chroma_format_idc {
            1 => (2u32, 2u32),
            2 => (2u32, 1u32),
            _ => (1u32, 1u32),
        };
        let cw = left.checked_add(right)?.checked_mul(sub_w)?;
        let ch = top.checked_add(bottom)?.checked_mul(sub_h)?;
        (cw, ch)
    } else {
        (0, 0)
    };
    let visible_w = width.checked_sub(crop_w)?;
    let visible_h = height.checked_sub(crop_h)?;
    if visible_w == 0 || visible_h == 0 {
        return None;
    }
    Some((visible_w, visible_h))
}

/// Colour range declared by one Annex-B HEVC SPS NAL unit.
///
/// Walks the SPS syntax up to the VUI's `video_signal_type` and nothing
/// further. Every count is bounded and truncation returns `None`; a stream
/// without a VUI is assumed full range (see [`vui_color_range`]).
pub fn sps_color_range(sps: &[u8]) -> Option<ColorRange> {
    if sps.len() < 2 || hevc_nal_type(sps) != Some(33) {
        return None;
    }
    let rbsp = unescape_rbsp(&sps[2..]);
    let mut r = RbspBits::new(&rbsp);
    r.bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.bits(3)?;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    r.bit()?; // sps_temporal_id_nesting_flag
    skip_profile_tier_level(&mut r, true, max_sub_layers_minus1)?;
    r.ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.ue()?;
    if chroma_format_idc > 3 {
        return None;
    }
    if chroma_format_idc == 3 {
        r.bit()?; // separate_colour_plane_flag
    }
    let width = r.ue()?;
    let height = r.ue()?;
    if width == 0 || height == 0 {
        return None;
    }
    if r.flag()? {
        for _ in 0..4 {
            r.ue()?; // conformance window offsets
        }
    }
    r.ue()?; // bit_depth_luma_minus8
    r.ue()?; // bit_depth_chroma_minus8
    let log2_max_poc_lsb_minus4 = r.ue()?;
    if log2_max_poc_lsb_minus4 > 12 {
        return None;
    }
    let ordering_present = r.flag()?;
    let start = if ordering_present {
        0
    } else {
        max_sub_layers_minus1
    };
    for _ in start..=max_sub_layers_minus1 {
        r.ue()?; // sps_max_dec_pic_buffering_minus1
        r.ue()?; // sps_max_num_reorder_pics
        r.ue()?; // sps_max_latency_increase_plus1
    }
    let log2_min_cb = r.ue()?.checked_add(3)?;
    let log2_ctb = log2_min_cb.checked_add(r.ue()?)?;
    if !(4..=6).contains(&log2_ctb) {
        return None;
    }
    r.ue()?; // log2_min_luma_transform_block_size_minus2
    r.ue()?; // log2_diff_max_min_luma_transform_block_size
    r.ue()?; // max_transform_hierarchy_depth_inter
    r.ue()?; // max_transform_hierarchy_depth_intra
    if r.flag()? {
        // sps_scaling_list_data_present_flag
        if r.flag()? {
            skip_scaling_list_data(&mut r)?;
        }
    }
    r.bit()?; // amp_enabled_flag
    r.bit()?; // sample_adaptive_offset_enabled_flag
    if r.flag()? {
        r.bits(4)?; // pcm_sample_bit_depth_luma_minus1
        r.bits(4)?; // pcm_sample_bit_depth_chroma_minus1
        r.ue()?; // log2_min_pcm_luma_coding_block_size_minus3
        r.ue()?; // log2_diff_max_min_pcm_luma_coding_block_size
        r.bit()?; // pcm_loop_filter_disabled_flag
    }
    let num_short_term_ref_pic_sets = r.ue()?;
    if num_short_term_ref_pic_sets > 64 {
        return None;
    }
    let mut sets = Vec::with_capacity(num_short_term_ref_pic_sets as usize);
    for index in 0..num_short_term_ref_pic_sets as usize {
        skip_st_ref_pic_set(&mut r, index, &mut sets)?;
    }
    if r.flag()? {
        let num_long_term = r.ue()?;
        if num_long_term > 32 {
            return None;
        }
        for _ in 0..num_long_term {
            r.bits(log2_max_poc_lsb_minus4 + 4)?; // lt_ref_pic_poc_lsb_sps
            r.bit()?; // used_by_curr_pic_lt_sps_flag
        }
    }
    r.bit()?; // sps_temporal_mvp_enabled_flag
    r.bit()?; // strong_intra_smoothing_enabled_flag
    let vui_present = r.flag()?;
    if !vui_present {
        return Some(vui_color_range(false, None));
    }
    // vui_parameters()
    if r.flag()? && r.bits(8)? == 255 {
        r.bits(16)?; // sar_width
        r.bits(16)?; // sar_height
    }
    if r.flag()? {
        r.bit()?; // overscan_appropriate_flag
    }
    let video_signal_type = if r.flag()? {
        r.bits(3)?; // video_format
        let full_range = r.flag()?;
        if r.flag()? {
            r.bits(8)?; // colour_primaries
            r.bits(8)?; // transfer_characteristics
            r.bits(8)?; // matrix_coeffs
        }
        Some(full_range)
    } else {
        None
    };
    Some(vui_color_range(true, video_signal_type))
}

/// One 8-bit I420 frame.
///
/// Decoders produce frames at the picture's visible size; [`Self::reconcile`]
/// (or [`Self::from_picture`]) crops and scales them to the encode geometry.
/// `range` records the sample range so video-range frames are expanded once
/// before encoding: the HEVC decoder tags frames from the SPS VUI, the
/// VideoToolbox path from the pixel buffer format, and the MJPEG path is
/// full-range JPEG YCbCr.
pub struct I420Frame {
    width: usize,
    height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    range: ColorRange,
    /// Visible source content size before scaling.
    content: (u32, u32),
}

impl I420Frame {
    /// Builds an I420 frame from raw 8-bit planes (for example a decoded
    /// MJPEG frame), scaling it down to at most [`MAX_ENCODE_WIDTH`] when
    /// needed. Returns None for empty or inconsistent plane sizes.
    pub fn from_yuv_planes(
        width: usize,
        height: usize,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let chroma_w = width.div_ceil(2);
        let chroma_h = height.div_ceil(2);
        if y.len() < width * height
            || u.len() < chroma_w * chroma_h
            || v.len() < chroma_w * chroma_h
        {
            return None;
        }
        let (out_w, out_h) = scale_plan(width as u32, height as u32, MAX_ENCODE_WIDTH);
        if out_w == 0 || out_h == 0 || out_h > MAX_ENCODE_HEIGHT {
            return None;
        }
        let (out_w, out_h) = (out_w as usize, out_h as usize);
        let (out_chroma_w, out_chroma_h) = (out_w.div_ceil(2), out_h.div_ceil(2));
        Some(Self {
            width: out_w,
            height: out_h,
            y: resample_plane_8bit(&y, width, height, out_w, out_h),
            u: resample_plane_8bit(&u, chroma_w, chroma_h, out_chroma_w, out_chroma_h),
            v: resample_plane_8bit(&v, chroma_w, chroma_h, out_chroma_w, out_chroma_h),
            // JPEG/YCbCr planes from a MJPEG decoder are full range.
            range: ColorRange::Full,
            content: (width as u32, height as u32),
        })
    }

    /// Builds a frame from a decoder's 8-bit I420 planes at their visible
    /// size, without scaling, tagged with the sample range of the source.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn from_decoded_planes(
        width: usize,
        height: usize,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        range: ColorRange,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let chroma_w = width.div_ceil(2);
        let chroma_h = height.div_ceil(2);
        if y.len() < width * height
            || u.len() < chroma_w * chroma_h
            || v.len() < chroma_w * chroma_h
        {
            return None;
        }
        Some(Self {
            width,
            height,
            y,
            u,
            v,
            range,
            content: (width as u32, height as u32),
        })
    }

    /// Cropped and scaled dimensions.
    pub fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Visible source content size before scaling.
    pub fn content_size(&self) -> (u32, u32) {
        self.content
    }

    /// Crops a decoded HEVC picture to its visible rectangle, scales it down
    /// to at most [`MAX_ENCODE_WIDTH`], and converts it to 8-bit I420.
    ///
    /// `advertised` is the `StreamInfo` geometry the viewer and HID
    /// coordinates use. When the picture is that size plus a right/bottom
    /// encoder pad it is cropped back to the advertised rectangle; when it
    /// differs in any other way the picture is scaled into the advertised
    /// aspect ratio so viewer coordinates stay consistent with the device UI.
    ///
    /// Assumes full-range samples: `rusty_h265::Picture` carries no range
    /// metadata. The live software path parses the SPS VUI and calls
    /// [`Self::from_picture_raw`] with the detected range instead.
    ///
    /// Returns None for an empty picture or geometry that cannot be mapped.
    pub fn from_picture(
        picture: &rusty_h265::Picture,
        advertised: Option<(u32, u32)>,
    ) -> Option<Self> {
        Self::from_picture_raw(picture, ColorRange::Full)?.reconcile(advertised)
    }

    /// Converts a decoded HEVC picture to 8-bit I420 at its visible size,
    /// before geometry reconciliation, tagged with `range`.
    fn from_picture_raw(picture: &rusty_h265::Picture, range: ColorRange) -> Option<Self> {
        let (crop_x, crop_y, crop_w, crop_h) = picture.crop;
        if crop_w == 0 || crop_h == 0 {
            return None;
        }
        let y = resample_plane(
            &picture.planes[0],
            crop_x,
            crop_y,
            crop_w,
            crop_h,
            crop_w,
            crop_h,
            picture.bit_depth_luma,
        )?;
        let chroma_w = crop_w.div_ceil(2);
        let chroma_h = crop_h.div_ceil(2);
        let (u, v) = match picture.chroma_format_idc {
            0 => (
                vec![128; chroma_w * chroma_h],
                vec![128; chroma_w * chroma_h],
            ),
            format => {
                let (sub_x, sub_y) = match format {
                    1 => (2, 2), // 4:2:0
                    2 => (2, 1), // 4:2:2
                    _ => (1, 1), // 4:4:4
                };
                let u = resample_plane(
                    &picture.planes[1],
                    crop_x / sub_x,
                    crop_y / sub_y,
                    crop_w.div_ceil(sub_x),
                    crop_h.div_ceil(sub_y),
                    chroma_w,
                    chroma_h,
                    picture.bit_depth_chroma,
                )?;
                let v = resample_plane(
                    &picture.planes[2],
                    crop_x / sub_x,
                    crop_y / sub_y,
                    crop_w.div_ceil(sub_x),
                    crop_h.div_ceil(sub_y),
                    chroma_w,
                    chroma_h,
                    picture.bit_depth_chroma,
                )?;
                (u, v)
            }
        };
        Some(Self {
            width: crop_w,
            height: crop_h,
            y,
            u,
            v,
            range,
            content: (crop_w as u32, crop_h as u32),
        })
    }

    /// Sample range of the frame's planes.
    pub fn range(&self) -> ColorRange {
        self.range
    }

    /// Expands video-range samples to full range, preserving black and
    /// white. A full-range frame is returned untouched, so it is never
    /// converted twice.
    pub fn into_full_range(mut self) -> Self {
        let range = self.range;
        if range == ColorRange::Full {
            return self;
        }
        for sample in &mut self.y {
            *sample = range.expand_luma(*sample);
        }
        for sample in self.u.iter_mut().chain(self.v.iter_mut()) {
            *sample = range.expand_chroma(*sample);
        }
        self.range = ColorRange::Full;
        self
    }

    /// Crops and scales this decoded frame to the encoder geometry for
    /// `advertised`, returning None when it cannot be encoded.
    fn reconcile(self, advertised: Option<(u32, u32)>) -> Option<Self> {
        let plan = plan_encode_geometry(self.content, advertised)?;
        if plan.out_h > MAX_ENCODE_HEIGHT {
            return None;
        }
        self.resample_to(plan)
    }

    /// Crops the planned content rectangle out of this frame and box-filters
    /// it to the planned encode size.
    fn resample_to(self, plan: EncodeGeometry) -> Option<Self> {
        if plan.crop_w > self.width || plan.crop_h > self.height {
            return None;
        }
        let out_w = plan.out_w as usize;
        let out_h = plan.out_h as usize;
        let chroma_w = self.width.div_ceil(2);
        let out_chroma_w = out_w.div_ceil(2);
        let out_chroma_h = out_h.div_ceil(2);
        let y = resample_plane_8bit_region(
            &self.y,
            self.width,
            0,
            0,
            plan.crop_w,
            plan.crop_h,
            out_w,
            out_h,
        )?;
        let u = resample_plane_8bit_region(
            &self.u,
            chroma_w,
            0,
            0,
            plan.crop_w.div_ceil(2),
            plan.crop_h.div_ceil(2),
            out_chroma_w,
            out_chroma_h,
        )?;
        let v = resample_plane_8bit_region(
            &self.v,
            chroma_w,
            0,
            0,
            plan.crop_w.div_ceil(2),
            plan.crop_h.div_ceil(2),
            out_chroma_w,
            out_chroma_h,
        )?;
        Some(Self {
            width: out_w,
            height: out_h,
            y,
            u,
            v,
            range: self.range,
            content: self.content,
        })
    }

    /// Uniform frame used by tests.
    #[cfg(test)]
    fn solid(width: usize, height: usize, value: u8) -> Self {
        let chroma = width.div_ceil(2) * height.div_ceil(2);
        Self {
            width,
            height,
            y: vec![value; width * height],
            u: vec![value; chroma],
            v: vec![value; chroma],
            range: ColorRange::Full,
            content: (width as u32, height as u32),
        }
    }
}

/// Luma statistics of one frame: `(minimum, maximum, mean)`.
///
/// The iPhone UI contains true black and white regions, so a frame whose luma
/// stays in `16..=235` carries limited-range samples while one that reaches
/// `0`/`255` carries full-range samples.
pub fn luma_range(frame: &I420Frame) -> (u8, u8, f32) {
    if frame.y.is_empty() {
        return (0, 0, 0.0);
    }
    let mut min = u8::MAX;
    let mut max = u8::MIN;
    let mut sum = 0u64;
    for &sample in &frame.y {
        min = min.min(sample);
        max = max.max(sample);
        sum += u64::from(sample);
    }
    let mean = sum as f32 / frame.y.len() as f32;
    (min, max, mean)
}

/// Crop rectangle and scaled output size for one decoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EncodeGeometry {
    crop_w: usize,
    crop_h: usize,
    out_w: u32,
    out_h: u32,
}

/// Plans how decoded content maps to the encoder: crops to the advertised
/// content rectangle when the picture is padded, scales into the advertised
/// aspect when it mismatches, and caps the width at [`MAX_ENCODE_WIDTH`].
fn plan_encode_geometry(
    content: (u32, u32),
    advertised: Option<(u32, u32)>,
) -> Option<EncodeGeometry> {
    let (mut crop_w, mut crop_h) = (content.0 as usize, content.1 as usize);
    if crop_w == 0 || crop_h == 0 {
        return None;
    }
    let mut target_aspect = None;
    if let Some((advertised_w, advertised_h)) = advertised {
        match classify_geometry((advertised_w, advertised_h), (crop_w as u32, crop_h as u32)) {
            GeometryMatch::Exact => {}
            GeometryMatch::Padded => {
                crop_w = crop_w.min(advertised_w as usize);
                crop_h = crop_h.min(advertised_h as usize);
            }
            GeometryMatch::Mismatched => target_aspect = Some((advertised_w, advertised_h)),
        }
    }
    let (out_w, out_h) = match target_aspect {
        Some(aspect) => scale_plan(aspect.0, aspect.1, MAX_ENCODE_WIDTH),
        None => scale_plan(crop_w as u32, crop_h as u32, MAX_ENCODE_WIDTH),
    };
    if out_w == 0 || out_h == 0 {
        return None;
    }
    Some(EncodeGeometry {
        crop_w,
        crop_h,
        out_w,
        out_h,
    })
}

/// Box-filters one plane region down to `out_w`×`out_h` and narrows it to
/// 8 bits per sample.
#[allow(clippy::too_many_arguments)]
fn resample_plane(
    plane: &rusty_h265::Plane,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    out_w: usize,
    out_h: usize,
    bit_depth: u8,
) -> Option<Vec<u8>> {
    if plane.width == 0 || plane.height == 0 || crop_w == 0 || crop_h == 0 {
        return None;
    }
    let shift = bit_depth.saturating_sub(8);
    let mut out = Vec::with_capacity(out_w * out_h);
    for oy in 0..out_h {
        let y0 = (crop_y + oy * crop_h / out_h).min(plane.height - 1);
        let y1 = (crop_y + (oy + 1) * crop_h / out_h).clamp(y0 + 1, plane.height);
        for ox in 0..out_w {
            let x0 = (crop_x + ox * crop_w / out_w).min(plane.width - 1);
            let x1 = (crop_x + (ox + 1) * crop_w / out_w).clamp(x0 + 1, plane.width);
            let mut sum = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    sum += u64::from(plane.get(sx, sy));
                    count += 1;
                }
            }
            let average = (sum / count.max(1)) as u32;
            // Round to nearest when narrowing the bit depth.
            let rounded = (average + (1u32 << shift) / 2) >> shift;
            out.push(rounded.min(255) as u8);
        }
    }
    Some(out)
}

/// Box-filters one 8-bit plane down to `out_w`×`out_h`.
fn resample_plane_8bit(
    plane: &[u8],
    width: usize,
    height: usize,
    out_w: usize,
    out_h: usize,
) -> Vec<u8> {
    if width == out_w && height == out_h {
        return plane[..width * height].to_vec();
    }
    let mut out = Vec::with_capacity(out_w * out_h);
    for oy in 0..out_h {
        let y0 = (oy * height / out_h).min(height - 1);
        let y1 = ((oy + 1) * height / out_h).clamp(y0 + 1, height);
        for ox in 0..out_w {
            let x0 = (ox * width / out_w).min(width - 1);
            let x1 = ((ox + 1) * width / out_w).clamp(x0 + 1, width);
            let mut sum = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    sum += u64::from(plane[sy * width + sx]);
                    count += 1;
                }
            }
            out.push((sum / count.max(1)) as u8);
        }
    }
    out
}

/// Box-filters a cropped region of one strided 8-bit plane down to
/// `out_w`×`out_h`. Returns None when the region exceeds the plane.
#[allow(clippy::too_many_arguments)]
fn resample_plane_8bit_region(
    plane: &[u8],
    stride: usize,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    out_w: usize,
    out_h: usize,
) -> Option<Vec<u8>> {
    if stride == 0 || crop_w == 0 || crop_h == 0 || out_w == 0 || out_h == 0 {
        return None;
    }
    if crop_x + crop_w > stride || crop_y + crop_h > plane.len() / stride {
        return None;
    }
    let mut out = Vec::with_capacity(out_w * out_h);
    for oy in 0..out_h {
        let y0 = crop_y + oy * crop_h / out_h;
        let y1 = (crop_y + (oy + 1) * crop_h / out_h).max(y0 + 1);
        for ox in 0..out_w {
            let x0 = crop_x + ox * crop_w / out_w;
            let x1 = (crop_x + (ox + 1) * crop_w / out_w).max(x0 + 1);
            let mut sum = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    sum += u64::from(plane[sy * stride + sx]);
                    count += 1;
                }
            }
            out.push((sum / count.max(1)) as u8);
        }
    }
    Some(out)
}

impl YUVSource for I420Frame {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        let chroma = self.width.div_ceil(2);
        (self.width, chroma, chroma)
    }

    fn y(&self) -> &[u8] {
        &self.y
    }

    fn u(&self) -> &[u8] {
        &self.u
    }

    fn v(&self) -> &[u8] {
        &self.v
    }
}

/// OpenH264 encoder configured for the browser's H.264 Baseline contract.
pub struct IosVideoEncoder {
    encoder: Encoder,
    keyframe_requested: bool,
}

impl IosVideoEncoder {
    /// Builds the encoder or returns an actionable diagnostic.
    pub fn new(bitrate_bps: u32) -> Result<Self, String> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(TARGET_FPS as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .profile(Profile::Baseline)
            .intra_frame_period(IntraFramePeriod::from_num_frames(gop_frames(
                std::env::var(GOP_ENV).ok().as_deref(),
            )))
            // The input is full-range (0..=255) screen content: without this
            // VUI the browser assumes limited range and stretches 16..=235 to
            // 0..=255, washing the picture out. BT.709 matches the browser's
            // HD default when the source leaves the matrix unspecified.
            .vui(VuiConfig::bt709_full())
            // Frame skipping is what lets rate control hold the bitrate cap.
            .skip_frames(true)
            .adaptive_quantization(false)
            .background_detection(false);
        Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
            .map(|encoder| Self {
                encoder,
                keyframe_requested: false,
            })
            .map_err(|error| format!("failed to initialize the H.264 encoder: {error}"))
    }

    /// Forces an IDR on the next encoded frame.
    pub fn request_keyframe(&mut self) {
        self.keyframe_requested = true;
    }

    /// Retargets rate control without rebuilding the encoder. Returns false
    /// when the underlying OpenH264 call rejects the option.
    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> bool {
        // OpenH264's ENCODER_OPTION_BITRATE expects SBitrateInfo, not a bare
        // integer; SPATIAL_LAYER_ALL redistributes the target across layers.
        let mut info = openh264_sys2::SBitrateInfo {
            iLayer: openh264_sys2::SPATIAL_LAYER_ALL,
            iBitrate: bitrate_bps.min(i32::MAX as u32) as i32,
        };
        // SAFETY: the encoder is initialized, and the option expects a
        // pointer to an SBitrateInfo for the duration of the call.
        let result = unsafe {
            self.encoder.raw_api().set_option(
                openh264_sys2::ENCODER_OPTION_BITRATE,
                (&mut info as *mut openh264_sys2::SBitrateInfo).cast::<std::os::raw::c_void>(),
            )
        };
        result == 0
    }

    /// Reconfigures the encoder after the picture size changed.
    ///
    /// OpenH264 derives the coded size from each input frame and
    /// reinitializes its rate control when it changes; the explicit step is
    /// forcing the next frame to be an IDR so the viewer can restart at the
    /// new size.
    pub fn reconfigure(&mut self) {
        self.request_keyframe();
    }

    /// Encodes one frame into Annex-B-stripped H.264 NAL units.
    pub fn encode(&mut self, frame: &I420Frame, pts_us: u64) -> Result<Vec<VideoNal>, String> {
        if self.keyframe_requested {
            self.encoder.force_intra_frame();
            self.keyframe_requested = false;
        }
        let timestamp = openh264::Timestamp::from_millis(pts_us / 1_000);
        let bitstream = self
            .encoder
            .encode_at(frame, timestamp)
            .map_err(|error| format!("H.264 encode failed: {error}"))?;
        let mut out = Vec::new();
        for layer_index in 0..bitstream.num_layers() {
            let Some(layer) = bitstream.layer(layer_index) else {
                continue;
            };
            // Parameter sets (SPS/PPS/SEI) can arrive in a non-video layer of
            // the same frame, so every layer's NALs are forwarded.
            for nal_index in 0..layer.nal_count() {
                let Some(nal) = layer.nal_unit(nal_index) else {
                    continue;
                };
                let data = strip_start_code(nal);
                if data.is_empty() {
                    continue;
                }
                out.push(VideoNal {
                    data: data.to_vec(),
                    pts_us,
                    is_keyframe: is_h264_keyframe(data),
                });
            }
        }
        Ok(out)
    }
}

/// Counters for one running pipeline.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VideoStats {
    /// Pictures decoded from HEVC.
    pub decoded: u64,
    /// Pictures encoded to H.264.
    pub encoded: u64,
    /// Pictures decoded but skipped by the frame-rate pacing.
    pub skipped: u64,
    /// Access units or pictures the HEVC decoder rejected.
    pub decode_errors: u64,
    /// Pictures the H.264 encoder rejected.
    pub encode_errors: u64,
    /// Pictures dropped before encoding because they exceed
    /// [`MAX_ENCODE_HEIGHT`].
    pub encode_dropped: u64,
    /// Screen geometry changes adopted from rotated pictures.
    pub geometry_changes: u64,
}

/// One HEVC → H.264 normalization pipeline.
pub struct IosVideo {
    decoder: Box<dyn HevcDecoder>,
    /// Latest VPS/SPS/PPS seen, replayed when a fresh decoder takes over.
    parameter_sets: [Option<Vec<u8>>; 3],
    /// Drops access units until the next IRAP after a decoder switch.
    awaiting_irap: bool,
    encoder: IosVideoEncoder,
    start: Instant,
    last_encode: Option<Instant>,
    interval: Duration,
    /// `StreamInfo` geometry the viewer and HID coordinates use.
    advertised: Option<(u32, u32)>,
    /// Geometry change detected but not yet reported to the session task.
    pending_geometry: Option<(u32, u32)>,
    geometry_warned: bool,
    /// Frames still to log luma statistics for (see [`VIDEO_STATS_ENV`]).
    stats_log_remaining: usize,
    stats: VideoStats,
}

impl IosVideo {
    /// Builds the pipeline or returns an actionable diagnostic.
    pub fn new(bitrate_bps: u32) -> Result<Self, String> {
        Ok(Self::with_decoder_and_encoder(
            select_decoder(0, 0),
            IosVideoEncoder::new(bitrate_bps)?,
        ))
    }

    fn with_decoder_and_encoder(decoder: Box<dyn HevcDecoder>, encoder: IosVideoEncoder) -> Self {
        Self {
            decoder,
            parameter_sets: Default::default(),
            awaiting_irap: false,
            encoder,
            start: Instant::now(),
            last_encode: None,
            interval: frame_interval(TARGET_FPS),
            advertised: None,
            pending_geometry: None,
            geometry_warned: false,
            stats_log_remaining: video_stats_frames(std::env::var(VIDEO_STATS_ENV).ok().as_deref()),
            stats: VideoStats::default(),
        }
    }

    /// Pipeline with an injected decoder, for decoder-selection tests.
    #[cfg(test)]
    fn with_decoder(decoder: Box<dyn HevcDecoder>) -> Self {
        Self::with_decoder_and_encoder(
            decoder,
            IosVideoEncoder::new(DEFAULT_BITRATE_BPS).expect("encoder"),
        )
    }

    /// True while the VideoToolbox decoder is in use.
    pub fn using_hardware_decode(&self) -> bool {
        self.decoder.is_hardware()
    }

    /// Sets the `StreamInfo` geometry so decoded pictures can be reconciled
    /// with the coordinate space the viewer and HID input use.
    pub fn set_advertised_geometry(&mut self, width: u32, height: u32) {
        self.advertised = (width > 0 && height > 0).then_some((width, height));
    }

    /// Forces the encoder's next frame to be an IDR.
    pub fn request_keyframe(&mut self) {
        self.encoder.request_keyframe();
    }

    /// Changes the encode pacing target. Rate control is unchanged; lower FPS
    /// simply spends the same bitrate on fewer, better frames.
    pub fn set_target_fps(&mut self, fps: u16) {
        self.interval = frame_interval(u32::from(fps.clamp(1, 120)));
    }

    /// Retargets rate control at runtime. Returns false when the encoder
    /// rejects the option.
    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> bool {
        self.encoder.set_bitrate(bitrate_bps)
    }

    /// Takes the geometry change detected since the last call, if any.
    ///
    /// The session task re-advertises it with a fresh `StreamInfo` and
    /// updates the shared [`crate::h264::ScreenGeometry`].
    pub fn take_geometry_change(&mut self) -> Option<(u32, u32)> {
        self.pending_geometry.take()
    }

    /// Adopts a decoded picture's size when it differs from the advertised
    /// geometry in a way padding cannot explain (a rotation).
    ///
    /// Returns true when the geometry changed. The advertised rectangle is
    /// swapped when the picture is the old size padded in the other
    /// orientation, otherwise the picture's content size is used; both are
    /// clamped to a plausible screen.
    fn detect_geometry_change(&mut self, size: (u32, u32)) -> bool {
        // A one-pixel-wide picture is not a screen: keep the old geometry.
        if size.0 < MIN_SCREEN_DIMENSION || size.1 < MIN_SCREEN_DIMENSION {
            return false;
        }
        let Some(advertised) = self.advertised else {
            // The startup size query failed: the first decoded picture
            // defines the geometry instead of disabling rotation detection
            // for the whole session.
            self.adopt_geometry((
                size.0.min(MAX_SCREEN_DIMENSION),
                size.1.min(MAX_SCREEN_DIMENSION),
            ));
            return true;
        };
        if classify_geometry(advertised, size) != GeometryMatch::Mismatched {
            return false;
        }
        let swapped = (advertised.1, advertised.0);
        let next = if classify_geometry(swapped, size) == GeometryMatch::Mismatched {
            size
        } else {
            swapped
        };
        let next = (
            next.0.clamp(MIN_SCREEN_DIMENSION, MAX_SCREEN_DIMENSION),
            next.1.clamp(MIN_SCREEN_DIMENSION, MAX_SCREEN_DIMENSION),
        );
        if next == advertised {
            return false;
        }
        self.adopt_geometry(next);
        true
    }

    /// Adopts a new advertised geometry, reporting it to the session task and
    /// forcing an IDR the viewer can restart from.
    fn adopt_geometry(&mut self, next: (u32, u32)) {
        self.advertised = Some(next);
        self.pending_geometry = Some(next);
        self.stats.geometry_changes += 1;
        self.encoder.reconfigure();
        tracing::debug!(
            width = next.0,
            height = next.1,
            "iOS display geometry changed; reconfiguring the encoder"
        );
    }

    pub fn stats(&self) -> VideoStats {
        self.stats
    }

    /// Feeds one Annex-B HEVC access unit and returns the H.264 NAL units
    /// that are ready. Decode errors are counted and never end the stream:
    /// a failed hardware decoder falls back to software at the next IRAP.
    pub fn push_hevc(&mut self, access_unit: &[u8], now: Instant) -> Vec<VideoNal> {
        if access_unit.is_empty() {
            return Vec::new();
        }
        self.remember_parameter_sets(access_unit);
        if self.awaiting_irap {
            if !hevc_au_is_irap(access_unit) {
                return Vec::new();
            }
            self.awaiting_irap = false;
            // The fresh decoder never saw the parameter sets of earlier
            // access units; replay the latest ones before the IRAP.
            if let Some(parameter_sets) = self.parameter_sets_annexb()
                && let Err(error) = self.decoder.decode(&parameter_sets)
            {
                self.stats.decode_errors += 1;
                tracing::debug!(%error, "HEVC parameter-set replay failed");
            }
        }
        match self.decoder.decode(access_unit) {
            Ok(frames) => self.process_frames(frames, now),
            Err(error) => {
                self.handle_decode_error(error);
                Vec::new()
            }
        }
    }

    /// Drains the decoder: call when the display stream ends.
    pub fn flush(&mut self, now: Instant) -> Vec<VideoNal> {
        match self.decoder.flush() {
            Ok(frames) => self.process_frames(frames, now),
            Err(error) => {
                self.handle_decode_error(error);
                Vec::new()
            }
        }
    }

    /// Counts one decode error and swaps a failing hardware decoder for the
    /// software one, resynchronizing at the next IRAP.
    fn handle_decode_error(&mut self, error: DecodeError) {
        self.stats.decode_errors += 1;
        if self.decoder.is_hardware() {
            tracing::warn!(%error, "hardware HEVC decode failed; falling back to software");
            self.decoder = Box::new(SoftwareHevcDecoder::new());
            self.awaiting_irap = true;
        } else {
            tracing::debug!(%error, "HEVC decode error");
        }
    }

    /// Records the latest VPS/SPS/PPS so a decoder switch can replay them.
    fn remember_parameter_sets(&mut self, access_unit: &[u8]) {
        for unit in split_annexb_units(access_unit) {
            let index = match hevc_nal_type(&unit) {
                Some(32) => 0,
                Some(33) => 1,
                Some(34) => 2,
                _ => continue,
            };
            if self.parameter_sets[index].as_deref() != Some(unit.as_slice()) {
                self.parameter_sets[index] = Some(unit);
            }
        }
    }

    /// Latest parameter sets as an Annex-B access unit, VPS/SPS/PPS in order.
    fn parameter_sets_annexb(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for parameter_set in self.parameter_sets.iter().flatten() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(parameter_set);
        }
        (!out.is_empty()).then_some(out)
    }

    /// Counts and encodes every decoded frame.
    fn process_frames(&mut self, frames: Vec<I420Frame>, now: Instant) -> Vec<VideoNal> {
        let mut out = Vec::new();
        for frame in frames {
            self.stats.decoded += 1;
            if !self.geometry_warned {
                self.geometry_warned = true;
                let picture = frame.content_size();
                if let Some(advertised) = self.advertised {
                    match classify_geometry(advertised, picture) {
                        GeometryMatch::Exact => {}
                        GeometryMatch::Padded => tracing::warn!(
                            advertised = ?advertised,
                            picture = ?picture,
                            "iOS display geometry is padded past StreamInfo; cropping to the advertised size"
                        ),
                        GeometryMatch::Mismatched => tracing::warn!(
                            advertised = ?advertised,
                            picture = ?picture,
                            "iOS display geometry differs from StreamInfo; scaling into the advertised aspect"
                        ),
                    }
                }
            }
            out.extend(self.process_frame(frame, now));
        }
        out
    }

    /// Encodes one decoded frame when pacing allows, updating the pipeline
    /// counters. Frames above [`MAX_ENCODE_HEIGHT`] are counted as encode
    /// drops (they can never be encoded) instead of failing silently.
    fn process_frame(&mut self, frame: I420Frame, now: Instant) -> Vec<VideoNal> {
        let rotated = self.detect_geometry_change(frame.content_size());
        // The rotated frame is encoded even when pacing would skip it: the
        // viewer cannot decode anything at the new size before its IDR.
        if !rotated && !should_encode(self.last_encode, now, self.interval) {
            self.stats.skipped += 1;
            return Vec::new();
        }
        let Some(plan) = plan_encode_geometry(frame.content_size(), self.advertised) else {
            return Vec::new();
        };
        if plan.out_h > MAX_ENCODE_HEIGHT {
            self.stats.encode_dropped += 1;
            tracing::debug!(
                width = plan.out_w,
                height = plan.out_h,
                max_height = MAX_ENCODE_HEIGHT,
                "dropping iOS picture above the encoder height limit"
            );
            return Vec::new();
        }
        let Some(i420) = frame.resample_to(plan) else {
            return Vec::new();
        };
        // Log the decoded range before normalizing so the diagnostic reports
        // what the decoder produced, not the expanded samples.
        self.log_luma_stats(&i420);
        // The encoder declares full range in its VUI; expand video-range
        // decodes once so the declared range matches the samples.
        let i420 = i420.into_full_range();
        let pts_us = now
            .saturating_duration_since(self.start)
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;
        match self.encoder.encode(&i420, pts_us) {
            Ok(nals) => {
                self.stats.encoded += 1;
                self.last_encode = Some(now);
                nals
            }
            Err(error) => {
                self.stats.encode_errors += 1;
                tracing::debug!(%error, "H.264 encode failed");
                Vec::new()
            }
        }
    }

    /// Logs the luma range of the first frames when [`VIDEO_STATS_ENV`] is
    /// enabled: `min ≈ 16 / max ≈ 235` means limited-range samples,
    /// `min ≈ 0 / max ≈ 255` means full-range samples.
    fn log_luma_stats(&mut self, frame: &I420Frame) {
        if self.stats_log_remaining == 0 {
            return;
        }
        self.stats_log_remaining -= 1;
        let (min, max, mean) = luma_range(frame);
        tracing::debug!(
            min,
            max,
            mean,
            range = ?frame.range(),
            width = frame.width,
            height = frame.height,
            "iOS frame luma range"
        );
    }

    /// Pipeline entry for one software-decoded picture (tests exercise
    /// rotation and pacing through it without a live decoder).
    #[cfg(test)]
    fn process_picture(&mut self, picture: &rusty_h265::Picture, now: Instant) -> Vec<VideoNal> {
        match I420Frame::from_picture_raw(picture, ColorRange::Full) {
            Some(frame) => self.process_frame(frame, now),
            None => Vec::new(),
        }
    }
}

/// Forwards split HEVC access units untouched instead of transcoding.
///
/// The display receiver already splits the stream at AUD boundaries, so each
/// unit is a complete Annex-B access unit with start codes and in-band
/// VPS/SPS/PPS. `pts_us` is derived from the capture (arrival) instants
/// relative to the stream start, like the transcode path.
#[derive(Debug)]
pub struct HevcPassthrough {
    start: Instant,
    advertised: (u32, u32),
    geometry_change: Option<(u32, u32)>,
}

impl HevcPassthrough {
    pub fn new(start: Instant) -> Self {
        Self {
            start,
            advertised: (0, 0),
            geometry_change: None,
        }
    }

    pub fn set_advertised_geometry(&mut self, width: u32, height: u32) {
        self.advertised = (width, height);
    }

    pub fn take_geometry_change(&mut self) -> Option<(u32, u32)> {
        self.geometry_change.take()
    }

    fn observe_geometry(&mut self, access_unit: &[u8]) {
        let Some((width, height)) = split_annexb_units(access_unit)
            .into_iter()
            .find_map(|nal| hevc_sps_dimensions(&nal))
        else {
            return;
        };
        if self.advertised.0 == 0 || self.advertised.1 == 0 {
            self.advertised = (width, height);
            self.geometry_change = Some((width, height));
            return;
        }
        if classify_geometry(self.advertised, (width, height)) == GeometryMatch::Mismatched {
            let swapped = (self.advertised.1, self.advertised.0);
            let next = if classify_geometry(swapped, (width, height)) != GeometryMatch::Mismatched {
                swapped
            } else {
                (width, height)
            };
            self.advertised = next;
            self.geometry_change = Some(next);
        }
    }

    /// Wraps one access unit as an HEVC `VideoNal`; empty units produce
    /// nothing. `is_keyframe` marks IRAP units, the points a viewer can
    /// (re)start decoding at.
    pub fn push(&mut self, access_unit: &[u8], now: Instant) -> Option<VideoNal> {
        if access_unit.is_empty() {
            return None;
        }
        self.observe_geometry(access_unit);
        let pts_us = now
            .saturating_duration_since(self.start)
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;
        Some(VideoNal {
            data: access_unit.to_vec(),
            pts_us,
            is_keyframe: hevc_au_is_irap(access_unit),
        })
    }
}

/// One session's outbound video path: the H.264 transcode by default, or the
/// opt-in HEVC passthrough selected by [`PASSTHROUGH_ENV`].
pub enum VideoPipeline {
    /// Decode HEVC and re-encode H.264 for the browser contract. Boxed: the
    /// pipeline owns a decoder and an encoder and dwarfs the passthrough.
    Transcode(Box<IosVideo>),
    /// Forward the original HEVC access units to a capable viewer.
    Passthrough(HevcPassthrough),
}

impl VideoPipeline {
    /// Builds the pipeline selected by the environment.
    pub fn new(bitrate_bps: u32) -> Result<Self, String> {
        let passthrough = hevc_passthrough_enabled();
        if passthrough {
            tracing::info!(
                env = PASSTHROUGH_ENV,
                "iOS HEVC passthrough enabled; skipping software decode and H.264 encode"
            );
        }
        Self::with_passthrough(passthrough, bitrate_bps, Instant::now())
    }

    /// Testable core of [`Self::new`]: `passthrough` picks the path, and the
    /// transcode is only constructed (encoder included) when it is used.
    fn with_passthrough(
        passthrough: bool,
        bitrate_bps: u32,
        start: Instant,
    ) -> Result<Self, String> {
        if passthrough {
            Ok(Self::Passthrough(HevcPassthrough::new(start)))
        } else {
            Ok(Self::Transcode(Box::new(IosVideo::new(bitrate_bps)?)))
        }
    }

    /// Feeds one Annex-B HEVC access unit: transcoded NALs by default, the
    /// unchanged access unit in passthrough.
    pub fn push_hevc(&mut self, access_unit: &[u8], now: Instant) -> Vec<VideoNal> {
        match self {
            Self::Transcode(pipeline) => pipeline.push_hevc(access_unit, now),
            Self::Passthrough(passthrough) => {
                passthrough.push(access_unit, now).into_iter().collect()
            }
        }
    }

    /// Drains buffered pictures: call when the display stream ends.
    pub fn flush(&mut self, now: Instant) -> Vec<VideoNal> {
        match self {
            Self::Transcode(pipeline) => pipeline.flush(now),
            // Nothing is buffered: every unit was forwarded on arrival.
            Self::Passthrough(_) => Vec::new(),
        }
    }

    /// Forces a keyframe where the pipeline can produce one. Passthrough
    /// cannot re-encode, so the caller must ask the device for an IRAP.
    pub fn request_keyframe(&mut self) {
        if let Self::Transcode(pipeline) = self {
            pipeline.request_keyframe();
        }
    }

    /// Applies an ABR FPS target where the pipeline controls pacing.
    /// Passthrough forwards the device's frames unchanged and cannot.
    pub fn set_target_fps(&mut self, fps: u16) {
        if let Self::Transcode(pipeline) = self {
            pipeline.set_target_fps(fps);
        }
    }

    /// Applies an ABR bitrate target where the encoder supports it.
    /// Returns false in passthrough or when the encoder rejects the option.
    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> bool {
        match self {
            Self::Transcode(pipeline) => pipeline.set_bitrate(bitrate_bps),
            Self::Passthrough(_) => false,
        }
    }

    /// True when the original HEVC access units are forwarded.
    pub fn is_passthrough(&self) -> bool {
        matches!(self, Self::Passthrough(_))
    }

    /// Codec to advertise in `StreamInfo` for this pipeline.
    pub fn codec(&self) -> Option<String> {
        stream_codec(self.is_passthrough())
    }

    /// Sets the geometry decoded or passthrough pictures are reconciled against.
    pub fn set_advertised_geometry(&mut self, width: u32, height: u32) {
        match self {
            Self::Transcode(pipeline) => pipeline.set_advertised_geometry(width, height),
            Self::Passthrough(passthrough) => passthrough.set_advertised_geometry(width, height),
        }
    }

    /// Takes a geometry change detected from the stream (decoded picture or
    /// passthrough HEVC SPS).
    pub fn take_geometry_change(&mut self) -> Option<(u32, u32)> {
        match self {
            Self::Transcode(pipeline) => pipeline.take_geometry_change(),
            Self::Passthrough(passthrough) => passthrough.take_geometry_change(),
        }
    }

    pub fn stats(&self) -> VideoStats {
        match self {
            Self::Transcode(pipeline) => pipeline.stats(),
            Self::Passthrough(_) => VideoStats::default(),
        }
    }

    /// True while the VideoToolbox decoder is in use (never in passthrough).
    pub fn using_hardware_decode(&self) -> bool {
        match self {
            Self::Transcode(pipeline) => pipeline.using_hardware_decode(),
            Self::Passthrough(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use device_farm_protocol::frame::VideoNal;
    use rusty_h265::{Picture, Plane};

    use super::*;

    /// Concatenates NAL units with 4-byte Annex-B start codes.
    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }

    fn video_nal(header: u8, keyframe: bool, pts: u64) -> VideoNal {
        VideoNal {
            data: vec![header, 0x00],
            pts_us: pts,
            is_keyframe: keyframe,
        }
    }

    // -----------------------------------------------------------------------
    // Annex-B extraction and keyframe detection
    // -----------------------------------------------------------------------

    #[test]
    fn strips_three_and_four_byte_start_codes() {
        assert_eq!(strip_start_code(&[0, 0, 0, 1, 0x67, 0x42]), &[0x67, 0x42]);
        assert_eq!(strip_start_code(&[0, 0, 1, 0x68, 0xCE]), &[0x68, 0xCE]);
        assert_eq!(strip_start_code(&[0x65, 0x88]), &[0x65, 0x88]);
        assert_eq!(strip_start_code(&[]), &[] as &[u8]);
    }

    #[test]
    fn splits_annexb_into_nal_units_including_the_last() {
        let stream = annexb(&[&[0x67, 0x42], &[0x68, 0xCE], &[0x65, 0x88], &[0x41, 0x01]]);
        assert_eq!(
            split_annexb_units(&stream),
            vec![
                vec![0x67, 0x42],
                vec![0x68, 0xCE],
                vec![0x65, 0x88],
                vec![0x41, 0x01],
            ]
        );
        assert!(split_annexb_units(&[]).is_empty());
        assert!(split_annexb_units(&[0, 0]).is_empty());
    }

    #[test]
    fn detects_h264_keyframes_by_nal_type() {
        assert_eq!(h264_nal_type(&[0x65, 0x88]), Some(5));
        assert_eq!(h264_nal_type(&[0x41, 0x01]), Some(1));
        assert_eq!(h264_nal_type(&[]), None);
        assert!(is_h264_keyframe(&[0x65, 0x88]));
        assert!(!is_h264_keyframe(&[0x41, 0x01]));
        assert!(!is_h264_keyframe(&[0x67, 0x42]));
    }

    #[test]
    fn splits_hevc_access_units_at_aud_boundaries() {
        let aud = [0x46u8, 0x01, 0x50];
        let first = [0x02u8, 0x01, 0xAA];
        let second = [0x02u8, 0x01, 0xBB];
        let mut splitter = AccessUnitSplitter::new();
        assert!(splitter.feed(&annexb(&[&first])).is_empty());
        assert_eq!(
            splitter.feed(&annexb(&[&aud, &second])),
            vec![annexb(&[&first])]
        );
        assert_eq!(
            splitter.feed(&annexb(&[&aud, &second])),
            vec![annexb(&[&aud, &second])]
        );
    }

    #[test]
    fn access_unit_splitter_handles_start_codes_across_feeds() {
        let aud = [0x46u8, 0x01, 0x50];
        let mut splitter = AccessUnitSplitter::new();
        let stream = annexb(&[&[0x02, 0x01, 0xAA], &aud, &[0x02, 0x01, 0xBB]]);
        let mut out = Vec::new();
        for byte in stream {
            out.extend(splitter.feed(&[byte]));
        }
        assert_eq!(out, vec![annexb(&[&[0x02, 0x01, 0xAA]])]);
    }

    #[test]
    fn access_unit_splitter_caps_the_pending_buffer() {
        let mut splitter = AccessUnitSplitter::new();
        let mut oversized = vec![0, 0, 0, 1, 0x02];
        oversized.resize(MAX_PENDING_BYTES + 1, 0xAA);
        assert!(splitter.feed(&oversized).is_empty());
        assert!(splitter.take_overflow());
        assert_eq!(splitter.pending_len(), 0);
        assert!(!splitter.take_overflow());

        // The stream resumes cleanly on the next complete unit.
        let aud = [0x46u8, 0x01, 0x50];
        let unit = annexb(&[&aud, &[0x02, 0x01, 0xAA]]);
        assert!(splitter.feed(&unit).is_empty());
        assert_eq!(splitter.feed(&annexb(&[&aud])), vec![unit]);
    }

    #[test]
    fn detects_irap_access_units() {
        let idr = [0x26u8, 0x01, 0xAA]; // type 19: IDR_W_RADL
        let cra = [0x2Au8, 0x01, 0xAA]; // type 21: CRA
        let trail = [0x02u8, 0x01, 0xAA]; // type 1: TRAIL_R
        let vps = [0x40u8, 0x01, 0x0C]; // type 32
        assert!(hevc_au_is_irap(&annexb(&[&vps, &idr])));
        assert!(hevc_au_is_irap(&annexb(&[&cra])));
        assert!(!hevc_au_is_irap(&annexb(&[&vps, &trail])));
        assert!(!hevc_au_is_irap(&annexb(&[&vps])));
        assert!(!hevc_au_is_irap(&[]));
    }

    // -----------------------------------------------------------------------
    // Bounded queues and drop-to-keyframe
    // -----------------------------------------------------------------------

    #[test]
    fn irap_dropper_drops_deltas_until_the_next_irap() {
        let mut dropper = IrapDropper::default();
        assert!(dropper.admit(false));
        dropper.congest();
        assert!(!dropper.admit(false));
        assert!(!dropper.admit(false));
        assert_eq!(dropper.dropped(), 2);
        assert!(dropper.awaiting_irap());
        assert!(dropper.admit(true));
        assert!(!dropper.awaiting_irap());
        assert_eq!(dropper.dropped(), 2);
        assert!(dropper.admit(false));
    }

    #[test]
    fn video_queue_is_bounded_and_drops_to_the_next_keyframe() {
        let mut queue = VideoQueue::new(2);
        assert!(queue.push(video_nal(0x41, false, 1)));
        assert!(queue.push(video_nal(0x41, false, 2)));
        assert_eq!(queue.len(), 2);

        // Overflow drops the queued deltas and the incoming one.
        assert!(!queue.push(video_nal(0x41, false, 3)));
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.dropped(), 3);
        assert!(queue.needs_keyframe());

        // Deltas stay dropped until the next keyframe.
        assert!(!queue.push(video_nal(0x41, false, 4)));
        assert_eq!(queue.dropped(), 4);
        assert!(queue.pop().is_none());

        // The keyframe reopens the queue.
        assert!(queue.push(video_nal(0x65, true, 5)));
        assert!(!queue.needs_keyframe());
        assert_eq!(queue.pop().map(|nal| nal.pts_us), Some(5));
    }

    #[test]
    fn video_queue_keeps_a_keyframe_arriving_on_overflow() {
        let mut queue = VideoQueue::new(1);
        assert!(queue.push(video_nal(0x41, false, 1)));
        assert!(queue.push(video_nal(0x65, true, 2)));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.pop().map(|nal| nal.pts_us), Some(2));
        assert_eq!(queue.dropped(), 1);
        assert!(!queue.needs_keyframe());
    }

    #[test]
    fn video_queue_clear_drops_queued_units() {
        let mut queue = VideoQueue::new(4);
        assert!(queue.push(video_nal(0x41, false, 1)));
        assert!(queue.push(video_nal(0x65, true, 2)));
        queue.clear();
        assert!(queue.is_empty());
        // The queue keeps accepting units after the clear.
        assert!(queue.push(video_nal(0x41, false, 3)));
        assert_eq!(queue.pop().map(|nal| nal.pts_us), Some(3));
    }

    #[test]
    fn video_queue_keeps_parameter_sets_while_dropping() {
        let mut queue = VideoQueue::new(4);
        for pts in 1..=4 {
            assert!(queue.push(video_nal(0x41, false, pts)));
        }
        // Overflow starts the drop window.
        assert!(!queue.push(video_nal(0x41, false, 5)));
        assert!(queue.needs_keyframe());

        // Parameter sets are kept (latest wins) so the next IDR decodes.
        assert!(queue.push(video_nal(0x67, false, 6)));
        assert!(queue.push(video_nal(0x68, false, 7)));
        assert!(queue.push(video_nal(0x67, false, 8)));
        assert!(!queue.push(video_nal(0x41, false, 9)));
        assert!(queue.push(video_nal(0x65, true, 10)));

        let drained: Vec<u64> = std::iter::from_fn(|| queue.pop())
            .map(|nal| nal.pts_us)
            .collect();
        assert_eq!(drained, vec![7, 8, 10]);
        assert!(!queue.needs_keyframe());
    }

    // -----------------------------------------------------------------------
    // Pacing
    // -----------------------------------------------------------------------

    #[test]
    fn paces_encoded_frames_to_the_target_fps() {
        let base = Instant::now();
        let interval = frame_interval(TARGET_FPS);
        assert_eq!(interval, Duration::from_micros(33_333));
        assert!(should_encode(None, base, interval));
        assert!(!should_encode(Some(base), base + interval / 2, interval));
        assert!(should_encode(Some(base), base + interval, interval));
        // A zero interval (unknown fps) disables pacing.
        assert!(should_encode(Some(base), base, Duration::ZERO));
    }

    // -----------------------------------------------------------------------
    // YUV conversion and scaling
    // -----------------------------------------------------------------------

    fn plane(width: usize, height: usize, sample: impl Fn(usize, usize) -> u16) -> Plane {
        let mut plane = Plane::new(width, height);
        for y in 0..height {
            for x in 0..width {
                plane.set(x, y, sample(x, y));
            }
        }
        plane
    }

    fn picture(width: usize, height: usize, chroma_format: u8, depth: u8) -> Picture {
        let (chroma_w, chroma_h) = match chroma_format {
            0 => (0, 0),
            1 => (width.div_ceil(2), height.div_ceil(2)),
            2 => (width.div_ceil(2), height),
            _ => (width, height),
        };
        let peak = if depth >= 10 { 1 << (depth - 8) } else { 1 };
        Picture {
            planes: [
                plane(width, height, |x, y| ((x + y) as u16 & 0xFF) * peak),
                plane(chroma_w, chroma_h, |_, _| 100 * peak),
                plane(chroma_w, chroma_h, |_, _| 200 * peak),
            ],
            bit_depth_luma: depth,
            bit_depth_chroma: depth,
            chroma_format_idc: chroma_format,
            crop: (0, 0, width, height),
            poc: 0,
            motion16: Vec::new(),
            motion16_w: 0,
        }
    }

    #[test]
    fn converts_8bit_420_picture_to_i420() {
        let frame = I420Frame::from_picture(&picture(4, 4, 1, 8), None).expect("conversion");
        assert_eq!(frame.dimensions(), (4, 4));
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(frame.y[y * 4 + x], ((x + y) & 0xFF) as u8);
            }
        }
        assert!(frame.u.iter().all(|&v| v == 100));
        assert!(frame.v.iter().all(|&v| v == 200));
    }

    #[test]
    fn converts_10bit_picture_to_8bit() {
        let frame = I420Frame::from_picture(&picture(2, 2, 1, 10), None).expect("conversion");
        // Sample (1, 0) is 1 << 2 in 10-bit and comes back as 1 in 8-bit.
        assert_eq!(frame.y[1], 1);
        assert_eq!(frame.u[0], 100);
    }

    #[test]
    fn rejects_pictures_taller_than_the_encoder_limit() {
        // 2x4000 is scaled to 2x4000 (already narrow) and exceeds 3840.
        assert!(I420Frame::from_picture(&picture(2, 4000, 1, 8), None).is_none());
    }

    #[test]
    fn rounds_when_narrowing_bit_depth() {
        // 10-bit sample 2 is 0.5 in 8-bit: it rounds up to 1, not down to 0.
        let mut picture = picture(2, 2, 1, 10);
        for y in 0..2 {
            for x in 0..2 {
                picture.planes[0].set(x, y, 2);
            }
        }
        let frame = I420Frame::from_picture(&picture, None).expect("conversion");
        assert!(frame.y.iter().all(|&v| v == 1), "{:?}", frame.y);
    }

    #[test]
    fn mono_picture_gets_neutral_chroma() {
        let frame = I420Frame::from_picture(&picture(4, 4, 0, 8), None).expect("conversion");
        assert!(frame.u.iter().all(|&v| v == 128));
        assert!(frame.v.iter().all(|&v| v == 128));
    }

    #[test]
    fn luma_range_reports_min_max_and_mean() {
        let mut frame = I420Frame::solid(4, 2, 100);
        frame.y = vec![16, 16, 235, 235, 16, 128, 235, 200];
        let (min, max, mean) = luma_range(&frame);
        assert_eq!((min, max), (16, 235));
        assert!(
            (mean - (16.0 + 16.0 + 235.0 + 235.0 + 16.0 + 128.0 + 235.0 + 200.0) / 8.0).abs()
                < 1e-4
        );

        // Empty luma has no range to report.
        frame.y.clear();
        assert_eq!(luma_range(&frame), (0, 0, 0.0));
    }

    #[test]
    fn video_stats_are_logged_only_for_the_enable_value() {
        assert_eq!(video_stats_frames(Some("1")), VIDEO_STATS_FRAMES);
        assert_eq!(video_stats_frames(Some(" 1 ")), VIDEO_STATS_FRAMES);
        assert_eq!(video_stats_frames(Some("0")), 0);
        assert_eq!(video_stats_frames(None), 0);
    }

    #[test]
    fn expands_limited_range_samples_preserving_black_and_white() {
        assert_eq!(ColorRange::Limited.expand_luma(16), 0);
        assert_eq!(ColorRange::Limited.expand_luma(235), 255);
        // Out-of-range values clamp instead of wrapping.
        assert_eq!(ColorRange::Limited.expand_luma(0), 0);
        assert_eq!(ColorRange::Limited.expand_luma(255), 255);
        // Chroma expands around the 128 neutral point.
        assert_eq!(ColorRange::Limited.expand_chroma(128), 128);
        assert_eq!(ColorRange::Limited.expand_chroma(16), 0);
        assert_eq!(ColorRange::Limited.expand_chroma(240), 255);
    }

    #[test]
    fn full_range_samples_are_never_converted_twice() {
        for sample in [0u8, 16, 128, 200, 235, 255] {
            assert_eq!(ColorRange::Full.expand_luma(sample), sample);
            assert_eq!(ColorRange::Full.expand_chroma(sample), sample);
            // A sample already expanded is tagged full: converting again is
            // the identity.
            let once = ColorRange::Limited.expand_luma(sample);
            assert_eq!(ColorRange::Full.expand_luma(once), once);
        }
    }

    #[test]
    fn into_full_range_converts_limited_frames_only() {
        let limited = I420Frame::from_decoded_planes(
            2,
            2,
            vec![16, 235, 200, 128],
            vec![16],
            vec![240],
            ColorRange::Limited,
        )
        .expect("frame");
        let converted = limited.into_full_range();
        assert_eq!(converted.range(), ColorRange::Full);
        assert_eq!(converted.y, vec![0, 255, 214, 130]);
        assert_eq!(converted.u, vec![0]);
        assert_eq!(converted.v, vec![255]);

        let full = I420Frame::solid(2, 2, 200);
        let untouched = full.into_full_range();
        assert_eq!(untouched.range(), ColorRange::Full);
        assert!(untouched.y.iter().all(|&v| v == 200));
    }

    #[test]
    fn resampling_preserves_the_sample_range() {
        let limited = I420Frame::from_decoded_planes(
            4,
            4,
            vec![16; 16],
            vec![128; 4],
            vec![128; 4],
            ColorRange::Limited,
        )
        .expect("frame");
        let plan = EncodeGeometry {
            crop_w: 4,
            crop_h: 4,
            out_w: 2,
            out_h: 2,
        };
        let scaled = limited.resample_to(plan).expect("resample");
        assert_eq!(scaled.range(), ColorRange::Limited);
    }

    #[test]
    fn scale_plan_keeps_aspect_and_even_dimensions() {
        assert_eq!(scale_plan(64, 48, MAX_ENCODE_WIDTH), (64, 48));
        assert_eq!(scale_plan(1440, 1080, MAX_ENCODE_WIDTH), (720, 540));
        // Portrait phone stream keeps its aspect ratio.
        assert_eq!(scale_plan(1184, 2544, MAX_ENCODE_WIDTH), (720, 1546));
        // Odd sizes round down to even dimensions.
        assert_eq!(scale_plan(721, 403, MAX_ENCODE_WIDTH), (720, 402));
    }

    #[test]
    fn classifies_padded_and_mismatched_geometry() {
        // Measured on the device: 1170x2532 content in a 1184x2576 stream.
        assert_eq!(
            classify_geometry((1170, 2532), (1184, 2576)),
            GeometryMatch::Padded
        );
        assert_eq!(
            classify_geometry((1170, 2532), (1170, 2532)),
            GeometryMatch::Exact
        );
        // Unknown advertised size: nothing to reconcile.
        assert_eq!(
            classify_geometry((0, 0), (1184, 2576)),
            GeometryMatch::Exact
        );
        // A picture smaller than the advertised canvas or unrelated sizes.
        assert_eq!(
            classify_geometry((1184, 2576), (1170, 2532)),
            GeometryMatch::Mismatched
        );
        assert_eq!(
            classify_geometry((390, 844), (1184, 2576)),
            GeometryMatch::Mismatched
        );
    }

    #[test]
    fn scales_picture_down_to_the_encode_width() {
        let narrow = I420Frame::from_picture(&picture(8, 8, 1, 8), None).expect("conversion");
        assert_eq!(narrow.dimensions(), (8, 8));

        let mut wide = picture(64, 48, 1, 8);
        for y in 0..48 {
            for x in 0..64 {
                wide.planes[0].set(x, y, 77);
            }
        }
        let frame = I420Frame::from_picture(&wide, None).expect("conversion");
        assert_eq!(frame.dimensions(), (64, 48));
        assert!(frame.y.iter().all(|&v| v == 77));
    }

    #[test]
    fn crops_encoder_padding_to_the_advertised_geometry() {
        // 1184x2576 padded stream of a 1170x2532 UI: the encoded size follows
        // the advertised aspect (1558), not the padded one (1566).
        let frame = I420Frame::from_picture(&picture(1184, 2576, 1, 8), Some((1170, 2532)))
            .expect("conversion");
        assert_eq!(frame.dimensions(), (720, 1558));
    }

    #[test]
    fn mismatched_geometry_scales_into_the_advertised_aspect() {
        let frame = I420Frame::from_picture(&picture(200, 100, 1, 8), Some((100, 100)))
            .expect("conversion");
        assert_eq!(frame.dimensions(), (100, 100));
    }

    // -----------------------------------------------------------------------
    // OpenH264 encoder
    // -----------------------------------------------------------------------

    #[test]
    fn runtime_bitrate_update_is_accepted() {
        let mut encoder = IosVideoEncoder::new(DEFAULT_BITRATE_BPS).expect("encoder");
        encoder
            .encode(&I420Frame::solid(64, 48, 128), 0)
            .expect("encode");
        assert!(encoder.set_bitrate(2_000_000));
        assert!(encoder.set_bitrate(DEFAULT_BITRATE_BPS));
    }

    #[test]
    fn gop_override_parses_and_rejects_invalid_values() {
        assert_eq!(gop_frames(None), INTRA_PERIOD_FRAMES);
        assert_eq!(gop_frames(Some("30")), 30);
        assert_eq!(gop_frames(Some(" 120 ")), 120);
        assert_eq!(gop_frames(Some("0")), INTRA_PERIOD_FRAMES);
        assert_eq!(gop_frames(Some("601")), INTRA_PERIOD_FRAMES);
        assert_eq!(gop_frames(Some("nope")), INTRA_PERIOD_FRAMES);
    }

    #[test]
    fn fps_target_changes_pacing_interval_and_clamps() {
        let mut video = IosVideo::new(DEFAULT_BITRATE_BPS).expect("pipeline");
        video.set_target_fps(10);
        assert_eq!(video.interval, frame_interval(10));
        video.set_target_fps(0);
        assert_eq!(video.interval, frame_interval(1));
        video.set_target_fps(u16::MAX);
        assert_eq!(video.interval, frame_interval(120));
    }

    #[test]
    fn encoder_emits_parameter_sets_and_an_idr() {
        let mut encoder = IosVideoEncoder::new(DEFAULT_BITRATE_BPS).expect("encoder");
        let nals = encoder
            .encode(&I420Frame::solid(64, 48, 128), 0)
            .expect("encode");
        let types: Vec<u8> = nals
            .iter()
            .filter_map(|nal| h264_nal_type(&nal.data))
            .collect();
        assert!(types.contains(&7), "SPS in {types:?}");
        assert!(types.contains(&8), "PPS in {types:?}");
        assert!(nals.iter().any(|nal| nal.is_keyframe), "IDR in {types:?}");
        assert!(nals.iter().all(|nal| nal.pts_us == 0));
    }

    #[test]
    fn encoder_forced_keyframe_is_an_idr() {
        let mut encoder = IosVideoEncoder::new(DEFAULT_BITRATE_BPS).expect("encoder");
        let frame = I420Frame::solid(64, 48, 128);
        encoder.encode(&frame, 0).expect("encode");
        let nals = encoder.encode(&frame, 33_000).expect("encode");
        assert!(
            !nals.iter().any(|nal| nal.is_keyframe),
            "a static second frame should be a P frame"
        );
        encoder.request_keyframe();
        let nals = encoder.encode(&frame, 66_000).expect("encode");
        assert!(
            nals.iter().any(|nal| nal.is_keyframe),
            "forcing a keyframe must produce an IDR"
        );
    }

    /// MSB-first bit reader for the H.264 SPS the encoder emits.
    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl Bits<'_> {
        fn bit(&mut self) -> u8 {
            let byte = self.data[self.pos / 8];
            let bit = (byte >> (7 - (self.pos % 8))) & 1;
            self.pos += 1;
            bit
        }

        fn bits(&mut self, count: u32) -> u32 {
            (0..count).fold(0, |value, _| (value << 1) | u32::from(self.bit()))
        }

        fn ue(&mut self) -> u32 {
            let mut zeros = 0;
            while self.bit() == 0 {
                zeros += 1;
            }
            (1 << zeros) - 1 + self.bits(zeros)
        }

        fn se(&mut self) -> i32 {
            let value = self.ue();
            if value % 2 == 1 {
                value.div_ceil(2) as i32
            } else {
                -(value as i32) / 2
            }
        }
    }

    /// Colour VUI fields of a Baseline-profile H.264 SPS NAL:
    /// `(signal_type_present, full_range, primaries, transfer, matrix)`.
    fn sps_vui(nal: &[u8]) -> (bool, bool, u8, u8, u8) {
        assert_eq!(h264_nal_type(nal), Some(7), "expected an SPS");
        // Unescape emulation prevention bytes after the NAL header.
        let mut rbsp = Vec::new();
        let mut zeros = 0;
        for &byte in &nal[1..] {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            rbsp.push(byte);
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        let mut r = Bits {
            data: &rbsp,
            pos: 0,
        };
        assert_eq!(r.bits(8), 66, "baseline profile");
        r.bits(8); // constraint flags
        r.bits(8); // level
        r.ue(); // seq_parameter_set_id
        r.ue(); // log2_max_frame_num_minus4
        match r.ue() {
            0 => {
                r.ue(); // log2_max_pic_order_cnt_lsb_minus4
            }
            1 => {
                r.bit(); // delta_pic_order_always_zero_flag
                r.se(); // offset_for_non_ref_pic
                r.se(); // offset_for_top_to_bottom_field
                for _ in 0..r.ue() {
                    r.se(); // offset_for_ref_frame
                }
            }
            _ => {}
        }
        r.ue(); // max_num_ref_frames
        r.bit(); // gaps_in_frame_num_value_allowed_flag
        r.ue(); // pic_width_in_mbs_minus1
        r.ue(); // pic_height_in_map_units_minus1
        if r.bit() == 0 {
            r.bit(); // mb_adaptive_frame_field_flag
        }
        r.bit(); // direct_8x8_inference_flag
        if r.bit() == 1 {
            for _ in 0..4 {
                r.ue(); // frame crop offsets
            }
        }
        let present = r.bit() == 1;
        if !present {
            return (false, false, 0, 0, 0);
        }
        if r.bit() == 1 {
            let idc = r.bits(8);
            if idc == 255 {
                r.bits(16);
                r.bits(16);
            }
        }
        if r.bit() == 1 {
            r.bit(); // overscan_appropriate_flag
        }
        let signal_type = r.bit() == 1;
        if !signal_type {
            return (false, false, 0, 0, 0);
        }
        r.bits(3); // video_format
        let full = r.bit() == 1;
        let described = r.bit() == 1;
        if !described {
            return (true, full, 0, 0, 0);
        }
        (
            true,
            full,
            r.bits(8) as u8,
            r.bits(8) as u8,
            r.bits(8) as u8,
        )
    }

    #[test]
    fn encoder_signals_full_range_bt709_vui() {
        let mut encoder = IosVideoEncoder::new(DEFAULT_BITRATE_BPS).expect("encoder");
        let nals = encoder
            .encode(&I420Frame::solid(64, 48, 128), 0)
            .expect("encode");
        let sps = nals
            .iter()
            .find(|nal| h264_nal_type(&nal.data) == Some(7))
            .expect("SPS");
        let (present, full, primaries, transfer, matrix) = sps_vui(&sps.data);
        assert!(present, "video_signal_type must be signaled");
        assert!(full, "the encoder input is full range");
        assert_eq!((primaries, transfer, matrix), (1, 1, 1), "BT.709");
    }

    // -----------------------------------------------------------------------
    // Rotation
    // -----------------------------------------------------------------------

    #[test]
    fn rotated_picture_reports_geometry_change_and_forces_an_idr() {
        let mut pipeline = IosVideo::new(DEFAULT_BITRATE_BPS).expect("pipeline");
        pipeline.set_advertised_geometry(1170, 2532);
        let now = Instant::now();
        let nals = pipeline.process_picture(&picture(1184, 2576, 1, 8), now);
        assert!(!nals.is_empty(), "the first picture encodes");
        assert_eq!(pipeline.take_geometry_change(), None);

        let nals =
            pipeline.process_picture(&picture(2576, 1184, 1, 8), now + frame_interval(TARGET_FPS));
        assert_eq!(
            pipeline.take_geometry_change(),
            Some((2532, 1170)),
            "rotation swaps the advertised geometry"
        );
        assert!(
            nals.iter().any(|nal| nal.is_keyframe),
            "rotation must force an IDR: {:?}",
            nals.iter().map(|nal| nal.data.first()).collect::<Vec<_>>()
        );
        // The forced IDR re-emits the SPS: the VUI must still declare the
        // full-range BT.709 contract after the encoder reconfiguration.
        let sps = nals
            .iter()
            .find(|nal| h264_nal_type(&nal.data) == Some(7))
            .expect("the post-rotation IDR carries an SPS");
        let (present, full, primaries, transfer, matrix) = sps_vui(&sps.data);
        assert!(present, "video_signal_type must stay signaled");
        assert!(full, "the encoder input is full range");
        assert_eq!((primaries, transfer, matrix), (1, 1, 1), "BT.709");
        assert_eq!(pipeline.stats().geometry_changes, 1);
        // The change is reported exactly once.
        assert_eq!(pipeline.take_geometry_change(), None);
    }

    #[test]
    fn padding_alone_does_not_reconfigure_the_encoder() {
        let mut pipeline = IosVideo::new(DEFAULT_BITRATE_BPS).expect("pipeline");
        pipeline.set_advertised_geometry(1170, 2532);
        let nals = pipeline.process_picture(&picture(1184, 2576, 1, 8), Instant::now());
        assert!(!nals.is_empty());
        assert_eq!(pipeline.take_geometry_change(), None);
        assert_eq!(pipeline.stats().geometry_changes, 0);
    }

    #[test]
    fn geometry_change_is_clamped_to_plausible_sizes() {
        let mut pipeline = IosVideo::new(DEFAULT_BITRATE_BPS).expect("pipeline");
        pipeline.set_advertised_geometry(390, 844);
        // One-pixel-wide pictures are not a real screen: keep the old size.
        let mut tiny = picture(2, 16, 1, 8);
        tiny.crop = (0, 0, 1, 100_000);
        pipeline.process_picture(&tiny, Instant::now());
        assert_eq!(pipeline.take_geometry_change(), None);
        assert_eq!(pipeline.stats().geometry_changes, 0);

        // Oversized pictures are clamped, never adopted raw.
        let mut huge = picture(2, 16, 1, 8);
        huge.crop = (0, 0, 20_000, 20_000);
        pipeline.process_picture(&huge, Instant::now() + frame_interval(TARGET_FPS));
        assert_eq!(
            pipeline.take_geometry_change(),
            Some((
                crate::h264::MAX_SCREEN_DIMENSION,
                crate::h264::MAX_SCREEN_DIMENSION
            ))
        );
    }

    #[test]
    fn first_picture_defines_geometry_when_startup_size_is_unknown() {
        let mut pipeline = IosVideo::new(DEFAULT_BITRATE_BPS).expect("pipeline");
        // `screen_size()` failed at startup: nothing is advertised yet.
        pipeline.set_advertised_geometry(0, 0);
        let nals = pipeline.process_picture(&picture(48, 64, 1, 8), Instant::now());
        assert!(!nals.is_empty());
        assert_eq!(pipeline.take_geometry_change(), Some((48, 64)));
        // The next picture of the same size is not a change.
        pipeline.process_picture(
            &picture(48, 64, 1, 8),
            Instant::now() + frame_interval(TARGET_FPS),
        );
        assert_eq!(pipeline.take_geometry_change(), None);
    }

    // -----------------------------------------------------------------------
    // Pipeline robustness
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // HEVC decoder selection and hardware fallback
    // -----------------------------------------------------------------------

    /// One-frame HEVC access unit (x265 keyframe with parameter sets).
    const HEVC_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/rotation-portrait.hevc");

    /// Stand-in for a hardware decoder that rejects the stream.
    struct FailingHardwareDecoder;

    impl HevcDecoder for FailingHardwareDecoder {
        fn decode(&mut self, _nal: &[u8]) -> Result<Vec<I420Frame>, DecodeError> {
            Err(DecodeError::Decode("injected hardware failure".into()))
        }

        fn flush(&mut self) -> Result<Vec<I420Frame>, DecodeError> {
            Ok(Vec::new())
        }

        fn is_hardware(&self) -> bool {
            true
        }
    }

    /// One-frame HEVC access unit with limited-range VUI (x265, 48x64 4:2:0).
    const HEVC_LIMITED_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/limited-range.hevc");

    #[test]
    fn hevc_decoder_software_decodes_the_fixture() {
        let mut decoder = SoftwareHevcDecoder::new();
        let mut frames = decoder.decode(HEVC_FIXTURE).expect("decode");
        frames.extend(decoder.flush().expect("flush"));
        assert!(!frames.is_empty());
        assert_eq!(frames[0].content_size(), (48, 64));
    }

    #[test]
    fn hevc_decoder_tags_the_full_range_fixture() {
        let mut decoder = SoftwareHevcDecoder::new();
        let mut frames = decoder.decode(HEVC_FIXTURE).expect("decode");
        frames.extend(decoder.flush().expect("flush"));
        assert!(!frames.is_empty());
        assert_eq!(frames[0].range(), ColorRange::Full);
    }

    #[test]
    fn hevc_decoder_tags_limited_range_frames_and_expands_them() {
        let mut decoder = SoftwareHevcDecoder::new();
        let mut frames = decoder.decode(HEVC_LIMITED_FIXTURE).expect("decode");
        frames.extend(decoder.flush().expect("flush"));
        let frame = frames.into_iter().next().expect("frame");
        assert_eq!(frame.range(), ColorRange::Limited);
        let before_min = *frame.y.iter().min().expect("luma");
        let before_max = *frame.y.iter().max().expect("luma");
        let expanded = frame.into_full_range();
        assert_eq!(expanded.range(), ColorRange::Full);
        let after_min = *expanded.y.iter().min().expect("luma");
        let after_max = *expanded.y.iter().max().expect("luma");
        assert!(after_min < before_min, "{before_min} -> {after_min}");
        assert!(after_max > before_max, "{before_max} -> {after_max}");
    }

    #[test]
    fn sps_range_parser_handles_truncation_and_garbage_without_panicking() {
        let sps = split_annexb_units(HEVC_FIXTURE)
            .into_iter()
            .find(|unit| hevc_nal_type(unit) == Some(33))
            .expect("SPS in the fixture");
        assert_eq!(sps_color_range(&sps), Some(ColorRange::Full));
        // Every prefix, including ones that cut inside a syntax element.
        for end in 0..sps.len() {
            let _ = sps_color_range(&sps[..end]);
        }
        assert_eq!(sps_color_range(&[]), None);
        assert_eq!(sps_color_range(&[0x42]), None);
        assert_eq!(sps_color_range(&[0x42, 0x01]), None);
        assert_eq!(sps_color_range(&[0x42, 0x01, 0xFF, 0xFF, 0xFF]), None);
        // A slice NAL is not an SPS.
        assert_eq!(sps_color_range(&[0x26, 0x01, 0xAA]), None);
    }

    /// Bit writer for synthetic SPS payloads.
    #[derive(Default)]
    struct BitWriter {
        bits: Vec<bool>,
    }

    impl BitWriter {
        fn bit(&mut self, value: bool) {
            self.bits.push(value);
        }

        fn bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.bit((value >> shift) & 1 == 1);
            }
        }

        fn ue(&mut self, value: u32) {
            let code = value + 1;
            let len = 32 - code.leading_zeros();
            for _ in 1..len {
                self.bit(false);
            }
            self.bits(code, len);
        }

        /// Appends the RBSP trailing bits and escapes the payload as a NAL.
        fn finish_nal(&self) -> Vec<u8> {
            let mut bits = self.bits.clone();
            bits.push(true);
            while !bits.len().is_multiple_of(8) {
                bits.push(false);
            }
            let mut rbsp = vec![0u8; bits.len() / 8];
            for (index, &bit) in bits.iter().enumerate() {
                if bit {
                    rbsp[index / 8] |= 0x80 >> (index % 8);
                }
            }
            let mut nal = vec![0x42, 0x01];
            let mut zeros = 0;
            for byte in rbsp {
                if zeros >= 2 && byte <= 3 {
                    nal.push(3);
                    // The prevention byte breaks the zero run.
                    zeros = 0;
                }
                nal.push(byte);
                zeros = if byte == 0 { zeros + 1 } else { 0 };
            }
            nal
        }
    }

    /// SPS fields before the coding-block-size fields, for synthetic SPS
    /// tests (8-bit 4:2:0, 64x64, one sub-layer).
    fn sps_prefix() -> BitWriter {
        let mut w = BitWriter::default();
        w.bits(0, 4); // sps_video_parameter_set_id
        w.bits(0, 3); // max_sub_layers_minus1
        w.bit(true); // temporal_id_nesting_flag
        // profile_tier_level(1, 0)
        w.bits(0, 2);
        w.bit(false);
        w.bits(1, 5);
        w.bits(0, 32);
        w.bit(true);
        w.bit(true);
        w.bit(true);
        w.bit(true);
        w.bits(0, 32);
        w.bits(0, 12);
        w.bits(30, 8);
        w.ue(0); // sps_seq_parameter_set_id
        w.ue(1); // chroma_format_idc 4:2:0
        w.ue(64); // width
        w.ue(64); // height
        w.bit(false); // conformance_window_flag
        w.ue(0); // bit_depth_luma_minus8
        w.ue(0); // bit_depth_chroma_minus8
        w.ue(4); // log2_max_pic_order_cnt_lsb_minus4
        w.bit(true); // sub_layer_ordering_info_present
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w
    }

    #[test]
    fn sps_without_vui_defaults_to_full_range() {
        let mut w = sps_prefix();
        w.ue(0); // log2_min_luma_coding_block_size_minus3
        w.ue(1); // log2_diff_max_min_luma_coding_block_size
        w.ue(0); // log2_min_luma_transform_block_size_minus2
        w.ue(0); // log2_diff_max_min_luma_transform_block_size
        w.ue(0); // max_transform_hierarchy_depth_inter
        w.ue(0); // max_transform_hierarchy_depth_intra
        w.bit(false); // scaling_list_enabled_flag
        w.bit(true); // amp_enabled_flag
        w.bit(true); // sample_adaptive_offset_enabled_flag
        w.bit(false); // pcm_enabled_flag
        w.ue(0); // num_short_term_ref_pic_sets
        w.bit(false); // long_term_ref_pics_present_flag
        w.bit(false); // sps_temporal_mvp_enabled_flag
        w.bit(false); // strong_intra_smoothing_enabled_flag
        w.bit(false); // vui_parameters_present_flag
        assert_eq!(sps_color_range(&w.finish_nal()), Some(ColorRange::Full));
    }

    #[test]
    fn sps_range_parser_rejects_overflowing_exp_golomb_without_panicking() {
        // `ue()` can return up to 0xFFFFFFFE; adding the +3 bias must not
        // wrap (debug builds panic on overflow).
        let mut w = sps_prefix();
        w.ue(u32::MAX - 2); // log2_min_luma_coding_block_size_minus3
        assert_eq!(sps_color_range(&w.finish_nal()), None);
    }

    #[test]
    fn unescape_rbsp_keeps_data_after_a_stripped_emulation_byte() {
        // 00 00 03 03 is the escaped form of 00 00 03: the second 03 is data.
        assert_eq!(unescape_rbsp(&[0, 0, 3, 3]), vec![0, 0, 3]);
        // 00 00 03 01 is the escaped form of 00 00 01.
        assert_eq!(unescape_rbsp(&[0, 0, 3, 1]), vec![0, 0, 1]);
        // Two escapes in a row.
        assert_eq!(unescape_rbsp(&[0, 0, 3, 0, 0, 3]), vec![0, 0, 0, 0]);
        assert_eq!(unescape_rbsp(&[1, 2, 3]), vec![1, 2, 3]);
    }

    #[test]
    fn vui_range_defaults_to_full_only_without_a_vui() {
        assert_eq!(vui_color_range(false, None), ColorRange::Full);
        assert_eq!(vui_color_range(true, Some(true)), ColorRange::Full);
        assert_eq!(vui_color_range(true, Some(false)), ColorRange::Limited);
        // VUI present but no video_signal_type: the H.265 default is limited.
        assert_eq!(vui_color_range(true, None), ColorRange::Limited);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn hevc_decoder_hardware_decodes_the_fixture() {
        // Macs without HEVC hardware keep the software path; nothing to test.
        let Some(mut decoder) = HardwareHevcDecoder::new(48, 64) else {
            return;
        };
        assert!(decoder.is_hardware());
        let frames = decoder.decode(HEVC_FIXTURE).expect("decode");
        assert!(!frames.is_empty());
        assert_eq!(frames[0].content_size(), (48, 64));
        assert_eq!(frames[0].dimensions(), (48, 64));
    }

    #[test]
    fn hevc_decoder_selection_respects_the_software_override() {
        assert!(force_software_decode(Some("1")));
        assert!(!force_software_decode(None));
        assert!(!force_software_decode(Some("0")));

        let hardware = || Some(Box::new(FailingHardwareDecoder) as Box<dyn HevcDecoder>);
        assert!(!select_decoder_with(true, hardware()).is_hardware());
        assert!(!select_decoder_with(false, None).is_hardware());
        assert!(select_decoder_with(false, hardware()).is_hardware());
    }

    #[test]
    fn hevc_decoder_hardware_failure_falls_back_to_software() {
        let mut pipeline = IosVideo::with_decoder(Box::new(FailingHardwareDecoder));
        let now = Instant::now();
        assert!(pipeline.push_hevc(HEVC_FIXTURE, now).is_empty());
        assert!(!pipeline.using_hardware_decode());
        assert_eq!(pipeline.stats().decode_errors, 1);

        // The next IRAP resynchronizes the fresh software decoder.
        pipeline.push_hevc(HEVC_FIXTURE, now + frame_interval(TARGET_FPS));
        let nals = pipeline.flush(now + frame_interval(TARGET_FPS));
        assert!(
            !nals.is_empty(),
            "the software decoder recovers at the next IRAP"
        );
        assert_eq!(pipeline.stats().decode_errors, 1);
    }

    #[test]
    fn pipeline_survives_garbage_and_emits_nothing() {
        let mut pipeline = IosVideo::new(DEFAULT_BITRATE_BPS).expect("pipeline");
        let now = Instant::now();
        assert!(
            pipeline
                .push_hevc(&annexb(&[&[0x02, 0x01, 0xAA]]), now)
                .is_empty()
        );
        assert!(pipeline.push_hevc(&[], now).is_empty());
        assert!(pipeline.stats().decode_errors >= 1);
    }

    #[test]
    fn picture_above_the_encode_height_counts_as_an_encode_drop() {
        let mut pipeline = IosVideo::new(DEFAULT_BITRATE_BPS).expect("pipeline");
        // Too narrow to be scaled down in width, so the height stays above
        // MAX_ENCODE_HEIGHT and the picture cannot be encoded.
        let dropped = pipeline.process_picture(&picture(2, 4000, 1, 8), Instant::now());
        assert!(dropped.is_empty());
        let stats = pipeline.stats();
        assert_eq!(stats.encode_dropped, 1);
        assert_eq!(stats.encode_errors, 0);
        assert_eq!(stats.encoded, 0);
    }

    // -----------------------------------------------------------------------
    // HEVC passthrough
    // -----------------------------------------------------------------------

    #[test]
    fn passthrough_env_defaults_to_hevc_and_allows_h264_opt_out() {
        assert!(hevc_passthrough(None));
        assert!(hevc_passthrough(Some("")));
        assert!(hevc_passthrough(Some("hevc")));
        assert!(hevc_passthrough(Some(" HEVC ")));
        assert!(hevc_passthrough(Some("1")));
        assert!(!hevc_passthrough(Some("h264")));
        assert!(!hevc_passthrough(Some(" H264 ")));
        assert!(!hevc_passthrough(Some("0")));
        assert!(!hevc_passthrough(Some("off")));
        assert!(!hevc_passthrough(Some("false")));
        assert_eq!(stream_codec(true).as_deref(), Some("hevc"));
        assert_eq!(stream_codec(false), None);
    }

    #[test]
    fn splitter_flush_emits_pending_unit_immediately() {
        let aud = [0x46u8, 0x01, 0x50];
        let idr = [0x26u8, 0x01, 0xAA];
        let mut splitter = AccessUnitSplitter::new();
        assert!(splitter.feed(&annexb(&[&aud, &idr])).is_empty());
        let flushed = splitter.flush().expect("flushed AU");
        assert_eq!(flushed, annexb(&[&aud, &idr]));
        assert!(splitter.flush().is_none());
    }

    #[test]
    fn passthrough_forwards_the_splitter_output_byte_identically() {
        let aud = [0x46u8, 0x01, 0x50];
        let idr = [0x26u8, 0x01, 0xAA]; // type 19: IDR_W_RADL
        let trail = [0x02u8, 0x01, 0xBB]; // type 1: TRAIL_R
        let mut splitter = AccessUnitSplitter::new();
        let mut units = splitter.feed(&annexb(&[&aud, &idr, &aud, &trail]));
        assert_eq!(units.len(), 1, "the trailing unit is still incomplete");
        // A following AUD completes the buffered delta unit.
        units.extend(splitter.feed(&annexb(&[&aud])));
        assert_eq!(units.len(), 2, "two complete access units");

        let start = Instant::now();
        let mut passthrough = HevcPassthrough::new(start);
        let key = passthrough
            .push(&units[0], start + Duration::from_millis(500))
            .expect("keyframe unit");
        assert_eq!(key.data, units[0], "access units are forwarded unchanged");
        assert!(key.is_keyframe, "an IRAP unit is a keyframe");
        assert_eq!(key.pts_us, 500_000);

        let delta = passthrough
            .push(&units[1], start + Duration::from_millis(750))
            .expect("delta unit");
        assert_eq!(delta.data, units[1]);
        assert!(!delta.is_keyframe);
        assert_eq!(delta.pts_us, 750_000);

        assert!(passthrough.push(&[], start).is_none());
    }

    #[test]
    fn passthrough_pipeline_skips_the_transcode() {
        let start = Instant::now();
        let mut pipeline =
            VideoPipeline::with_passthrough(true, DEFAULT_BITRATE_BPS, start).expect("pipeline");
        assert!(pipeline.is_passthrough());
        assert_eq!(pipeline.codec().as_deref(), Some("hevc"));
        assert!(!pipeline.using_hardware_decode());
        pipeline.set_advertised_geometry(160, 90);
        assert_eq!(pipeline.take_geometry_change(), None);

        let nals = pipeline.push_hevc(HEVC_FIXTURE, start + Duration::from_millis(100));
        assert_eq!(nals.len(), 1);
        assert_eq!(nals[0].data, HEVC_FIXTURE);
        assert!(nals[0].is_keyframe);
        assert_eq!(nals[0].pts_us, 100_000);
        // No decoder or encoder ran: the transcode counters stay empty.
        assert_eq!(pipeline.stats(), VideoStats::default());
        assert!(pipeline.flush(start).is_empty());

        // The default value selects HEVC passthrough; `h264` selects transcode.
        let pipeline =
            VideoPipeline::with_passthrough(hevc_passthrough(None), DEFAULT_BITRATE_BPS, start)
                .expect("pipeline");
        assert!(pipeline.is_passthrough());
        assert_eq!(pipeline.codec().as_deref(), Some("hevc"));
        let transcode = VideoPipeline::with_passthrough(
            hevc_passthrough(Some("h264")),
            DEFAULT_BITRATE_BPS,
            start,
        )
        .expect("transcode pipeline");
        assert!(!transcode.is_passthrough());
        assert_eq!(transcode.codec(), None);
    }
}
