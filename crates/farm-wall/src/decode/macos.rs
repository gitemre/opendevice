//! VideoToolbox H.264/HEVC decode into a Rune `NativeSurface`.
//!
//! Decoded NV12 `CVPixelBuffer`s are imported zero-copy: Rune retains the
//! IOSurface-backed buffer and the GPU samples it at render time. This mirrors
//! the HEVC decoder in `device-farm-agent`'s iOS video path, with a Rune
//! surface instead of an I420 copy. H.264 arrives as individual NAL units
//! (start code stripped); HEVC arrives as whole Annex-B access units.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use apple_cf::{
    cf::{AsCFType, CFDictionary, CFNumber, CFString},
    cm::{CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime},
};
use rune::NativeSurface;
use rune::native_surface::macos::PixelBuffer;
use videotoolbox::{decompression::DecompressionSession, session::Codec as VtCodec};

use crate::decode::{FrameSnapshotSlot, VideoCodec};

/// Zero-copy retained CoreVideo `CVPixelBufferRef` for instant screenshots.
pub(crate) struct RetainedPixelBuffer(*mut c_void);

// SAFETY: CoreVideo `CVPixelBufferRef` is reference-counted and thread-safe for
// read-only locking (`kCVPixelBufferLock_ReadOnly`).
unsafe impl Send for RetainedPixelBuffer {}
unsafe impl Sync for RetainedPixelBuffer {}

impl RetainedPixelBuffer {
    /// Retains a non-null `CVPixelBufferRef` pointer.
    ///
    /// # Safety
    /// `ptr` must be a valid, live `CVPixelBufferRef`.
    unsafe fn retain(ptr: *mut c_void) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        let retained = unsafe { apple_cf::raw::CVPixelBufferRetain(ptr.cast()) };
        (!retained.is_null()).then_some(Self(retained.cast()))
    }

    /// Locks the planar NV12 pixel buffer read-only and converts it to cropped
    /// RGBA8 pixels.
    pub(crate) fn to_rgba8(&self, crop: Option<(u32, u32)>) -> Option<(u32, u32, Vec<u8>)> {
        const LOCK_READ_ONLY: u64 = 1;
        let pb = self.0.cast();
        // SAFETY: `self.0` is retained for the lifetime of `self`.
        let status = unsafe { apple_cf::raw::CVPixelBufferLockBaseAddress(pb, LOCK_READ_ONLY) };
        if status != 0 {
            return None;
        }
        let result = (|| {
            let coded_w = unsafe { apple_cf::raw::CVPixelBufferGetWidth(pb) };
            let coded_h = unsafe { apple_cf::raw::CVPixelBufferGetHeight(pb) };
            let plane_count = unsafe { apple_cf::raw::CVPixelBufferGetPlaneCount(pb) };
            if plane_count < 2 || coded_w == 0 || coded_h == 0 {
                return None;
            }
            let y_ptr = unsafe { apple_cf::raw::CVPixelBufferGetBaseAddressOfPlane(pb, 0) };
            let uv_ptr = unsafe { apple_cf::raw::CVPixelBufferGetBaseAddressOfPlane(pb, 1) };
            let y_stride = unsafe { apple_cf::raw::CVPixelBufferGetBytesPerRowOfPlane(pb, 0) };
            let uv_stride = unsafe { apple_cf::raw::CVPixelBufferGetBytesPerRowOfPlane(pb, 1) };
            let y_plane_h = unsafe { apple_cf::raw::CVPixelBufferGetHeightOfPlane(pb, 0) };
            let uv_plane_h = unsafe { apple_cf::raw::CVPixelBufferGetHeightOfPlane(pb, 1) };
            if y_ptr.is_null()
                || uv_ptr.is_null()
                || y_plane_h < coded_h
                || uv_plane_h < coded_h.div_ceil(2)
            {
                return None;
            }
            let y_len = y_stride.checked_mul(y_plane_h)?;
            let uv_len = uv_stride.checked_mul(uv_plane_h)?;
            // SAFETY: buffer is locked read-only and stays locked until after conversion.
            let y_plane = unsafe { std::slice::from_raw_parts(y_ptr.cast::<u8>(), y_len) };
            let uv_plane = unsafe { std::slice::from_raw_parts(uv_ptr.cast::<u8>(), uv_len) };
            let (crop_w, crop_h) = crop
                .filter(|&(w, h)| w > 0 && h > 0)
                .map(|(w, h)| (w as usize, h as usize))
                .unwrap_or((coded_w, coded_h));
            crate::capture::nv12_to_rgba8(
                y_plane, y_stride, uv_plane, uv_stride, coded_w, coded_h, crop_w, crop_h, false,
            )
        })();
        unsafe {
            apple_cf::raw::CVPixelBufferUnlockBaseAddress(pb, LOCK_READ_ONLY);
        }
        result
    }
}

impl Drop for RetainedPixelBuffer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: matches `CVPixelBufferRetain` in `RetainedPixelBuffer::retain`.
            unsafe { apple_cf::raw::CVPixelBufferRelease(self.0.cast()) };
        }
    }
}

/// NAL length prefix VideoToolbox expects for `avc1`/`hvc1` sample data.
const NAL_LENGTH_SIZE: i32 = 4;
/// 8-bit bi-planar NV12, video range ('420v').
const PIXEL_FORMAT_420V: u32 = u32::from_be_bytes(*b"420v");

/// One tile's decoder, feeding the tile surface.
pub struct Decoder {
    surface: NativeSurface,
    codec: VideoCodec,
    /// Cached parameter sets: VPS (HEVC only), SPS and PPS.
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    format: Option<CMFormatDescription>,
    session: Option<DecompressionSession>,
    next_frame_id: Arc<AtomicU64>,
    decoded: Arc<AtomicU64>,
    /// Packed `(width << 32) | height` of the most recently decoded buffer.
    coded_size: Arc<AtomicU64>,
    snapshot: FrameSnapshotSlot,
    error: Arc<Mutex<Option<String>>>,
}

impl Decoder {
    /// Whether this Mac can decode `codec`.
    pub fn is_supported(codec: VideoCodec) -> bool {
        DecompressionSession::is_hardware_decode_supported(vt_codec(codec))
    }

    /// Creates a decoder for `codec`, or `None` when this Mac cannot decode it.
    pub fn new(
        surface: NativeSurface,
        codec: VideoCodec,
        snapshot: FrameSnapshotSlot,
    ) -> Option<Decoder> {
        Self::is_supported(codec).then(|| Decoder {
            surface,
            codec,
            vps: None,
            sps: None,
            pps: None,
            format: None,
            session: None,
            next_frame_id: Arc::new(AtomicU64::new(0)),
            decoded: Arc::new(AtomicU64::new(0)),
            coded_size: Arc::new(AtomicU64::new(0)),
            snapshot,
            error: Arc::new(Mutex::new(None)),
        })
    }

    /// Frames handed to the surface so far (checked by the decode tests).
    pub fn decoded_frames(&self) -> u64 {
        self.decoded.load(Ordering::Relaxed)
    }

    /// Coded dimensions `(width, height)` of the most recently decoded buffer.
    pub fn coded_size(&self) -> Option<(u32, u32)> {
        let packed = self.coded_size.load(Ordering::Relaxed);
        let w = (packed >> 32) as u32;
        let h = (packed & 0xFFFF_FFFF) as u32;
        (w > 0 && h > 0).then_some((w, h))
    }

    /// The last decoder error, if any (cleared once read).
    pub fn take_error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Feeds one video unit: a NAL for H.264, an access unit for HEVC.
    pub fn push_nal(&mut self, nal: &[u8], pts_us: u64) {
        match self.codec {
            VideoCodec::H264 => self.push_h264(nal, pts_us),
            VideoCodec::Hevc => self.push_hevc(nal, pts_us),
        }
    }

    fn push_h264(&mut self, nal: &[u8], pts_us: u64) {
        let Some(&header) = nal.first() else { return };
        match header & 0x1F {
            7 => {
                if changed(&mut self.sps, nal) {
                    self.invalidate();
                }
            }
            8 => {
                if changed(&mut self.pps, nal) {
                    self.invalidate();
                }
            }
            // Non-IDR and IDR slices. Multi-slice frames are decoded per slice,
            // which VideoToolbox rejects; the farm's encoders emit one slice.
            1 | 5 => {
                if let Err(err) = self.decode_units(std::iter::once(nal), pts_us) {
                    self.set_error(err);
                }
            }
            _ => {}
        }
    }

    /// One call carries a whole Annex-B access unit: parameter sets, SEI and
    /// the picture's slice NALs.
    fn push_hevc(&mut self, access_unit: &[u8], pts_us: u64) {
        let units = split_annexb_units(access_unit);
        let mut parameter_changed = false;
        let mut has_slice = false;
        for unit in &units {
            match hevc_nal_type(unit) {
                Some(32) => parameter_changed |= changed(&mut self.vps, unit),
                Some(33) => parameter_changed |= changed(&mut self.sps, unit),
                Some(34) => parameter_changed |= changed(&mut self.pps, unit),
                Some(nal_type) if nal_type < 32 => has_slice = true,
                _ => {}
            }
        }
        if parameter_changed {
            self.invalidate();
        }
        if !has_slice || self.vps.is_none() || self.sps.is_none() || self.pps.is_none() {
            return;
        }
        // Parameter sets live in the format description and the access-unit
        // delimiter carries no picture data; slices and SEI go into the sample.
        let sampled = units
            .into_iter()
            .filter(|unit| !matches!(hevc_nal_type(unit), Some(32..=35)));
        if let Err(err) = self.decode_units(sampled, pts_us) {
            self.set_error(err);
        }
    }

    fn set_error(&self, err: String) {
        *self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(err);
    }

    /// The session embeds the parameter sets, so a change rebuilds it.
    fn invalidate(&mut self) {
        self.session = None;
        self.format = None;
    }

    /// Wraps NAL units in one length-prefixed sample buffer and submits it.
    fn decode_units<'a>(
        &mut self,
        units: impl IntoIterator<Item = &'a [u8]>,
        pts_us: u64,
    ) -> Result<(), String> {
        if self.sps.is_none() || self.pps.is_none() {
            return Ok(());
        }
        self.ensure_session()?;

        let mut sample_data = Vec::new();
        for unit in units {
            let length = u32::try_from(unit.len()).map_err(|_| "video NAL unit too large")?;
            sample_data.extend_from_slice(&length.to_be_bytes());
            sample_data.extend_from_slice(unit);
        }
        if sample_data.is_empty() {
            return Ok(());
        }
        let block = CMBlockBuffer::create(&sample_data).ok_or("CMBlockBuffer creation failed")?;
        let timing = apple_cf::raw::CMSampleTimingInfo {
            duration: raw_cm_time(CMTime::INVALID),
            presentationTimeStamp: raw_cm_time(CMTime::new(
                i64::try_from(pts_us).unwrap_or(i64::MAX),
                1_000_000,
            )),
            decodeTimeStamp: raw_cm_time(CMTime::INVALID),
        };
        let format = self.format.as_ref().expect("format description");
        let mut sample: apple_cf::raw::CMSampleBufferRef = ptr::null_mut();
        let sample_size = sample_data.len();
        // SAFETY: block and format are live Core Foundation objects for the call;
        // `CMSampleBufferCreateReady` returns a +1 sample buffer adopted below.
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
            return Err(format!("CMSampleBufferCreateReady failed: {status}"));
        }
        // SAFETY: status == 0 means `sample` is a +1 CMSampleBufferRef.
        let sample =
            unsafe { CMSampleBuffer::from_raw(sample.cast()) }.ok_or("null sample buffer")?;

        let session = self.session.as_ref().expect("session");
        session
            .decode(&sample)
            .map_err(|err| format!("VTDecompressionSessionDecodeFrame failed: {err}"))?;
        session
            .wait_for_async_frames()
            .map_err(|err| format!("VTDecompressionSessionWaitForAsynchronousFrames failed: {err}"))
    }

    /// Creates the decompression session on first use.
    fn ensure_session(&mut self) -> Result<(), String> {
        if self.session.is_some() {
            return Ok(());
        }
        if self.format.is_none() {
            self.format = Some(self.create_format_description()?);
        }
        let surface = self.surface.clone();
        let next_frame_id = Arc::clone(&self.next_frame_id);
        let decoded = Arc::clone(&self.decoded);
        let coded_size = Arc::clone(&self.coded_size);
        let snapshot = self.snapshot.clone();
        let error = Arc::clone(&self.error);
        let attributes = pixel_buffer_attributes();
        let session = DecompressionSession::new_with_image_buffer_attributes(
            self.format.as_ref().expect("format description"),
            Some(&attributes),
            move |frame| {
                if frame.status != 0 {
                    *error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(format!("VideoToolbox decode status {}", frame.status));
                    return;
                }
                let Some(buffer) = frame.image_buffer.as_ref() else {
                    return;
                };
                // SAFETY: VideoToolbox hands back a live, immutable CVPixelBuffer;
                // `from_raw` retains it and Rune keeps it alive until the GPU is done.
                let pixel_buffer = match unsafe { PixelBuffer::from_raw(buffer.as_ptr()) } {
                    Ok(pixel_buffer) => pixel_buffer,
                    Err(err) => {
                        *error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(format!("Rune rejected the decoded buffer: {err}"));
                        return;
                    }
                };
                if let Ok([w, h]) = pixel_buffer.size() {
                    let packed = (u64::from(w) << 32) | u64::from(h);
                    coded_size.store(packed, Ordering::Relaxed);
                }
                // SAFETY: `buffer` is valid for the duration of the VideoToolbox callback.
                if let Some(retained) = unsafe { RetainedPixelBuffer::retain(buffer.as_ptr()) } {
                    snapshot.set_macos(retained);
                }
                let id = next_frame_id.fetch_add(1, Ordering::Relaxed);
                match surface.push(pixel_buffer, id) {
                    Ok(()) => {
                        decoded.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(err) => {
                        *error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(format!("surface push failed: {err}"));
                    }
                }
            },
        )
        .map_err(|err| format!("VTDecompressionSessionCreate failed: {err}"))?;
        // Real-time mode tells VideoToolbox to output frames immediately
        // instead of buffering for quality/reordering. A remote screen is
        // live content: latency wins over the marginal compression gain.
        if let Err(err) = session.set_real_time(true) {
            eprintln!("farm-wall: VideoToolbox rejected real-time decode mode: {err}");
        }
        self.session = Some(session);
        Ok(())
    }

    /// Builds the `avc1`/`hvc1` format description from the cached parameter
    /// sets.
    fn create_format_description(&self) -> Result<CMFormatDescription, String> {
        match self.codec {
            VideoCodec::H264 => self.create_h264_format_description(),
            VideoCodec::Hevc => self.create_hevc_format_description(),
        }
    }

    fn create_h264_format_description(&self) -> Result<CMFormatDescription, String> {
        let sps = self.sps.as_ref().expect("SPS");
        let pps = self.pps.as_ref().expect("PPS");
        let pointers = [sps.as_ptr(), pps.as_ptr()];
        let sizes = [sps.len(), pps.len()];
        let mut format: apple_cf::raw::CMFormatDescriptionRef = ptr::null();
        // SAFETY: the parameter-set pointers stay valid for the call and the
        // out-pointer receives a +1 format description adopted below.
        let status = unsafe {
            apple_cf::raw::CMVideoFormatDescriptionCreateFromH264ParameterSets(
                apple_cf::raw::kCFAllocatorDefault,
                2,
                pointers.as_ptr(),
                sizes.as_ptr(),
                NAL_LENGTH_SIZE,
                &mut format,
            )
        };
        if status != 0 {
            return Err(format!(
                "CMVideoFormatDescriptionCreateFromH264ParameterSets failed: {status}"
            ));
        }
        // SAFETY: status == 0 means `format` is a +1 CMFormatDescriptionRef.
        unsafe { CMFormatDescription::from_raw(format.cast_mut().cast()) }
            .ok_or_else(|| "null H.264 format description".into())
    }

    fn create_hevc_format_description(&self) -> Result<CMFormatDescription, String> {
        let vps = self.vps.as_ref().expect("VPS");
        let sps = self.sps.as_ref().expect("SPS");
        let pps = self.pps.as_ref().expect("PPS");
        let pointers = [vps.as_ptr(), sps.as_ptr(), pps.as_ptr()];
        let sizes = [vps.len(), sps.len(), pps.len()];
        let mut format: apple_cf::raw::CMFormatDescriptionRef = ptr::null();
        // SAFETY: the parameter-set pointers stay valid for the call and the
        // out-pointer receives a +1 format description adopted below.
        let status = unsafe {
            apple_cf::raw::CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                apple_cf::raw::kCFAllocatorDefault,
                3,
                pointers.as_ptr(),
                sizes.as_ptr(),
                NAL_LENGTH_SIZE,
                ptr::null(),
                &mut format,
            )
        };
        if status != 0 {
            return Err(format!(
                "CMVideoFormatDescriptionCreateFromHEVCParameterSets failed: {status}"
            ));
        }
        // SAFETY: status == 0 means `format` is a +1 CMFormatDescriptionRef.
        unsafe { CMFormatDescription::from_raw(format.cast_mut().cast()) }
            .ok_or_else(|| "null HEVC format description".into())
    }
}

fn vt_codec(codec: VideoCodec) -> VtCodec {
    match codec {
        VideoCodec::H264 => VtCodec::H264,
        VideoCodec::Hevc => VtCodec::HEVC,
    }
}

/// Stores one parameter set, returning whether it changed.
fn changed(slot: &mut Option<Vec<u8>>, nal: &[u8]) -> bool {
    if slot.as_deref() == Some(nal) {
        return false;
    }
    *slot = Some(nal.to_vec());
    true
}

/// HEVC NAL type of one NAL unit (bits 1..=6 of the first byte).
fn hevc_nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|byte| (byte >> 1) & 0x3F)
}

/// Splits an Annex-B buffer into NAL units (start codes stripped). The
/// trailing unit is included: an access unit ends at the last NAL.
fn split_annexb_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
            let start = if i > 0 && stream[i - 1] == 0 {
                i - 1
            } else {
                i
            };
            starts.push((start, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::with_capacity(starts.len());
    for (index, &(_, payload)) in starts.iter().enumerate() {
        let end = starts
            .get(index + 1)
            .map_or(stream.len(), |&(next, _)| next);
        if payload < end {
            units.push(&stream[payload..end]);
        }
    }
    units
}

/// `kCFBooleanTrue` (apple-cf has no boolean wrapper).
struct TrueValue;

// SAFETY: `kCFBooleanTrue` is a live CFBoolean singleton.
unsafe impl AsCFType for TrueValue {
    fn as_ptr(&self) -> *mut c_void {
        // SAFETY: reading the framework constant pointer creates no reference
        // to the static.
        unsafe { apple_cf::raw::kCFBooleanTrue.cast_mut().cast() }
    }
}

/// Requests NV12, IOSurface-backed, Metal-compatible output so the buffers can
/// be imported into Rune without a copy.
fn pixel_buffer_attributes() -> CFDictionary {
    let pixel_format = CFNumber::from_u64(u64::from(PIXEL_FORMAT_420V));
    let iosurface = CFDictionary::from_pairs(&[]);
    let true_value = TrueValue;
    // SAFETY: reading framework constants creates no references to the statics.
    let pixel_format_key = unsafe {
        CFString::from_raw_borrowed(
            apple_cf::raw::kCVPixelBufferPixelFormatTypeKey
                .cast_mut()
                .cast(),
        )
    };
    let metal_key = unsafe {
        CFString::from_raw_borrowed(
            apple_cf::raw::kCVPixelBufferMetalCompatibilityKey
                .cast_mut()
                .cast(),
        )
    };
    let iosurface_key = unsafe {
        CFString::from_raw_borrowed(
            apple_cf::raw::kCVPixelBufferIOSurfacePropertiesKey
                .cast_mut()
                .cast(),
        )
    };
    let mut pairs: Vec<(&dyn AsCFType, &dyn AsCFType)> = Vec::new();
    if let Some(key) = &pixel_format_key {
        pairs.push((key, &pixel_format));
    }
    if let Some(key) = &metal_key {
        pairs.push((key, &true_value));
    }
    if let Some(key) = &iosurface_key {
        pairs.push((key, &iosurface));
    }
    CFDictionary::from_pairs(&pairs)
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

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_protocol::codec::find_nal_units;

    /// One second of 160x90 baseline H.264 (`tests/fixtures/sample.h264`,
    /// regenerated with:
    /// `ffmpeg -f lavfi -i testsrc2=size=160x90:rate=10 -t 1 -c:v libx264
    ///  -profile:v baseline -pix_fmt yuv420p -g 10 -f h264 sample.h264`).
    const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/sample.h264");

    /// One second of 160x90 HEVC (`tests/fixtures/sample.h265`, regenerated
    /// with: `ffmpeg -f lavfi -i testsrc2=size=160x90:rate=10 -t 1 -c:v libx265
    ///  -pix_fmt yuv420p -x265-params log-level=error -f hevc sample.h265`).
    const HEVC_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/sample.h265");

    /// Splits an Annex-B stream into NAL payloads (start codes removed).
    fn annexb_units(buf: &[u8]) -> Vec<&[u8]> {
        let mut units = Vec::new();
        let mut start = None;
        let mut i = 0;
        while i + 2 < buf.len() {
            if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
                if let Some(s) = start {
                    units.push(&buf[s..i]);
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

    /// Groups the fixture's NALs into Annex-B access units at picture (VCL)
    /// NALs; it has one slice per picture.
    fn hevc_access_units(buf: &[u8]) -> Vec<Vec<u8>> {
        let mut units = Vec::new();
        let mut current = Vec::new();
        for nal in split_annexb_units(buf) {
            current.extend_from_slice(&[0, 0, 0, 1]);
            current.extend_from_slice(nal);
            if hevc_nal_type(nal).is_some_and(|nal_type| nal_type < 32) {
                units.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            units.push(current);
        }
        units
    }

    #[test]
    fn decodes_an_annexb_fixture_into_the_surface() {
        if !Decoder::is_supported(VideoCodec::H264) {
            return; // no hardware H.264 decode on this machine
        }
        let units = annexb_units(FIXTURE);
        assert!(find_nal_units(FIXTURE).len() >= units.len());
        let surface = NativeSurface::new();
        let snapshot = FrameSnapshotSlot::new();
        let mut decoder =
            Decoder::new(surface, VideoCodec::H264, snapshot.clone()).expect("decoder");

        let mut pts_us = 0;
        for unit in units {
            decoder.push_nal(unit, pts_us);
            pts_us += 100_000;
            assert_eq!(decoder.take_error(), None);
        }
        assert!(decoder.decoded_frames() > 0, "frames reach the surface");
        let (w, h, rgba) = snapshot
            .snapshot_rgba(None)
            .expect("VideoToolbox H.264 snapshot RGBA");
        assert!(w > 0 && h > 0 && rgba.len() == (w * h * 4) as usize);
    }

    #[test]
    fn decodes_annexb_hevc_access_units_into_the_surface() {
        if !Decoder::is_supported(VideoCodec::Hevc) {
            return; // no hardware HEVC decode on this machine
        }
        let units = hevc_access_units(HEVC_FIXTURE);
        assert!(units.len() >= 10, "one access unit per fixture picture");
        let surface = NativeSurface::new();
        let snapshot = FrameSnapshotSlot::new();
        let mut decoder =
            Decoder::new(surface, VideoCodec::Hevc, snapshot.clone()).expect("decoder");

        let mut pts_us = 0;
        for unit in units {
            decoder.push_nal(&unit, pts_us);
            pts_us += 100_000;
            assert_eq!(decoder.take_error(), None);
        }
        assert!(decoder.decoded_frames() > 0, "frames reach the surface");
        let (w, h, rgba) = snapshot
            .snapshot_rgba(None)
            .expect("VideoToolbox HEVC snapshot RGBA");
        assert!(w > 0 && h > 0 && rgba.len() == (w * h * 4) as usize);
    }
}
