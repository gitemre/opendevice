//! H.264 and HEVC decoding into a Rune `NativeSurface`.
//!
//! Platform decoders are picked at compile time:
//! - macOS prefers hardware VideoToolbox (`macos.rs`, zero-copy `CVPixelBuffer`
//!   import) and falls back automatically to the cross-platform NV12 software
//!   decoder (`software.rs`) if hardware decode is unavailable.
//! - Windows and Linux use the cross-platform OpenH264 / `rusty_h265` decoder
//!   (`software.rs`), uploading packed NV12 planes directly to Rune's GPU
//!   surface (D3D12 on Windows, Vulkan on Linux) so YUV→RGB runs in a shader.
//!
//! The codec comes from `StreamInfo.codec`: absent or `"h264"` is H.264,
//! `"hevc"` is HEVC. With HEVC, `VideoNal` payloads are whole Annex-B access
//! units (VPS/SPS/PPS in-band); H.264 NALs arrive start-code stripped.

#[cfg(target_os = "macos")]
mod macos;
mod software;

use std::sync::{Arc, Mutex};

use rune::NativeSurface;

/// Shared slot holding the latest decoded frame for instant, zero-wait
/// screenshot capture without blocking the video decode thread.
#[derive(Clone, Default)]
pub struct FrameSnapshotSlot {
    inner: Arc<Mutex<Option<SnapshotFrame>>>,
}

enum SnapshotFrame {
    #[cfg(target_os = "macos")]
    MacOs(macos::RetainedPixelBuffer),
    SoftwareNv12 {
        y: Vec<u8>,
        uv: Vec<u8>,
        width: u32,
        height: u32,
        full_range: bool,
    },
}

impl FrameSnapshotSlot {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn set_macos(&self, buf: macos::RetainedPixelBuffer) {
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(SnapshotFrame::MacOs(buf));
    }

    pub(crate) fn set_software_nv12(
        &self,
        y: Vec<u8>,
        uv: Vec<u8>,
        width: u32,
        height: u32,
        full_range: bool,
    ) {
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(SnapshotFrame::SoftwareNv12 {
                y,
                uv,
                width,
                height,
                full_range,
            });
    }

    /// Converts the most recently decoded frame into cropped RGBA8 pixels.
    pub fn snapshot_rgba(&self, crop: Option<(u32, u32)>) -> Option<(u32, u32, Vec<u8>)> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let frame = guard.as_ref()?;
        match frame {
            #[cfg(target_os = "macos")]
            SnapshotFrame::MacOs(buf) => buf.to_rgba8(crop),
            SnapshotFrame::SoftwareNv12 {
                y,
                uv,
                width,
                height,
                full_range,
            } => {
                let (cw, ch) = (*width as usize, *height as usize);
                let (crop_w, crop_h) = crop
                    .filter(|&(w, h)| w > 0 && h > 0)
                    .map(|(w, h)| (w as usize, h as usize))
                    .unwrap_or((cw, ch));
                crate::capture::nv12_to_rgba8(y, cw, uv, cw, cw, ch, crop_w, crop_h, *full_range)
            }
        }
    }
}

/// A video codec a tile stream can carry (`StreamInfo.codec`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoCodec {
    /// H.264 / AVC, the default when `StreamInfo.codec` is absent.
    #[default]
    H264 = 0,
    /// H.265 / HEVC, sent as Annex-B access units.
    Hevc = 1,
}

impl VideoCodec {
    /// Every codec the wall knows how to decode.
    pub const ALL: [VideoCodec; 2] = [VideoCodec::H264, VideoCodec::Hevc];

    /// Maps `StreamInfo.codec` onto a decoder: absent or `"h264"` is H.264,
    /// `"hevc"` is HEVC. Unknown names fall back to H.264.
    pub fn from_name(name: Option<&str>) -> VideoCodec {
        match name {
            Some("hevc") => VideoCodec::Hevc,
            _ => VideoCodec::H264,
        }
    }

    /// The name used on the wire (`StreamInfo.codec`).
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
        }
    }

    /// The compact form shared with the decode thread's atomic.
    pub(crate) fn to_u8(self) -> u8 {
        self as u8
    }

    /// Inverse of [`VideoCodec::to_u8`]; unknown values decode as H.264.
    pub(crate) fn from_u8(value: u8) -> VideoCodec {
        match value {
            1 => VideoCodec::Hevc,
            _ => VideoCodec::H264,
        }
    }
}

enum DecoderInner {
    #[cfg(target_os = "macos")]
    MacOs(macos::Decoder),
    Software(Box<software::Decoder>),
}

/// A tile's video decoder.
pub struct VideoDecoder {
    inner: DecoderInner,
}

impl VideoDecoder {
    /// Whether this platform can decode `codec` right now.
    pub fn supports(codec: VideoCodec) -> bool {
        #[cfg(target_os = "macos")]
        {
            macos::Decoder::is_supported(codec) || software::Decoder::is_supported(codec)
        }
        #[cfg(not(target_os = "macos"))]
        {
            software::Decoder::is_supported(codec)
        }
    }

    /// Whether this platform can decode at least one codec right now.
    pub fn is_supported() -> bool {
        VideoCodec::ALL.iter().any(|&codec| Self::supports(codec))
    }

    /// Creates a decoder for `codec` that pushes decoded frames into
    /// `surface`, or `None` when no backend can initialize it.
    pub fn new(
        surface: NativeSurface,
        codec: VideoCodec,
        snapshot: FrameSnapshotSlot,
    ) -> Option<VideoDecoder> {
        #[cfg(target_os = "macos")]
        if let Some(hw) = macos::Decoder::new(surface.clone(), codec, snapshot.clone()) {
            return Some(VideoDecoder {
                inner: DecoderInner::MacOs(hw),
            });
        }
        software::Decoder::new(surface, codec, snapshot).map(|sw| VideoDecoder {
            inner: DecoderInner::Software(Box::new(sw)),
        })
    }

    /// Feeds one video unit with its presentation timestamp in microseconds:
    /// an Annex-B access unit for HEVC, a start-code-stripped NAL for H.264.
    pub fn push_nal(&mut self, nal: &[u8], pts_us: u64) {
        match &mut self.inner {
            #[cfg(target_os = "macos")]
            DecoderInner::MacOs(dec) => dec.push_nal(nal, pts_us),
            DecoderInner::Software(dec) => dec.push_nal(nal, pts_us),
        }
    }

    /// Frames handed to the surface so far.
    pub fn decoded_frames(&self) -> u64 {
        match &self.inner {
            #[cfg(target_os = "macos")]
            DecoderInner::MacOs(dec) => dec.decoded_frames(),
            DecoderInner::Software(dec) => dec.decoded_frames(),
        }
    }

    /// Coded buffer dimensions `(width, height)` of the most recently decoded frame.
    pub fn coded_size(&self) -> Option<(u32, u32)> {
        match &self.inner {
            #[cfg(target_os = "macos")]
            DecoderInner::MacOs(dec) => dec.coded_size(),
            DecoderInner::Software(dec) => dec.coded_size(),
        }
    }

    /// The last decoder error, if any (cleared once read).
    pub fn take_error(&mut self) -> Option<String> {
        match &mut self.inner {
            #[cfg(target_os = "macos")]
            DecoderInner::MacOs(dec) => dec.take_error(),
            DecoderInner::Software(dec) => dec.take_error(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_names_follow_the_stream_contract() {
        assert_eq!(VideoCodec::from_name(None), VideoCodec::H264);
        assert_eq!(VideoCodec::from_name(Some("h264")), VideoCodec::H264);
        assert_eq!(VideoCodec::from_name(Some("hevc")), VideoCodec::Hevc);
        assert_eq!(VideoCodec::from_name(Some("av1")), VideoCodec::H264);
        for codec in VideoCodec::ALL {
            assert_eq!(VideoCodec::from_u8(codec.to_u8()), codec);
            assert_eq!(VideoCodec::from_name(Some(codec.name())), codec);
        }
    }
}
