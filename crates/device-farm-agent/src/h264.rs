//! H.264 helpers shared by the device backends.
//!
//! Android receives raw Annex-B H.264 from scrcpy and iOS re-encodes HEVC to
//! H.264, so both need the same two primitives for rotation support: a robust
//! SPS dimension parser ([`sps_dimensions`]) and the shared screen geometry
//! ([`ScreenGeometry`]) that the video pipeline updates and the input worker
//! reads.

use std::sync::{Arc, Mutex};

/// Smallest plausible screen dimension in pixels.
///
/// Geometry updates come from the device: a tiny value would collapse the
/// coordinate space (and the viewer canvas), so it is rejected like zero.
pub const MIN_SCREEN_DIMENSION: u32 = 16;

/// Largest plausible screen dimension in pixels.
///
/// Rotation updates come from the device, so they are treated as untrusted:
/// anything outside `1..=MAX_SCREEN_DIMENSION` is ignored instead of being
/// propagated into canvas sizes and coordinate scaling.
pub const MAX_SCREEN_DIMENSION: u32 = 16384;

/// Thread-safe screen geometry shared by one device session.
///
/// The video pipeline writes the geometry it detects (Android: SPS size, iOS:
/// decoded picture size) and the input worker reads it when a command
/// arrives, so a rotation mid-session is reflected in coordinate scaling
/// without restarting either task. Clones share the same state.
#[derive(Debug, Clone)]
pub struct ScreenGeometry {
    inner: Arc<Mutex<(u32, u32)>>,
}

impl ScreenGeometry {
    /// Creates a handle with the startup geometry.
    ///
    /// Zero is kept as "unknown" (the session still advertises it), while
    /// absurd dimensions are capped.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            inner: Arc::new(Mutex::new((
                width.min(MAX_SCREEN_DIMENSION),
                height.min(MAX_SCREEN_DIMENSION),
            ))),
        }
    }

    /// Current `(width, height)`.
    pub fn get(&self) -> (u32, u32) {
        *self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Replaces the geometry. Returns true when it actually changed.
    ///
    /// Zero or absurd dimensions are ignored (returns false) so a corrupt
    /// source can never shrink the coordinate space to nothing.
    pub fn set(&self, width: u32, height: u32) -> bool {
        if !is_plausible_dimension(width) || !is_plausible_dimension(height) {
            return false;
        }
        let mut current = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *current == (width, height) {
            return false;
        }
        *current = (width, height);
        true
    }
}

fn is_plausible_dimension(value: u32) -> bool {
    (MIN_SCREEN_DIMENSION..=MAX_SCREEN_DIMENSION).contains(&value)
}

/// Display size of an H.264 SPS NAL unit.
///
/// `sps` is the NAL payload including the 1-byte header, as carried by
/// `Frame::VideoNal`. The standard Exp-Golomb fields through the conformance
/// window are parsed; the returned size is the cropped display rectangle,
/// clamped to `1..=MAX_SCREEN_DIMENSION`. Returns `None` for a non-SPS NAL,
/// truncated data, or invalid values.
pub fn sps_dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    // The NAL header is part of the payload convention used by the backends.
    if sps.first()? & 0x1F != 7 {
        return None;
    }
    let rbsp = rbsp_from_ebsp(&sps[1..]);
    let mut reader = BitReader::new(&rbsp);

    let profile_idc = reader.bits(8)? as u8;
    reader.bits(8)?; // constraint_set flags + reserved bits
    reader.bits(8)?; // level_idc
    reader.ue()?; // seq_parameter_set_id

    // High profiles carry chroma and scaling-matrix fields before the
    // fields every profile shares.
    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane = false;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = reader.ue()?;
        if chroma_format_idc > 3 {
            return None;
        }
        if chroma_format_idc == 3 {
            separate_colour_plane = reader.bit()? == 1;
        }
        reader.ue()?; // bit_depth_luma_minus8
        reader.ue()?; // bit_depth_chroma_minus8
        reader.bit()?; // qpprime_y_zero_transform_bypass_flag
        if reader.bit()? == 1 {
            // seq_scaling_matrix_present_flag
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for index in 0..lists {
                if reader.bit()? == 1 {
                    skip_scaling_list(&mut reader, if index < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    reader.ue()?; // log2_max_frame_num_minus4
    match reader.ue()? {
        // pic_order_cnt_type
        0 => {
            reader.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            reader.bit()?; // delta_pic_order_always_zero_flag
            reader.se()?; // offset_for_non_ref_pic
            reader.se()?; // offset_for_top_to_bottom_field
            let cycle = reader.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                reader.se()?; // offset_for_ref_frame
            }
        }
        2 => {}
        _ => return None,
    }
    reader.ue()?; // max_num_ref_frames
    reader.bit()?; // gaps_in_frame_num_value_allowed_flag

    let width_mbs = u64::from(reader.ue()?) + 1;
    let height_map_units = u64::from(reader.ue()?) + 1;
    let frame_mbs_only = reader.bit()? == 1;
    if !frame_mbs_only {
        reader.bit()?; // mb_adaptive_frame_field_flag
    }
    reader.bit()?; // direct_8x8_inference_flag

    let (crop_left, crop_right, crop_top, crop_bottom) = if reader.bit()? == 1 {
        // frame_cropping_flag
        (
            u64::from(reader.ue()?),
            u64::from(reader.ue()?),
            u64::from(reader.ue()?),
            u64::from(reader.ue()?),
        )
    } else {
        (0, 0, 0, 0)
    };

    let frame_factor = if frame_mbs_only { 1 } else { 2 };
    let mut width = width_mbs * 16;
    let mut height = height_map_units * 16 * frame_factor;

    // Crop units per H.264 §7.4.2.1.1: chroma subsampling and interlace.
    let chroma_array_type = if separate_colour_plane {
        0
    } else {
        chroma_format_idc
    };
    let (crop_unit_x, crop_unit_y) = if chroma_array_type == 0 {
        (1, frame_factor)
    } else {
        let sub_width = if chroma_array_type == 3 { 1 } else { 2 };
        let sub_height = if chroma_array_type == 1 { 2 } else { 1 };
        (sub_width, sub_height * frame_factor)
    };
    let crop_x = crop_left.checked_add(crop_right)? * crop_unit_x;
    let crop_y = crop_top.checked_add(crop_bottom)? * crop_unit_y;
    if crop_x >= width || crop_y >= height {
        return None;
    }
    width -= crop_x;
    height -= crop_y;

    Some((
        width.clamp(1, u64::from(MAX_SCREEN_DIMENSION)) as u32,
        height.clamp(1, u64::from(MAX_SCREEN_DIMENSION)) as u32,
    ))
}

/// Strips emulation prevention bytes (`00 00 03` → `00 00`) from a NAL.
fn rbsp_from_ebsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0usize;
    for &byte in ebsp {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// MSB-first bit reader over an RBSP.
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = self.data.get(self.bit / 8)?;
        let value = (byte >> (7 - (self.bit % 8))) & 1;
        self.bit += 1;
        Some(u32::from(value))
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        let suffix = self.bits(leading_zeros)?;
        Some((1u32 << leading_zeros) - 1 + suffix)
    }

    fn se(&mut self) -> Option<i32> {
        let value = self.ue()?;
        Some(match value {
            0 => 0,
            odd if odd % 2 == 1 => (odd / 2 + 1) as i32,
            even => -((even / 2) as i32),
        })
    }
}

/// Consumes one scaling list without using its values.
fn skip_scaling_list(reader: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = reader.se()?;
            // The spec's arithmetic is modulo 256; widen so a crafted delta
            // near i32::MAX cannot overflow before the wrap.
            next_scale = (i64::from(last_scale) + i64::from(delta)).rem_euclid(256) as i32;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Some(())
}

/// SPS fixtures shared by this crate's unit and backend tests.
#[cfg(test)]
pub(crate) mod test_fixtures {
    /// MSB-first bit writer for constructing SPS fixtures.
    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        bit_len: usize,
    }

    impl BitWriter {
        fn put_bit(&mut self, bit: bool) {
            if self.bit_len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if bit {
                let last = self.bytes.len() - 1;
                self.bytes[last] |= 0x80 >> (self.bit_len % 8);
            }
            self.bit_len += 1;
        }

        fn bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.put_bit((value >> shift) & 1 == 1);
            }
        }

        fn ue(&mut self, value: u32) {
            let code = u64::from(value) + 1;
            let leading = 63 - code.leading_zeros();
            for _ in 0..leading {
                self.put_bit(false);
            }
            for shift in (0..=leading).rev() {
                self.put_bit((code >> shift) & 1 == 1);
            }
        }

        fn se(&mut self, value: i32) {
            let mapped = if value > 0 {
                (value as u32) * 2 - 1
            } else {
                (-i64::from(value)) as u32 * 2
            };
            self.ue(mapped);
        }

        fn finish(mut self) -> Vec<u8> {
            self.put_bit(true); // rbsp_stop_one_bit
            while !self.bit_len.is_multiple_of(8) {
                self.put_bit(false);
            }
            self.bytes
        }
    }

    /// Inserts emulation prevention bytes like a real encoder does.
    fn escape(rbsp: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(rbsp.len() + 8);
        let mut zeros = 0;
        for &byte in rbsp {
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(byte);
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        out
    }

    /// Baseline SPS for a macroblock-aligned picture plus a right/bottom crop.
    pub(crate) fn sps_ebsp(
        coded_width_mbs: u32,
        coded_height_mbs: u32,
        crop_right: u32,
        crop_bottom: u32,
    ) -> Vec<u8> {
        let mut writer = BitWriter::default();
        writer.bits(66, 8); // profile_idc: Baseline
        writer.bits(0, 8); // constraint flags
        writer.bits(30, 8); // level_idc
        writer.ue(0); // seq_parameter_set_id
        writer.ue(0); // log2_max_frame_num_minus4
        writer.ue(0); // pic_order_cnt_type
        writer.ue(0); // log2_max_pic_order_cnt_lsb_minus4
        writer.ue(1); // max_num_ref_frames
        writer.put_bit(false); // gaps_in_frame_num_value_allowed_flag
        writer.ue(coded_width_mbs - 1);
        writer.ue(coded_height_mbs - 1);
        writer.put_bit(true); // frame_mbs_only_flag
        writer.put_bit(true); // direct_8x8_inference_flag
        let cropping = crop_right > 0 || crop_bottom > 0;
        writer.put_bit(cropping);
        if cropping {
            writer.ue(0); // frame_crop_left_offset
            writer.ue(crop_right / 2); // in 4:2:0 crop units
            writer.ue(0); // frame_crop_top_offset
            writer.ue(crop_bottom / 2);
        }
        writer.put_bit(false); // vui_parameters_present_flag
        let mut nal = vec![0x67];
        nal.extend_from_slice(&escape(&writer.finish()));
        nal
    }

    /// SPS for a display size, padded to macroblock alignment and cropped.
    pub(crate) fn sps(width: u32, height: u32) -> Vec<u8> {
        let coded_w = width.div_ceil(16) * 16;
        let coded_h = height.div_ceil(16) * 16;
        assert_eq!((coded_w - width) % 2, 0, "4:2:0 crop is even");
        assert_eq!((coded_h - height) % 2, 0, "4:2:0 crop is even");
        sps_ebsp(
            coded_w / 16,
            coded_h / 16,
            coded_w - width,
            coded_h - height,
        )
    }

    /// High-profile SPS whose first scaling list starts with `delta`.
    pub(crate) fn sps_with_scaling_list_delta(delta: i32) -> Vec<u8> {
        let mut writer = BitWriter::default();
        writer.bits(100, 8); // profile_idc: High
        writer.bits(0, 8); // constraint flags
        writer.bits(40, 8); // level_idc
        writer.ue(0); // seq_parameter_set_id
        writer.ue(1); // chroma_format_idc: 4:2:0
        writer.ue(0); // bit_depth_luma_minus8
        writer.ue(0); // bit_depth_chroma_minus8
        writer.put_bit(false); // qpprime_y_zero_transform_bypass_flag
        writer.put_bit(true); // seq_scaling_matrix_present_flag
        for index in 0..8 {
            if index == 0 {
                writer.put_bit(true); // scaling_list_present
                writer.se(delta);
                for _ in 1..16 {
                    writer.se(0);
                }
            } else {
                writer.put_bit(false);
            }
        }
        writer.ue(0); // log2_max_frame_num_minus4
        writer.ue(0); // pic_order_cnt_type
        writer.ue(0); // log2_max_pic_order_cnt_lsb_minus4
        writer.ue(1); // max_num_ref_frames
        writer.put_bit(false); // gaps_in_frame_num_value_allowed_flag
        writer.ue(1088 / 16 - 1);
        writer.ue(2400 / 16 - 1);
        writer.put_bit(true); // frame_mbs_only_flag
        writer.put_bit(true); // direct_8x8_inference_flag
        writer.put_bit(true); // frame_cropping_flag
        writer.ue(0);
        writer.ue((1088 - 1080) / 2);
        writer.ue(0);
        writer.ue(0);
        writer.put_bit(false); // vui_parameters_present_flag
        let mut nal = vec![0x67];
        nal.extend_from_slice(&escape(&writer.finish()));
        nal
    }
}

#[cfg(test)]
mod tests {
    use super::{
        test_fixtures::{sps, sps_ebsp, sps_with_scaling_list_delta},
        *,
    };

    #[test]
    fn parses_baseline_sps_dimensions() {
        assert_eq!(sps_dimensions(&sps(1080, 2400)), Some((1080, 2400)));
        assert_eq!(sps_dimensions(&sps(390, 844)), Some((390, 844)));
    }

    #[test]
    fn parses_real_x264_high_profile_sps() {
        // Captured from x264 (`ffmpeg -c:v libx264 -x264-params keyint=1`) for a
        // 1080x2400 and a 390x844 frame: High profile with scaling-list and
        // emulation-prevention fields our own fixtures do not produce.
        let portrait = [
            0x67, 0xf4, 0x10, 0x32, 0x91, 0x97, 0x01, 0x10, 0x04, 0xb7, 0x89, 0xf0, 0x11, 0x00,
            0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x04,
        ];
        let small = [
            0x67, 0xf4, 0x10, 0x1e, 0x91, 0x97, 0x06, 0x41, 0xaf, 0x8b, 0x97, 0x01, 0x10, 0x00,
            0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0x40,
        ];
        assert_eq!(sps_dimensions(&portrait), Some((1080, 2400)));
        assert_eq!(sps_dimensions(&small), Some((390, 844)));
    }

    #[test]
    fn parses_swapped_dimensions() {
        assert_eq!(sps_dimensions(&sps(2400, 1080)), Some((2400, 1080)));
        assert_eq!(sps_dimensions(&sps(844, 390)), Some((844, 390)));
    }

    #[test]
    fn applies_the_conformance_window() {
        // 1080 is not a multiple of 16: the coded width is 1088 and only the
        // conformance window brings it back to the display size.
        let sps = sps(1080, 2400);
        assert_eq!(sps_dimensions(&sps), Some((1080, 2400)));
    }

    #[test]
    fn removes_emulation_prevention_bytes() {
        // A 31-zero Exp-Golomb prefix guarantees `00 00` runs, so the EBSP
        // contains real escape bytes and the parser must skip them.
        let sps = sps_ebsp(u32::MAX - 1, 4, 0, 0);
        assert!(
            sps.windows(3).any(|window| window == [0, 0, 3]),
            "the fixture must contain escape bytes"
        );
        assert_eq!(sps_dimensions(&sps), Some((MAX_SCREEN_DIMENSION, 64)));
    }

    #[test]
    fn rejects_truncated_and_garbage_sps() {
        let sps = sps(1080, 2400);
        for cut in 0..6 {
            assert_eq!(sps_dimensions(&sps[..cut]), None, "cut at {cut}");
        }
        assert_eq!(sps_dimensions(&[]), None);
        assert_eq!(sps_dimensions(&[0x67]), None);
        // Endless zero bits: the Exp-Golomb code never terminates.
        assert_eq!(sps_dimensions(&[0x67, 0x00, 0x00, 0x00, 0x00]), None);
        // A PPS NAL is not an SPS.
        assert_eq!(sps_dimensions(&[0x68, 0xCE, 0x3C, 0x80]), None);
    }

    #[test]
    fn scaling_list_with_an_oversized_delta_does_not_overflow() {
        // A crafted High-profile SPS can encode a scaling-list delta near
        // i32::MAX; the wrap must happen in wide arithmetic, not panic.
        let sps = sps_with_scaling_list_delta(i32::MAX);
        assert_eq!(sps_dimensions(&sps), Some((1080, 2400)));
        let negative = sps_with_scaling_list_delta(i32::MIN + 1);
        assert_eq!(sps_dimensions(&negative), Some((1080, 2400)));
    }

    #[test]
    fn clamps_absurd_dimensions() {
        assert_eq!(
            sps_dimensions(&sps_ebsp(5000, 5000, 0, 0)),
            Some((MAX_SCREEN_DIMENSION, MAX_SCREEN_DIMENSION))
        );
    }

    #[test]
    fn rejects_a_crop_larger_than_the_picture() {
        assert_eq!(sps_dimensions(&sps_ebsp(2, 2, 64, 0)), None);
    }

    #[test]
    fn screen_geometry_reports_changes() {
        let geometry = ScreenGeometry::new(1080, 2400);
        assert_eq!(geometry.get(), (1080, 2400));
        assert!(geometry.set(2400, 1080));
        assert_eq!(geometry.get(), (2400, 1080));
        assert!(!geometry.set(2400, 1080));
    }

    #[test]
    fn screen_geometry_rejects_implausible_dimensions() {
        let geometry = ScreenGeometry::new(1080, 2400);
        assert!(!geometry.set(0, 1080));
        assert!(!geometry.set(1080, 0));
        assert!(!geometry.set(MAX_SCREEN_DIMENSION + 1, 1080));
        assert!(!geometry.set(1080, MAX_SCREEN_DIMENSION + 1));
        // Tiny sizes would collapse the coordinate space and the canvas.
        assert!(!geometry.set(MIN_SCREEN_DIMENSION - 1, 2400));
        assert!(!geometry.set(1080, MIN_SCREEN_DIMENSION - 1));
        assert_eq!(geometry.get(), (1080, 2400));
        assert!(geometry.set(MIN_SCREEN_DIMENSION, MIN_SCREEN_DIMENSION));
    }

    #[test]
    fn screen_geometry_clones_share_state() {
        let geometry = ScreenGeometry::new(1080, 2400);
        let clone = geometry.clone();
        assert!(clone.set(390, 844));
        assert_eq!(geometry.get(), (390, 844));
    }

    #[test]
    fn screen_dimension_bounds_are_reexported_from_the_crate_root() {
        assert_eq!(crate::MIN_SCREEN_DIMENSION, MIN_SCREEN_DIMENSION);
        assert_eq!(crate::MAX_SCREEN_DIMENSION, MAX_SCREEN_DIMENSION);
    }
}
