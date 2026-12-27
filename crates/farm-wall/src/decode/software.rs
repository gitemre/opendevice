//! Cross-platform H.264 (OpenH264) and HEVC (`rusty_h265`) software decoder
//! pushing biplanar NV12 `ByteFrame`s into a Rune `NativeSurface`.
//!
//! Rune uploads the packed Y and interleaved UV planes directly to the GPU
//! (D3D12 on Windows, Vulkan on Linux, Metal on macOS) and runs the YUV→RGB
//! conversion in a shader, avoiding CPU color conversion. Used as the primary
//! decoder on Windows/Linux and as an automatic fallback on macOS when
//! hardware decode is unavailable.

use std::time::{Duration, Instant};

use openh264::decoder::{Decoder as H264Decoder, DecoderConfig, Flush};
use openh264::formats::YUVSource;
use rune::NativeSurface;
use rune::native_surface::{ByteFrame, ColorInfo, Format};
use rusty_h265::Decoder as HevcDecoder;

use crate::decode::{FrameSnapshotSlot, VideoCodec};

enum CodecBackend {
    H264 {
        decoder: H264Decoder,
        /// Scratch buffer reused across NALs to avoid per-frame allocations
        /// when prepending the 4-byte Annex-B start code.
        annexb_buf: Vec<u8>,
    },
    Hevc {
        decoder: Box<HevcDecoder>,
        annexb_buf: Vec<u8>,
    },
}

fn has_annexb_start_code(buf: &[u8]) -> bool {
    buf.starts_with(&[0, 0, 1]) || buf.starts_with(&[0, 0, 0, 1])
}

/// Cross-platform software decoder feeding NV12 GPU frames into a Rune surface.
pub struct Decoder {
    surface: NativeSurface,
    backend: CodecBackend,
    next_frame_id: u64,
    decoded: u64,
    coded_size: Option<(u32, u32)>,
    snapshot: FrameSnapshotSlot,
    last_snapshot_at: Option<Instant>,
    error: Option<String>,
}

impl Decoder {
    /// Both H.264 and HEVC are always available in software.
    pub fn is_supported(_codec: VideoCodec) -> bool {
        true
    }

    pub fn new(
        surface: NativeSurface,
        codec: VideoCodec,
        snapshot: FrameSnapshotSlot,
    ) -> Option<Self> {
        let backend = match codec {
            VideoCodec::H264 => {
                let config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
                let decoder =
                    H264Decoder::with_api_config(openh264::OpenH264API::from_source(), config)
                        .ok()?;
                CodecBackend::H264 {
                    decoder,
                    annexb_buf: Vec::with_capacity(64 * 1024),
                }
            }
            VideoCodec::Hevc => CodecBackend::Hevc {
                decoder: Box::new(HevcDecoder::new()),
                annexb_buf: Vec::with_capacity(64 * 1024),
            },
        };
        Some(Self {
            surface,
            backend,
            next_frame_id: 0,
            decoded: 0,
            coded_size: None,
            snapshot,
            last_snapshot_at: None,
            error: None,
        })
    }

    pub fn decoded_frames(&self) -> u64 {
        self.decoded
    }

    pub fn coded_size(&self) -> Option<(u32, u32)> {
        self.coded_size
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    pub fn push_nal(&mut self, nal: &[u8], _pts_us: u64) {
        if nal.is_empty() {
            return;
        }
        let capture_copy = self.should_snapshot();
        match &mut self.backend {
            CodecBackend::H264 {
                decoder,
                annexb_buf,
            } => {
                let data: &[u8] = if has_annexb_start_code(nal) {
                    nal
                } else {
                    annexb_buf.clear();
                    annexb_buf.extend_from_slice(&[0, 0, 0, 1]);
                    annexb_buf.extend_from_slice(nal);
                    annexb_buf
                };
                match decoder.decode(data) {
                    Ok(Some(yuv)) => {
                        if let Some((frame, y_copy, uv_copy)) =
                            pack_i420_to_nv12_byte_frame(&yuv, Format::Nv12Video, capture_copy)
                        {
                            let size = (frame.width, frame.height);
                            if let (Some(y), Some(uv)) = (y_copy, uv_copy) {
                                self.snapshot
                                    .set_software_nv12(y, uv, size.0, size.1, false);
                                self.last_snapshot_at = Some(Instant::now());
                            }
                            let id = self.next_frame_id;
                            self.next_frame_id = self.next_frame_id.wrapping_add(1);
                            match self.surface.push_bytes(frame, id) {
                                Ok(()) => {
                                    self.coded_size = Some(size);
                                    self.decoded += 1;
                                }
                                Err(err) => {
                                    self.error = Some(format!("surface push failed: {err}"))
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        self.error = Some(format!("H.264 decode failed: {err}"));
                    }
                }
            }
            CodecBackend::Hevc {
                decoder,
                annexb_buf,
            } => {
                let data: &[u8] = if has_annexb_start_code(nal) {
                    nal
                } else {
                    annexb_buf.clear();
                    annexb_buf.extend_from_slice(&[0, 0, 0, 1]);
                    annexb_buf.extend_from_slice(nal);
                    annexb_buf
                };
                if let Err(err) = decoder.push_annexb(data, None) {
                    self.error = Some(format!("HEVC decode failed: {err}"));
                    return;
                }
                loop {
                    match decoder.next_frame() {
                        Ok(frame) => {
                            if let Some((nv12, y_copy, uv_copy)) = pack_hevc_picture_to_nv12(
                                &frame.picture,
                                Format::Nv12Full,
                                capture_copy,
                            ) {
                                let size = (nv12.width, nv12.height);
                                if let (Some(y), Some(uv)) = (y_copy, uv_copy) {
                                    self.snapshot.set_software_nv12(y, uv, size.0, size.1, true);
                                    self.last_snapshot_at = Some(Instant::now());
                                }
                                let id = self.next_frame_id;
                                self.next_frame_id = self.next_frame_id.wrapping_add(1);
                                match self.surface.push_bytes(nv12, id) {
                                    Ok(()) => {
                                        self.coded_size = Some(size);
                                        self.decoded += 1;
                                    }
                                    Err(err) => {
                                        self.error = Some(format!("surface push failed: {err}"));
                                    }
                                }
                            }
                        }
                        Err(rusty_h265::Error::Again | rusty_h265::Error::Eof) => break,
                        Err(err) => {
                            self.error = Some(format!("HEVC frame output failed: {err}"));
                            break;
                        }
                    }
                }
            }
        }
    }

    fn should_snapshot(&self) -> bool {
        self.last_snapshot_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(250))
    }
}

type PackedNv12 = (ByteFrame, Option<Vec<u8>>, Option<Vec<u8>>);

/// Packs strided 8-bit I420 planes from OpenH264 into a biplanar NV12 `ByteFrame`.
fn pack_i420_to_nv12_byte_frame<S: YUVSource>(
    yuv: &S,
    format: Format,
    capture_copy: bool,
) -> Option<PackedNv12> {
    let (raw_w, raw_h) = yuv.dimensions();
    // Biplanar 4:2:0 NV12 requires even width and height.
    let w = raw_w & !1;
    let h = raw_h & !1;
    if w == 0 || h == 0 {
        return None;
    }
    let (y_stride, u_stride, v_stride) = yuv.strides();
    let y_src = yuv.y();
    let u_src = yuv.u();
    let v_src = yuv.v();

    let mut y_plane = Vec::with_capacity(w * h);
    for row in 0..h {
        let start = row * y_stride;
        y_plane.extend_from_slice(y_src.get(start..start + w)?);
    }

    let cw = w / 2;
    let ch = h / 2;
    let mut uv_plane = Vec::with_capacity(w * ch);
    for row in 0..ch {
        let u_row = u_src.get(row * u_stride..row * u_stride + cw)?;
        let v_row = v_src.get(row * v_stride..row * v_stride + cw)?;
        for x in 0..cw {
            uv_plane.push(u_row[x]);
            uv_plane.push(v_row[x]);
        }
    }

    let y_copy = capture_copy.then(|| y_plane.clone());
    let uv_copy = capture_copy.then(|| uv_plane.clone());
    Some((
        ByteFrame::new(
            u32::try_from(w).ok()?,
            u32::try_from(h).ok()?,
            format,
            ColorInfo::default(),
            [y_plane, uv_plane],
        ),
        y_copy,
        uv_copy,
    ))
}

/// Packs a decoded `rusty_h265::Picture` (8-bit or 10-bit) into biplanar NV12.
fn pack_hevc_picture_to_nv12(
    picture: &rusty_h265::Picture,
    format: Format,
    capture_copy: bool,
) -> Option<PackedNv12> {
    let (crop_x, crop_y, crop_w, crop_h) = picture.crop;
    let w = crop_w & !1;
    let h = crop_h & !1;
    if w == 0 || h == 0 {
        return None;
    }
    let y_src = &picture.planes[0];
    if crop_x + w > y_src.width || crop_y + h > y_src.height {
        return None;
    }
    let luma_shift = picture.bit_depth_luma.saturating_sub(8);
    let luma_round = if luma_shift > 0 {
        1u32 << (luma_shift - 1)
    } else {
        0
    };
    let mut y_plane = Vec::with_capacity(w * h);
    for row in 0..h {
        let sy = crop_y + row;
        for col in 0..w {
            let sample = u32::from(y_src.get(crop_x + col, sy));
            let val = ((sample + luma_round) >> luma_shift).min(255) as u8;
            y_plane.push(val);
        }
    }

    let cw = w / 2;
    let ch = h / 2;
    let mut uv_plane = Vec::with_capacity(w * ch);
    if picture.chroma_format_idc == 0 {
        uv_plane.resize(w * ch, 128);
    } else {
        let (sub_x, sub_y) = match picture.chroma_format_idc {
            1 => (2usize, 2usize), // 4:2:0
            2 => (2, 1),           // 4:2:2
            _ => (1, 1),           // 4:4:4
        };
        let u_src = &picture.planes[1];
        let v_src = &picture.planes[2];
        let chroma_shift = picture.bit_depth_chroma.saturating_sub(8);
        let chroma_round = if chroma_shift > 0 {
            1u32 << (chroma_shift - 1)
        } else {
            0
        };
        let cx0 = crop_x / sub_x;
        let cy0 = crop_y / sub_y;
        let step_x = 2 / sub_x;
        let step_y = 2 / sub_y;
        for row in 0..ch {
            let sy = (cy0 + row * step_y).min(u_src.height.saturating_sub(1));
            for col in 0..cw {
                let sx = (cx0 + col * step_x).min(u_src.width.saturating_sub(1));
                let u =
                    ((u32::from(u_src.get(sx, sy)) + chroma_round) >> chroma_shift).min(255) as u8;
                let v =
                    ((u32::from(v_src.get(sx, sy)) + chroma_round) >> chroma_shift).min(255) as u8;
                uv_plane.push(u);
                uv_plane.push(v);
            }
        }
    }

    let y_copy = capture_copy.then(|| y_plane.clone());
    let uv_copy = capture_copy.then(|| uv_plane.clone());
    Some((
        ByteFrame::new(
            u32::try_from(w).ok()?,
            u32::try_from(h).ok()?,
            format,
            ColorInfo::default(),
            [y_plane, uv_plane],
        ),
        y_copy,
        uv_copy,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const H264_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/sample.h264");
    const HEVC_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/sample.h265");

    fn annexb_units(buf: &[u8]) -> Vec<&[u8]> {
        let mut units = Vec::new();
        let mut start = None;
        let mut i = 0;
        while i + 2 < buf.len() {
            if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
                let sc_start = if i > 0 && buf[i - 1] == 0 { i - 1 } else { i };
                if let Some(s) = start {
                    units.push(&buf[s..sc_start]);
                }
                i += 3;
                start = Some(i);
            } else {
                i += 1;
            }
        }
        if let Some(s) = start {
            units.push(&buf[s..]);
        }
        units
    }

    fn hevc_access_units(buf: &[u8]) -> Vec<Vec<u8>> {
        let mut units = Vec::new();
        let mut current = Vec::new();
        for nal in annexb_units(buf) {
            current.extend_from_slice(&[0, 0, 0, 1]);
            current.extend_from_slice(nal);
            let nal_type = nal.first().map(|b| (b >> 1) & 0x3F);
            if nal_type.is_some_and(|t| t < 32) {
                units.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            units.push(current);
        }
        units
    }

    #[test]
    fn software_decoder_decodes_h264_fixture_into_nv12_surface() {
        let surface = NativeSurface::new();
        let snapshot = FrameSnapshotSlot::new();
        let mut decoder =
            Decoder::new(surface, VideoCodec::H264, snapshot.clone()).expect("H.264 decoder");
        let mut pts = 0;
        for nal in annexb_units(H264_FIXTURE) {
            decoder.push_nal(nal, pts);
            pts += 100_000;
            assert_eq!(decoder.take_error(), None);
        }
        assert!(
            decoder.decoded_frames() > 0,
            "H.264 software decoder must emit NV12 frames"
        );
        let (w, h, rgba) = snapshot
            .snapshot_rgba(None)
            .expect("software H.264 snapshot RGBA");
        assert!(w > 0 && h > 0 && rgba.len() == (w * h * 4) as usize);
    }

    #[test]
    fn software_decoder_decodes_hevc_fixture_into_nv12_surface() {
        let surface = NativeSurface::new();
        let snapshot = FrameSnapshotSlot::new();
        let mut decoder =
            Decoder::new(surface, VideoCodec::Hevc, snapshot.clone()).expect("HEVC decoder");
        let mut pts = 0;
        for au in hevc_access_units(HEVC_FIXTURE) {
            decoder.push_nal(&au, pts);
            pts += 100_000;
            assert_eq!(decoder.take_error(), None);
        }
        assert!(
            decoder.decoded_frames() > 0,
            "HEVC software decoder must emit NV12 frames"
        );
        let (w, h, rgba) = snapshot
            .snapshot_rgba(None)
            .expect("software HEVC snapshot RGBA");
        assert!(w > 0 && h > 0 && rgba.len() == (w * h * 4) as usize);
    }
}
