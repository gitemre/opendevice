//! Client-side screenshot capture (NV12 → cropped RGBA8 → PNG) and
//! zero-overhead Annex-B video recording with optional lossless MP4 remux.
//!
//! Because both run directly in `farm-wall`, they work identically across local
//! USB devices, company LAN devices, E2EE Relay sessions, and Direct P2P QUIC.

use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use chrono::Local;
use flate2::{Compression, write::ZlibEncoder};

use crate::decode::VideoCodec;

/// Converts a bi-planar NV12 frame into tightly packed cropped RGBA8 pixels
/// (`crop_w × crop_h`, eliminating right/bottom encoder alignment padding).
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_rgba8(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    coded_w: usize,
    coded_h: usize,
    crop_w: usize,
    crop_h: usize,
    full_range: bool,
) -> Option<(u32, u32, Vec<u8>)> {
    let w = crop_w.min(coded_w);
    let h = crop_h.min(coded_h);
    if w == 0 || h == 0 || y_stride < w || uv_stride < w {
        return None;
    }
    if y_plane.len() < (h - 1) * y_stride + w {
        return None;
    }
    let uv_rows = h.div_ceil(2);
    let uv_cols = (w + 1) & !1;
    if uv_plane.len() < (uv_rows.saturating_sub(1)) * uv_stride + uv_cols.min(uv_stride) {
        return None;
    }

    let mut rgba = vec![0u8; w * h * 4];
    for row in 0..h {
        let y_row = &y_plane[row * y_stride..row * y_stride + w];
        let uv_row_idx = (row >> 1) * uv_stride;
        let uv_row = &uv_plane[uv_row_idx..];
        let dst_row = &mut rgba[row * w * 4..(row + 1) * w * 4];
        for (col, &y_byte) in y_row.iter().enumerate() {
            let y_raw = i32::from(y_byte);
            let uv_idx = (col & !1).min(uv_row.len().saturating_sub(2));
            let cb = i32::from(uv_row[uv_idx]) - 128;
            let cr = i32::from(uv_row[uv_idx + 1]) - 128;

            let (r, g, b) = if full_range {
                // Full-range BT.709 / JPEG-style conversion.
                let y = y_raw * 256;
                let r = (y + 359 * cr + 128) >> 8;
                let g = (y - 88 * cb - 183 * cr + 128) >> 8;
                let b = (y + 454 * cb + 128) >> 8;
                (r, g, b)
            } else {
                // Video-range BT.709 (CoreVideo '420v').
                let c = (y_raw - 16).max(0) * 298;
                let r = (c + 459 * cr + 128) >> 8;
                let g = (c - 55 * cb - 136 * cr + 128) >> 8;
                let b = (c + 541 * cb + 128) >> 8;
                (r, g, b)
            };

            let o = col * 4;
            dst_row[o] = r.clamp(0, 255) as u8;
            dst_row[o + 1] = g.clamp(0, 255) as u8;
            dst_row[o + 2] = b.clamp(0, 255) as u8;
            dst_row[o + 3] = 255;
        }
    }
    Some((w as u32, h as u32, rgba))
}

/// Encodes tightly packed `width × height` RGBA8 pixels as a standard PNG file.
pub fn encode_png_rgba8(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "screenshot dimensions overflow".to_string())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err("invalid RGBA8 buffer for PNG encoding".to_string());
    }

    let row_bytes = width as usize * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for row in 0..height as usize {
        raw.push(0); // Filter type 0 (None)
        raw.extend_from_slice(&rgba[row * row_bytes..(row + 1) * row_bytes]);
    }

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&raw)
        .map_err(|e| format!("zlib write failed: {e}"))?;
    let idat = encoder
        .finish()
        .map_err(|e| format!("zlib finish failed: {e}"))?;

    let mut png = Vec::with_capacity(64 + idat.len());
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit depth
    ihdr[9] = 6; // RGBA color type
    ihdr[10] = 0; // Deflate compression
    ihdr[11] = 0; // Adaptive filtering
    ihdr[12] = 0; // No interlace
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &idat);
    write_png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = png_crc32(chunk_type, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn png_crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Sanitizes a device display name into a clean cross-platform filename stem.
pub fn sanitize_stem(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 32 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "Device".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Preferred directory for saved screenshots and recordings (`~/Desktop` if
/// present, otherwise `~/Downloads` or a temp fallback).
pub fn captures_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    if let Some(home) = home {
        let desktop = home.join("Desktop");
        if desktop.is_dir() {
            return desktop;
        }
        let downloads = home.join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
        return home;
    }
    std::env::temp_dir()
}

/// Builds a timestamped capture file path (`OpenDevice-<name>-YYYYMMDD-HHMMSS.<ext>`).
pub fn capture_path(device_name: &str, ext: &str) -> PathBuf {
    let ts = Local::now().format("%Y%m%d-%H%M%S");
    let stem = sanitize_stem(device_name);
    captures_dir().join(format!("OpenDevice-{stem}-{ts}.{ext}"))
}

/// Writes PNG bytes to a timestamped path and returns the saved path.
pub fn save_png(device_name: &str, png: &[u8]) -> Result<PathBuf, String> {
    let path = capture_path(device_name, "png");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&path, png).map_err(|e| format!("failed to save screenshot: {e}"))?;
    Ok(path)
}

// One shared budget for all tiles, including queued BufWriter bytes. Rescan
// on the next session after all writers finish so moving a video frees space.
const VIDEO_LIMIT: u64 = 1024 * 1024 * 1024;
static CURRENT_BUDGET: Mutex<Weak<AtomicU64>> = Mutex::new(Weak::new());

fn remaining_bytes(dir: &Path) -> std::io::Result<u64> {
    let mut left = VIDEO_LIMIT;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.starts_with("OpenDevice-"))
            && matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("h264" | "h265" | "mp4")
            )
            && entry.file_type()?.is_file()
        {
            left = left.saturating_sub(entry.metadata()?.len());
        }
    }
    Ok(left)
}

fn shared_budget(dir: &Path) -> Result<Arc<AtomicU64>, String> {
    let mut current = CURRENT_BUDGET
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let budget = match current.upgrade() {
        Some(value) => value,
        None => {
            let left =
                remaining_bytes(dir).map_err(|e| format!("Cannot check recording storage: {e}"))?;
            let budget = Arc::new(AtomicU64::new(left));
            *current = Arc::downgrade(&budget);
            budget
        }
    };
    if budget.load(Ordering::Relaxed) == 0 {
        return Err("1 GB recording limit reached. Move or delete a saved video first.".into());
    }
    Ok(budget)
}

fn reserve(budget: &AtomicU64, bytes: u64) -> bool {
    let mut left = budget.load(Ordering::Relaxed);
    while let Some(after) = left.checked_sub(bytes) {
        match budget.compare_exchange_weak(left, after, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(current) => left = current,
        }
    }
    false
}

/// Active client-side Annex-B video recording for one tile.
pub struct ActiveRecorder {
    raw_path: PathBuf,
    codec: VideoCodec,
    started_at: Instant,
    writer: BufWriter<File>,
    awaiting_keyframe: bool,
    pending_sps: Option<Vec<u8>>,
    pending_pps: Option<Vec<u8>>,
    frames: u64,
    bytes: u64,
    budget: Arc<AtomicU64>,
    pub(crate) stop_reason: Option<&'static str>,
}

/// Completed recording metadata returned after stopping and optional remux.
#[derive(Clone, Debug)]
pub struct FinishedRecording {
    pub path: PathBuf,
    pub duration_secs: f32,
    pub frames: u64,
}

impl ActiveRecorder {
    /// Starts a new Annex-B recording file for `device_name` and `codec`.
    pub fn start(device_name: &str, codec: VideoCodec) -> Result<Self, String> {
        let ext = match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "h265",
        };
        let raw_path = capture_path(device_name, ext);
        if let Some(parent) = raw_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let budget = shared_budget(raw_path.parent().ok_or("Invalid video directory")?)?;
        if raw_path.with_extension("mp4").exists() {
            return Err("Recording already exists. Try again in a second.".into());
        }
        let file =
            File::create_new(&raw_path).map_err(|e| format!("create recording file: {e}"))?;
        Ok(Self {
            raw_path,
            codec,
            started_at: Instant::now(),
            writer: BufWriter::new(file),
            awaiting_keyframe: true,
            pending_sps: None,
            pending_pps: None,
            frames: 0,
            bytes: 0,
            budget,
            stop_reason: None,
        })
    }

    /// Seeds cached H.264 SPS/PPS parameter sets so mid-stream recordings
    /// (such as scrcpy streams that only send SPS/PPS at startup) always begin
    /// with decodable codec configuration before the first IDR keyframe.
    pub fn seed_h264_params(&mut self, sps: Option<Vec<u8>>, pps: Option<Vec<u8>>) {
        if let Some(sps) = sps {
            self.pending_sps = Some(sps);
        }
        if let Some(pps) = pps {
            self.pending_pps = Some(pps);
        }
    }

    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    pub fn stopped(&self) -> bool {
        self.stop_reason.is_some()
    }

    fn write_annexb_nal(&mut self, data: &[u8]) -> bool {
        let has_start = data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]);
        let size = data.len() as u64 + if has_start { 0 } else { 4 };
        if self.stopped() {
            return false;
        }
        if !reserve(&self.budget, size) {
            self.stop_reason = Some("1 GB recording limit reached.");
            return false;
        }
        if (!has_start && self.writer.write_all(&[0, 0, 0, 1]).is_err())
            || self.writer.write_all(data).is_err()
        {
            self.stop_reason = Some("Video write failed.");
            return false;
        }
        self.bytes += size;
        if self.budget.load(Ordering::Relaxed) == 0 {
            self.stop_reason = Some("1 GB recording limit reached.");
        }
        true
    }

    /// Writes one video NAL/access unit to the recording (waiting for the first
    /// keyframe so playback starts cleanly from frame 0, with cached H.264
    /// SPS/PPS prepended immediately before the opening IDR).
    pub fn write_nal(&mut self, data: &[u8], is_keyframe: bool) {
        if self.stopped() || data.is_empty() {
            return;
        }
        let has_start = data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]);
        let nal_type = if !has_start && matches!(self.codec, VideoCodec::H264) {
            Some(data[0] & 0x1F)
        } else {
            None
        };
        if self.awaiting_keyframe {
            match nal_type {
                Some(7) => {
                    self.pending_sps = Some(data.to_vec());
                    return;
                }
                Some(8) => {
                    self.pending_pps = Some(data.to_vec());
                    return;
                }
                _ => {}
            }
            if !is_keyframe {
                return;
            }
            self.awaiting_keyframe = false;
            if matches!(self.codec, VideoCodec::H264) {
                if let Some(sps) = self.pending_sps.take() {
                    let _ = self.write_annexb_nal(&sps);
                }
                if let Some(pps) = self.pending_pps.take() {
                    let _ = self.write_annexb_nal(&pps);
                }
            }
        }
        if !self.write_annexb_nal(data) {
            return;
        }
        if !matches!(nal_type, Some(7 | 8)) {
            self.frames = self.frames.saturating_add(1);
        }
    }

    /// Flushes and closes the recording, removing empty files or losslessly
    /// remuxing into `.mp4` when `ffmpeg` is available.
    pub fn finish(mut self) -> Result<FinishedRecording, String> {
        self.writer
            .flush()
            .map_err(|e| format!("Saving recording failed: {e}"))?;
        drop(self.writer);
        let duration_secs = self.started_at.elapsed().as_secs_f32();
        if self.frames == 0 || self.bytes == 0 {
            if fs::remove_file(&self.raw_path).is_ok() {
                self.budget.fetch_add(self.bytes, Ordering::Relaxed);
            }
            if let Some(reason) = self.stop_reason {
                return Err(reason.into());
            }
            return Err("recording stopped before a keyframe arrived".to_string());
        }
        let final_path =
            try_remux_mp4(&self.raw_path, self.codec, &self.budget).unwrap_or(self.raw_path);
        Ok(FinishedRecording {
            path: final_path,
            duration_secs,
            frames: self.frames,
        })
    }
}

/// Locates `ffmpeg` even when launched from a macOS `.app` bundle or Windows
/// GUI where Homebrew/WinGet directories are absent from `PATH`.
pub(crate) fn find_ffmpeg() -> PathBuf {
    if let Ok(explicit) = std::env::var("OPENDEVICE_FFMPEG") {
        let path = PathBuf::from(explicit.trim());
        if path.is_file() {
            return path;
        }
    }
    let bin = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for candidate in [
            "/opt/homebrew/bin/ffmpeg",
            "/usr/local/bin/ffmpeg",
            "/opt/local/bin/ffmpeg",
        ] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return p;
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let winget = PathBuf::from(local)
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join("ffmpeg.exe");
            if winget.is_file() {
                return winget;
            }
        }
        for candidate in [
            r"C:\ProgramData\chocolatey\bin\ffmpeg.exe",
            r"C:\ffmpeg\bin\ffmpeg.exe",
        ] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return p;
            }
        }
    }
    PathBuf::from(bin)
}

fn try_remux_mp4(raw_path: &Path, codec: VideoCodec, budget: &AtomicU64) -> Option<PathBuf> {
    // Keep the playable Annex-B file if a second copy cannot fit while remuxing.
    let raw_len = raw_path.metadata().ok()?.len();
    let room = raw_len + raw_len / 10 + 1024 * 1024;
    if budget.load(Ordering::Relaxed) < room {
        return None;
    }
    let mp4_path = raw_path.with_extension("mp4");
    let fmt = match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
    };
    let mut cmd = Command::new(find_ffmpeg());
    cmd.args(["-n", "-loglevel", "error", "-f", fmt, "-i"])
        .arg(raw_path)
        .args(["-c", "copy", "-movflags", "+faststart"])
        .arg("-fs")
        .arg(room.to_string())
        .arg(&mp4_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    if mp4_path.exists() || !reserve(budget, room) {
        return None;
    }
    let success = cmd.status().is_ok_and(|status| status.success());
    let written = mp4_path.metadata().map_or(0, |m| m.len());
    if success && written > 0 && written < room && fs::remove_file(raw_path).is_ok() {
        budget.fetch_add(room - written + raw_len, Ordering::Relaxed);
        Some(mp4_path)
    } else {
        if written == 0 || fs::remove_file(&mp4_path).is_ok() {
            budget.fetch_add(room, Ordering::Relaxed);
        }
        None
    }
}

/// Splits clipboard text into protocol-safe UTF-8 chunks (`<= 512` bytes each)
/// while stripping control characters other than newline/tab.
pub fn sanitize_clipboard_chunks(raw: &str) -> Vec<String> {
    const MAX_CHUNK: usize = 512;
    let cleaned: String = raw
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect();
    if cleaned.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for ch in cleaned.chars() {
        if current.len() + ch.len_utf8() > MAX_CHUNK && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_crops_right_and_bottom_padding_and_encodes_valid_png() {
        // 4x4 coded NV12 buffer (neutral grey Y=128, Cb=128, Cr=128), cropped to 3x2.
        let y = vec![128u8; 4 * 4];
        let uv = vec![128u8; 4 * 2];
        let (w, h, rgba) = nv12_to_rgba8(&y, 4, &uv, 4, 4, 4, 3, 2, true).expect("convert");
        assert_eq!((w, h), (3, 2));
        assert_eq!(rgba.len(), 3 * 2 * 4);
        assert_eq!(rgba[3], 255);

        let png = encode_png_rgba8(w, h, &rgba).expect("encode png");
        assert_eq!(&png[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes([png[16], png[17], png[18], png[19]]), 3);
        assert_eq!(u32::from_be_bytes([png[20], png[21], png[22], png[23]]), 2);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn clipboard_chunks_respect_512_byte_utf8_boundaries() {
        let text = "Merhaba 🌍 ".repeat(80);
        let chunks = sanitize_clipboard_chunks(&text);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(chunk.len() <= 512);
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn sanitize_stem_handles_unicode_and_symbols() {
        assert_eq!(sanitize_stem("Test iPhone's"), "Test-iPhone-s");
        assert_eq!(sanitize_stem("!!!"), "Device");
    }

    #[test]
    fn recorder_prepends_seeded_h264_sps_and_pps_before_opening_idr() {
        let dir = std::env::temp_dir().join(format!("opendevice-rec-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let raw_path = dir.join("seeded.h264");
        let file = File::create(&raw_path).expect("create temp h264");
        let mut rec = ActiveRecorder {
            raw_path: raw_path.clone(),
            codec: VideoCodec::H264,
            started_at: Instant::now(),
            writer: BufWriter::new(file),
            awaiting_keyframe: true,
            pending_sps: None,
            pending_pps: None,
            frames: 0,
            bytes: 0,
            budget: Arc::new(AtomicU64::new(25)),
            stop_reason: None,
        };
        rec.seed_h264_params(Some(vec![0x67, 0x42, 0x00]), Some(vec![0x68, 0xCE]));
        // Delta frame before first IDR is dropped.
        rec.write_nal(&[0x41, 0x9A], false);
        assert_eq!(rec.frames, 0);
        // Opening IDR flushes seeded SPS + PPS + IDR.
        rec.write_nal(&[0x65, 0x88], true);
        rec.write_nal(&[0x41, 0x9B], false);
        assert_eq!(rec.bytes, 25);
        assert!(rec.stopped());
        rec.write_nal(&[0x41, 0x9C], false);
        rec.writer.flush().unwrap();
        drop(rec.writer);

        let bytes = fs::read(&raw_path).expect("read seeded h264");
        assert_eq!(
            bytes,
            vec![
                0, 0, 0, 1, 0x67, 0x42, 0x00, // SPS
                0, 0, 0, 1, 0x68, 0xCE, // PPS
                0, 0, 0, 1, 0x65, 0x88, // IDR
                0, 0, 0, 1, 0x41, 0x9B, // P-frame
            ]
        );
        let _ = fs::remove_file(&raw_path);
        let _ = fs::remove_dir(&dir);
    }
}

#[cfg(test)]
mod quota_tests {
    use super::*;
    #[test]
    fn oversized_nal_never_leaves_a_partial_start_code() {
        let raw_path =
            std::env::temp_dir().join(format!("farm-boundary-{}.h264", std::process::id()));
        let mut rec = ActiveRecorder {
            writer: BufWriter::new(File::create_new(&raw_path).unwrap()),
            raw_path: raw_path.clone(),
            codec: VideoCodec::H264,
            started_at: Instant::now(),
            awaiting_keyframe: true,
            pending_sps: None,
            pending_pps: None,
            frames: 0,
            bytes: 0,
            budget: Arc::new(AtomicU64::new(10)),
            stop_reason: None,
        };
        rec.write_nal(&[0x65, 0x88], true);
        rec.write_nal(&[0x41, 0x89], false);
        assert_eq!(rec.stop_reason, Some("1 GB recording limit reached."));
        let saved = rec.finish().unwrap();
        assert_eq!(saved.frames, 1);
        assert_eq!(fs::read(&saved.path).unwrap(), [0, 0, 0, 1, 0x65, 0x88]);
        fs::remove_file(saved.path).unwrap();
    }

    #[test]
    fn quota_counts_only_app_videos_and_rejects_overshoot() {
        let dir = std::env::temp_dir().join(format!("farm-budget-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        for name in [
            "OpenDevice-one.h265",
            "OpenDevice-two.mp4",
            "OpenDevice-three.h264",
            "other.mp4",
            "OpenDevice-shot.png",
        ] {
            fs::write(dir.join(name), [0; 10]).unwrap();
        }
        assert_eq!(remaining_bytes(&dir).unwrap(), VIDEO_LIMIT - 30);
        let first = shared_budget(&dir).unwrap();
        let second = shared_budget(&dir).unwrap();
        assert!(reserve(&first, VIDEO_LIMIT - 34));
        assert!(!reserve(&second, 5));
        assert!(reserve(&second, 4));
        assert!(shared_budget(&dir).is_err());
        for entry in fs::read_dir(&dir).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        fs::remove_dir(&dir).unwrap();
    }
}
