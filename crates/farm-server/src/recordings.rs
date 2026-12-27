//! Per-session Annex-B recordings on disk.
//!
//! A recording is one `.h264` file per viewer session. Only video NALs that
//! were sent to the viewer are written, each with a 4-byte start code, so the
//! result plays in VLC/ffmpeg without remuxing.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::UNIX_EPOCH,
};

use device_farm_protocol::frame::VideoNal;
use serde::{Deserialize, Serialize};
use tokio::{
    fs::{File, OpenOptions},
    io::AsyncWriteExt,
    sync::mpsc,
    task::JoinHandle,
};

/// Frames buffered between the video loop and the recording disk writer.
pub const RECORDING_QUEUE: usize = 256;

/// A recording library rooted at one directory.
#[derive(Debug, Clone)]
pub struct RecordingStore {
    dir: PathBuf,
    max_bytes: Option<u64>,
    active: Arc<Mutex<HashSet<String>>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordingInfo {
    pub id: String,
    pub size_bytes: u64,
    pub modified_ms: i64,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
}

/// Sidecar written next to `<session>.h264` or `<session>.h265`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingMeta {
    pub device_id: String,
    pub device_name: String,
    pub session_id: String,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
}

fn extension_for_codec(codec: Option<&str>) -> &'static str {
    if codec == Some("hevc") {
        "h265"
    } else {
        "h264"
    }
}

fn codec_from_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "h264" => Some("h264"),
        "h265" => Some("hevc"),
        _ => None,
    }
}

impl RecordingStore {
    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn read_meta(&self, id: &str) -> Option<RecordingMeta> {
        match std::fs::read_to_string(self.meta_path(id)) {
            Ok(json) => match serde_json::from_str(&json) {
                Ok(meta) => Some(meta),
                Err(err) => {
                    tracing::debug!(%err, %id, "invalid recording sidecar");
                    None
                }
            },
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                tracing::debug!(%err, %id, "failed to read recording sidecar");
                None
            }
            Err(_) => None,
        }
    }
}

impl RecordingStore {
    /// Create the directory if needed (no retention limit).
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<Self> {
        Self::with_max_bytes(dir, None)
    }

    /// Create the directory with an optional total-byte budget.
    pub fn with_max_bytes(dir: impl Into<PathBuf>, max_bytes: Option<u64>) -> io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            max_bytes: max_bytes.filter(|bytes| *bytes > 0),
            active: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Open a new recording for `session_id` and write its metadata sidecar.
    pub async fn create(&self, session_id: &str, meta: &RecordingMeta) -> io::Result<Recording> {
        let id = validate_id(session_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unsafe session id"))?;
        let ext = extension_for_codec(meta.codec.as_deref());
        let path = self.dir.join(format!("{id}.{ext}"));
        // create_new also refuses to follow a pre-existing symlink.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await?;

        let meta_path = self.meta_path(id);
        if let Err(err) = write_meta(&meta_path, meta).await {
            tracing::warn!(%err, id, "failed to write recording metadata");
        }

        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_string());
        Ok(Recording {
            file,
            path,
            meta_path,
            id: id.to_string(),
            active: self.active.clone(),
            bytes: 0,
        })
    }

    /// Whether `id` is currently being written (DELETE must reject it).
    pub fn is_active(&self, id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(id)
    }

    /// All recordings, newest first.
    pub fn list(&self) -> Vec<RecordingInfo> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            tracing::warn!(dir = %self.dir.display(), "failed to read recordings directory");
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            let Some(ext_codec) = codec_from_extension(ext) else {
                continue;
            };
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if validate_id(id).is_none() {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            // Never list directories, symlinks, or empty/in-progress files.
            if !metadata.is_file() || metadata.len() == 0 {
                continue;
            }
            let modified_ms = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis() as i64)
                .unwrap_or(0);
            let meta = self.read_meta(id);
            out.push(RecordingInfo {
                id: id.to_string(),
                size_bytes: metadata.len(),
                modified_ms,
                device_id: meta.as_ref().map(|meta| meta.device_id.clone()),
                device_name: meta.as_ref().map(|meta| meta.device_name.clone()),
                started_at: meta.as_ref().map(|meta| meta.started_at),
                codec: meta
                    .as_ref()
                    .and_then(|meta| meta.codec.clone())
                    .or_else(|| Some(ext_codec.to_string())),
            });
        }
        out.sort_by(|a, b| {
            b.modified_ms
                .cmp(&a.modified_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    /// Delete oldest recordings until the configured budget is met.
    /// Startup-only by design, so active sessions are never touched.
    pub fn prune(&self) -> io::Result<usize> {
        let Some(max_bytes) = self.max_bytes else {
            return Ok(0);
        };

        let mut entries = self.list();
        let mut total: u64 = entries.iter().map(|entry| entry.size_bytes).sum();
        let mut removed = 0;

        while total > max_bytes {
            let Some(entry) = entries.pop() else {
                break;
            };
            let ext = extension_for_codec(entry.codec.as_deref());
            let video = self.dir.join(format!("{}.{ext}", entry.id));
            match std::fs::remove_file(&video) {
                Ok(()) => {
                    total = total.saturating_sub(entry.size_bytes);
                    let _ = std::fs::remove_file(self.meta_path(&entry.id));
                    removed += 1;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    // The file vanished between listing and pruning; it no
                    // longer consumes budget, but its sidecar may remain.
                    total = total.saturating_sub(entry.size_bytes);
                    let _ = std::fs::remove_file(self.meta_path(&entry.id));
                }
                Err(err) => {
                    tracing::warn!(%err, id = %entry.id, "failed to prune recording");
                    break;
                }
            }
        }
        Ok(removed)
    }

    /// Delete a recording and its sidecar. Returns whether a video existed.
    pub fn delete(&self, id: &str) -> io::Result<bool> {
        let Some(id) = validate_id(id) else {
            return Ok(false);
        };
        if self.is_active(id) {
            return Ok(false);
        }
        let mut existed = false;
        for ext in ["h264", "h265"] {
            let video = self.dir.join(format!("{id}.{ext}"));
            match std::fs::remove_file(&video) {
                Ok(()) => existed = true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        let _ = std::fs::remove_file(self.meta_path(id));
        Ok(existed)
    }

    /// Remove sidecars that have no matching `.h264` (startup hygiene).
    pub fn cleanup_orphans(&self) -> io::Result<usize> {
        let entries = std::fs::read_dir(&self.dir)?;
        let mut removed = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if validate_id(id).is_none() {
                continue;
            }
            let has_video = self.dir.join(format!("{id}.h264")).exists()
                || self.dir.join(format!("{id}.h265")).exists();
            if !has_video && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Resolve a safe recording id to an existing `.h264` or `.h265` file.
    pub fn path_for(&self, id: &str) -> Option<PathBuf> {
        let id = validate_id(id)?;
        for ext in ["h264", "h265"] {
            let path = self.dir.join(format!("{id}.{ext}"));
            if let Ok(metadata) = std::fs::symlink_metadata(&path)
                && metadata.is_file()
                && metadata.len() > 0
            {
                return Some(path);
            }
        }
        None
    }
}

/// A file being written for one viewer session.
#[derive(Debug)]
pub struct Recording {
    file: File,
    path: PathBuf,
    meta_path: PathBuf,
    id: String,
    active: Arc<Mutex<HashSet<String>>>,
    bytes: u64,
}

impl Recording {
    /// Append one NAL or Annex-B access unit (single write, no partial tail).
    pub async fn write_nal(&mut self, nal: &VideoNal) -> io::Result<()> {
        if nal.data.starts_with(&[0, 0, 1]) || nal.data.starts_with(&[0, 0, 0, 1]) {
            self.file.write_all(&nal.data).await?;
            self.bytes += nal.data.len() as u64;
        } else {
            let mut buffer = Vec::with_capacity(4 + nal.data.len());
            buffer.extend_from_slice(&[0, 0, 0, 1]);
            buffer.extend_from_slice(&nal.data);
            self.file.write_all(&buffer).await?;
            self.bytes += buffer.len() as u64;
        }
        Ok(())
    }

    pub async fn flush(&mut self) -> io::Result<()> {
        self.file.flush().await
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.id);
        // Do not leave empty/undecodable stubs in the library.
        if self.bytes == 0 {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(&self.meta_path);
        }
    }
}

/// Handle to a background recording writer. The video loop never awaits disk
/// I/O; `try_write` drops the recording if the queue is full.
pub struct RecordingHandle {
    tx: mpsc::Sender<VideoNal>,
    task: JoinHandle<()>,
}

impl RecordingHandle {
    pub fn spawn(recording: Recording, capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        let task = tokio::spawn(write_loop(recording, rx));
        Self { tx, task }
    }

    /// Queue a NAL after it was successfully sent to the viewer.
    pub fn try_write(&self, nal: &VideoNal) -> bool {
        self.tx.try_send(nal.clone()).is_ok()
    }

    /// Stop accepting frames, drain, and flush the file.
    pub async fn close(self) {
        drop(self.tx);
        let _ = self.task.await;
    }
}

async fn write_loop(mut recording: Recording, mut rx: mpsc::Receiver<VideoNal>) {
    while let Some(nal) = rx.recv().await {
        if let Err(err) = recording.write_nal(&nal).await {
            tracing::warn!(%err, "recording write failed");
            break;
        }
    }
    if let Err(err) = recording.flush().await {
        tracing::warn!(%err, "recording flush failed");
    }
}

async fn write_meta(path: &Path, meta: &RecordingMeta) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(meta)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    file.write_all(&json).await?;
    file.flush().await
}

/// Session ids are UUID-like; reject separators and dots.
fn validate_id(id: &str) -> Option<&str> {
    (!id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
    .then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (RecordingStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("landevicefarm-rec-{}", uuid::Uuid::new_v4()));
        let store = RecordingStore::new(&dir).unwrap();
        (store, dir)
    }

    fn meta(id: &str) -> RecordingMeta {
        RecordingMeta {
            device_id: "pixel-8".to_string(),
            device_name: "Pixel 8 Pro".to_string(),
            session_id: id.to_string(),
            started_at: 1_700_000_000_000,
            codec: None,
        }
    }

    #[test]
    fn rejects_unsafe_ids() {
        let (store, dir) = temp_store();
        for id in ["../x", "a/b", "a.b", "", "a b"] {
            assert!(store.path_for(id).is_none(), "accepted {id:?}");
        }
        assert!(
            store
                .path_for("123e4567-e89b-12d3-a456-426614174000")
                .is_none()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn writes_annexb_and_lists() {
        let (store, dir) = temp_store();
        let mut recording = store.create("session-1", &meta("session-1")).await.unwrap();
        recording
            .write_nal(&VideoNal {
                data: vec![0x67, 0x42, 0x01],
                pts_us: 0,
                is_keyframe: false,
            })
            .await
            .unwrap();
        recording
            .write_nal(&VideoNal {
                data: vec![0x65, 0x88],
                pts_us: 10,
                is_keyframe: true,
            })
            .await
            .unwrap();
        // tokio::fs writes are queued to the blocking pool; flush before
        // reading. Production does this in RecordingHandle::close.
        recording.flush().await.unwrap();
        drop(recording);

        let bytes = std::fs::read(dir.join("session-1.h264")).unwrap();
        assert_eq!(
            bytes,
            vec![0, 0, 0, 1, 0x67, 0x42, 0x01, 0, 0, 0, 1, 0x65, 0x88]
        );

        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "session-1");
        assert_eq!(list[0].device_id.as_deref(), Some("pixel-8"));
        assert_eq!(list[0].device_name.as_deref(), Some("Pixel 8 Pro"));
        assert_eq!(list[0].started_at, Some(1_700_000_000_000));
        assert!(list[0].size_bytes > 0);
        assert!(store.path_for("session-1").is_some());
        assert!(dir.join("session-1.json").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    fn set_mtime(path: &Path, seconds: u64) {
        use std::time::{Duration, SystemTime};
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
        )
        .unwrap();
    }

    async fn write_recording(store: &RecordingStore, id: &str) {
        let mut recording = store.create(id, &meta(id)).await.unwrap();
        recording
            .write_nal(&VideoNal {
                data: vec![0x65, 0x88],
                pts_us: 0,
                is_keyframe: true,
            })
            .await
            .unwrap();
        recording.flush().await.unwrap();
        drop(recording);
    }

    #[tokio::test]
    async fn prune_removes_oldest_pairs_until_under_budget() {
        let dir = std::env::temp_dir().join(format!("landevicefarm-rec-{}", uuid::Uuid::new_v4()));
        let store = RecordingStore::with_max_bytes(&dir, Some(6)).unwrap();
        write_recording(&store, "old").await;
        write_recording(&store, "new").await;
        set_mtime(&dir.join("old.h264"), 100);
        set_mtime(&dir.join("new.h264"), 200);

        assert_eq!(store.prune().unwrap(), 1);
        assert!(!dir.join("old.h264").exists());
        assert!(!dir.join("old.json").exists());
        assert!(dir.join("new.h264").exists());
        assert!(dir.join("new.json").exists());

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn no_budget_or_under_budget_keeps_all() {
        let dir = std::env::temp_dir().join(format!("landevicefarm-rec-{}", uuid::Uuid::new_v4()));
        let store = RecordingStore::new(&dir).unwrap();
        write_recording(&store, "a").await;
        write_recording(&store, "b").await;
        assert_eq!(store.prune().unwrap(), 0);
        assert!(dir.join("a.h264").exists());
        assert!(dir.join("b.h264").exists());

        let budgeted = RecordingStore::with_max_bytes(&dir, Some(1024)).unwrap();
        assert_eq!(budgeted.prune().unwrap(), 0);
        assert!(dir.join("a.h264").exists());
        assert!(dir.join("b.h264").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn zero_budget_disables_pruning() {
        let dir = std::env::temp_dir().join(format!("landevicefarm-rec-{}", uuid::Uuid::new_v4()));
        let store = RecordingStore::with_max_bytes(&dir, Some(0)).unwrap();
        write_recording(&store, "a").await;
        write_recording(&store, "b").await;
        assert_eq!(store.prune().unwrap(), 0);
        assert!(dir.join("a.h264").exists());
        assert!(dir.join("b.h264").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn active_recording_cannot_be_deleted() {
        let (store, dir) = temp_store();
        let recording = store.create("active", &meta("active")).await.unwrap();
        assert!(store.is_active("active"));
        assert!(!store.delete("active").unwrap());
        assert!(dir.join("active.h264").exists());
        drop(recording);
        assert!(!store.is_active("active"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn delete_removes_video_and_sidecar() {
        let (store, dir) = temp_store();
        write_recording(&store, "sess-del").await;
        assert!(dir.join("sess-del.h264").exists());
        assert!(dir.join("sess-del.json").exists());

        assert!(store.delete("sess-del").unwrap());
        assert!(!dir.join("sess-del.h264").exists());
        assert!(!dir.join("sess-del.json").exists());
        assert!(!store.delete("sess-del").unwrap());
        assert!(!store.delete("../x").unwrap());

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn cleanup_orphans_keeps_valid_pairs() {
        let (store, dir) = temp_store();
        write_recording(&store, "valid").await;
        std::fs::write(dir.join("orphan.json"), b"{}").unwrap();
        std::fs::write(dir.join("invalid name.json"), b"{}").unwrap();

        assert_eq!(store.cleanup_orphans().unwrap(), 1);
        assert!(dir.join("valid.json").exists());
        assert!(!dir.join("orphan.json").exists());
        assert!(dir.join("invalid name.json").exists());

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn list_tolerates_missing_or_corrupt_sidecars() {
        let (store, dir) = temp_store();
        let mut recording = store.create("session-2", &meta("session-2")).await.unwrap();
        recording
            .write_nal(&VideoNal {
                data: vec![0x65, 0x88],
                pts_us: 0,
                is_keyframe: true,
            })
            .await
            .unwrap();
        recording.flush().await.unwrap();
        drop(recording);

        std::fs::remove_file(dir.join("session-2.json")).unwrap();
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].device_name, None);

        std::fs::write(dir.join("session-2.json"), b"not json").unwrap();
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].device_id, None);

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn empty_recording_is_removed_on_drop() {
        let (store, dir) = temp_store();
        let recording = store.create("empty", &meta("empty")).await.unwrap();
        drop(recording);
        assert!(!dir.join("empty.h264").exists());
        assert!(!dir.join("empty.json").exists());
        std::fs::remove_dir_all(dir).ok();
    }
}
