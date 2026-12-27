//! Android JNI bridge (Phase C1).
//!
//! Kotlin loads `libdevice_agent_android.so` and calls `nativeStart` once, then
//! creates an OS pipe, passes the read end to `nativeFeedStream` (which owns and
//! closes it), and writes raw Annex-B H.264 bytes into the write end. The Rust
//! agent runs `FarmClient` on a tokio runtime hosted by a dedicated native
//! thread.

use std::{
    collections::VecDeque,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::Instant,
};

use device_farm_protocol::{
    frame::VideoNal,
    types::{InputKind, Key},
};
use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::{JNI_FALSE, JNI_TRUE, JNI_VERSION_1_6, jboolean, jfloat, jint, jstring},
};
use tokio::{
    io::unix::AsyncFd,
    runtime::{Builder, Handle},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    client::{AgentEvent, FarmClient},
    config::AgentConfig,
    splitter::NalSplitter,
    telemetry::TelemetryState,
};

/// A running agent: a tokio runtime on a dedicated native thread plus the
/// video feed sender Kotlin writes H.264 into.
pub struct AgentProcess {
    runtime: Handle,
    video_tx: mpsc::Sender<VideoNal>,
    stop_tx: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
    feed_task: Option<JoinHandle<()>>,
    started: Instant,
    telemetry: TelemetryState,
    events: Arc<EventQueue>,
}

const EVENT_QUEUE_CAP: usize = 256;

/// Bounded FIFO of pipe-delimited input/key events drained by Java polling.
#[derive(Debug, Default)]
struct EventQueue {
    inner: Mutex<VecDeque<String>>,
}

impl EventQueue {
    fn push(&self, event: &AgentEvent) {
        let Some(encoded) = encode_event(event) else {
            return;
        };
        let mut queue = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if queue.len() >= EVENT_QUEUE_CAP {
            queue.pop_front();
        }
        queue.push_back(encoded);
    }

    fn pop(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

fn encode_event(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::Input(input) => {
            if !input.x.is_finite() || !input.y.is_finite() {
                return None;
            }
            let kind = match input.kind {
                InputKind::Down => "Down",
                InputKind::Move => "Move",
                InputKind::Up => "Up",
                InputKind::Tap => "Tap",
                InputKind::Key => return None,
            };
            Some(format!(
                "input|{}|{:.6}|{:.6}|{}",
                kind,
                input.x.clamp(0.0, 1.0),
                input.y.clamp(0.0, 1.0),
                input.pointer_id
            ))
        }
        AgentEvent::Key(key) => {
            let name = match key {
                Key::Back => "Back",
                Key::Home => "Home",
                Key::Recents => "Recents",
                Key::VolumeUp => "VolumeUp",
                Key::VolumeDown => "VolumeDown",
                Key::Power => "Power",
                Key::Menu => "Menu",
                Key::Search => "Search",
            };
            Some(format!("key|{name}"))
        }
        AgentEvent::Text(text) => {
            if text.is_empty() || text.len() > device_farm_protocol::frame::MAX_TEXT_INPUT_BYTES {
                return None;
            }
            Some(format!("text|{text}"))
        }
        AgentEvent::AppCommand { action, bundle_id } => {
            if !device_farm_protocol::frame::is_valid_bundle_id(bundle_id) {
                return None;
            }
            let name = match action {
                device_farm_protocol::types::AppAction::Launch => "launch",
                device_farm_protocol::types::AppAction::Terminate => "terminate",
            };
            Some(format!("app|{name}|{bundle_id}"))
        }
        _ => None,
    }
}

impl AgentProcess {
    /// Spawn the native runtime thread and start the reconnecting farm client.
    pub fn start(config: AgentConfig) -> std::io::Result<Self> {
        let (video_tx, video_rx) = mpsc::channel::<VideoNal>(256);
        let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(32);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<std::io::Result<Handle>>(1);
        let telemetry = TelemetryState::new();
        let client_telemetry = telemetry.clone();
        let events = Arc::new(EventQueue::default());
        let client_events = events.clone();

        let thread = thread::Builder::new()
            .name("farm-agent-runtime".to_string())
            .spawn(move || {
                let runtime = match Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("farm-agent")
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if ready_tx.send(Ok(runtime.handle().clone())).is_err() {
                    return;
                }
                runtime.block_on(async move {
                    let client = tokio::spawn(FarmClient::run_with_telemetry(
                        config,
                        video_rx,
                        event_tx,
                        client_telemetry,
                    ));
                    let mut stop_rx = stop_rx;
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            event = event_rx.recv() => match event {
                                Some(event) => {
                                    log_event(&event);
                                    client_events.push(&event);
                                }
                                None => break,
                            },
                        }
                    }
                    client.abort();
                });
            })?;

        let runtime = match ready_rx.recv() {
            Ok(Ok(handle)) => handle,
            Ok(Err(err)) => {
                let _ = thread.join();
                return Err(err);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(std::io::Error::other(
                    "agent runtime thread exited before startup",
                ));
            }
        };

        Ok(Self {
            runtime,
            video_tx,
            stop_tx: Some(stop_tx),
            thread: Some(thread),
            feed_task: None,
            started: Instant::now(),
            telemetry,
            events,
        })
    }

    /// Read raw Annex-B H.264 from `fd` (ownership transfers to the agent) and
    /// forward NALs to the farm client. Replaces any previous feed reader.
    pub fn feed_fd(&mut self, fd: RawFd) -> std::io::Result<()> {
        let task = spawn_fd_reader(&self.runtime, fd, self.video_tx.clone(), self.started)?;
        if let Some(previous) = self.feed_task.replace(task) {
            previous.abort();
        }
        Ok(())
    }

    /// Store the latest measured battery/temperature for telemetry ticks.
    pub fn update_telemetry(&self, battery_level: f32, temperature_celsius: f32) -> bool {
        self.telemetry.update(battery_level, temperature_celsius)
    }

    /// Pop the next encoded input/key event for the Android layer.
    pub fn poll_event(&self) -> Option<String> {
        self.events.pop()
    }

    /// Stop the runtime thread and release the feed/descriptor.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(task) = self.feed_task.take() {
            task.abort();
        }
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Best-effort close for a descriptor whose ownership transferred to native.
/// Negative values are not owned and are left untouched.
fn close_raw_fd(fd: RawFd) {
    if fd >= 0 {
        // SAFETY: closing a descriptor the caller handed over to native.
        let _ = unsafe { libc::close(fd) };
    }
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: valid owned descriptor; fcntl only queries/sets flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: same descriptor, setting O_NONBLOCK.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn spawn_fd_reader(
    runtime: &Handle,
    fd: RawFd,
    tx: mpsc::Sender<VideoNal>,
    started: Instant,
) -> std::io::Result<JoinHandle<()>> {
    if fd < 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "negative file descriptor",
        ));
    }
    // A non-negative fd is owned by native on all outcomes, so close it even
    // when it is invalid. Negative fds are rejected before taking ownership.
    // SAFETY: F_GETFD only inspects the descriptor table entry.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        let err = std::io::Error::last_os_error();
        close_raw_fd(fd);
        return Err(err);
    }
    // SAFETY: valid non-negative fd; ownership transfers from the caller.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    set_nonblocking(owned.as_raw_fd())?;
    let _entered = runtime.enter();
    // SAFETY: `owned` owns a valid descriptor and is moved into the AsyncFd,
    // so it cannot be closed or replaced while registered.
    let async_fd = unsafe { AsyncFd::register(owned)? };

    Ok(runtime.spawn(async move {
        let mut splitter = NalSplitter::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut guard = match async_fd.readable().await {
                Ok(guard) => guard,
                Err(err) => {
                    tracing::warn!(%err, "feed fd readiness failed");
                    return;
                }
            };
            match guard.try_io(|inner| {
                // SAFETY: buf is valid for writes of buf.len() bytes.
                let n = unsafe {
                    libc::read(
                        inner.get_ref().as_raw_fd(),
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                    )
                };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(0)) => return,
                Ok(Ok(n)) => {
                    for nal in splitter.feed(&buf[..n]) {
                        let video = VideoNal {
                            data: nal.data,
                            pts_us: started.elapsed().as_micros() as u64,
                            is_keyframe: nal.is_keyframe,
                        };
                        if tx.send(video).await.is_err() {
                            return;
                        }
                    }
                }
                Ok(Err(err)) => {
                    tracing::warn!(%err, "feed fd read error");
                    return;
                }
                Err(_would_block) => {}
            }
        }
    }))
}

fn build_config(
    server_url: String,
    device_id: String,
    name: String,
    screen_w: i32,
    screen_h: i32,
) -> Result<AgentConfig, &'static str> {
    let server_url = server_url.trim();
    let device_id = device_id.trim();
    if server_url.is_empty() {
        return Err("server url is empty");
    }
    if device_id.is_empty() {
        return Err("device id is empty");
    }
    let name = name.trim();
    let mut config = AgentConfig::new(
        server_url,
        device_id,
        if name.is_empty() { device_id } else { name },
    );
    if screen_w > 0 && screen_h > 0 {
        config.screen_width = screen_w as u32;
        config.screen_height = screen_h as u32;
    }
    Ok(config)
}

fn log_event(event: &AgentEvent) {
    match event {
        AgentEvent::Connected => tracing::info!("connected to farm server"),
        AgentEvent::Disconnected { error } => tracing::warn!(%error, "farm connection lost"),
        AgentEvent::Acquire { session_id } => tracing::info!(%session_id, "session acquired"),
        AgentEvent::Release { session_id } => tracing::info!(%session_id, "session released"),
        AgentEvent::KeyframeRequested => tracing::debug!("keyframe requested"),
        AgentEvent::Input(event) => tracing::debug!(?event, "input event received"),
        AgentEvent::Key(key) => tracing::debug!(?key, "key event received"),
        AgentEvent::Text(text) => tracing::debug!(len = text.len(), "text event received"),
        AgentEvent::AppCommand { action, bundle_id } => {
            tracing::debug!(?action, %bundle_id, "app command received")
        }
        // The JNI path has no adb; the wall's Dev panel is host-agent only.
        AgentEvent::DevSettingRequest { request_id, action } => {
            tracing::debug!(
                request_id,
                ?action,
                "dev setting request ignored on the JNI path"
            )
        }
    }
}

static AGENT: Mutex<Option<AgentProcess>> = Mutex::new(None);

fn lock_agent() -> MutexGuard<'static, Option<AgentProcess>> {
    AGENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn start_agent(config: AgentConfig) -> bool {
    let mut guard = lock_agent();
    if guard.is_some() {
        tracing::warn!("nativeStart: agent already running");
        return false;
    }
    match AgentProcess::start(config) {
        Ok(process) => {
            *guard = Some(process);
            true
        }
        Err(err) => {
            tracing::warn!(%err, "nativeStart: failed to start agent runtime");
            false
        }
    }
}

fn stop_agent() {
    let process = {
        let mut guard = lock_agent();
        guard.take()
    };
    if let Some(process) = process {
        process.stop();
    }
}

fn feed_agent(fd: RawFd) -> bool {
    let mut guard = lock_agent();
    let Some(process) = guard.as_mut() else {
        // Non-negative fds are owned by native regardless of the result.
        close_raw_fd(fd);
        tracing::warn!(fd, "nativeFeedStream: agent is not running");
        return false;
    };
    match process.feed_fd(fd) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(%err, fd, "nativeFeedStream failed");
            false
        }
    }
}

fn update_agent_telemetry(battery_level: f32, temperature_celsius: f32) -> bool {
    let guard = lock_agent();
    let Some(process) = guard.as_ref() else {
        tracing::warn!("nativeUpdateTelemetry: agent is not running");
        return false;
    };
    let updated = process.update_telemetry(battery_level, temperature_celsius);
    if !updated {
        tracing::warn!(
            battery_level,
            temperature_celsius,
            "nativeUpdateTelemetry: invalid telemetry values"
        );
    }
    updated
}

fn poll_agent_event() -> Option<String> {
    let guard = lock_agent();
    guard.as_ref().and_then(AgentProcess::poll_event)
}

fn jni_guard<T>(default: T, f: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            tracing::error!("panic in JNI entry point");
            default
        }
    }
}

/// JNI library entry point. Called by the JVM when `System.loadLibrary` runs.
///
/// # Safety
/// Invoked by the JVM with a valid `JavaVM*`; the pointers are not dereferenced.
#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(
    _vm: *mut jni::sys::JavaVM,
    _reserved: *mut std::ffi::c_void,
) -> jint {
    JNI_VERSION_1_6
}

/// `AgentBridge.nativeStart(url, deviceId, name, screenWidth, screenHeight):
/// Boolean` in package `com.landevicefarm.agent`.
///
/// # Safety
/// Called by the JVM with valid local references.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_landevicefarm_agent_AgentBridge_nativeStart<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    server_url: JString<'local>,
    device_id: JString<'local>,
    name: JString<'local>,
    screen_w: jint,
    screen_h: jint,
) -> jboolean {
    jni_guard(JNI_FALSE, || {
        let server_url: String = match env.get_string(&server_url) {
            Ok(value) => value.into(),
            Err(err) => {
                tracing::warn!(%err, "nativeStart: invalid server URL string");
                return JNI_FALSE;
            }
        };
        let device_id: String = match env.get_string(&device_id) {
            Ok(value) => value.into(),
            Err(err) => {
                tracing::warn!(%err, "nativeStart: invalid device id string");
                return JNI_FALSE;
            }
        };
        let name: String = match env.get_string(&name) {
            Ok(value) => value.into(),
            Err(err) => {
                tracing::warn!(%err, "nativeStart: invalid name string");
                return JNI_FALSE;
            }
        };
        let config = match build_config(server_url, device_id, name, screen_w, screen_h) {
            Ok(config) => config,
            Err(err) => {
                tracing::warn!(%err, "nativeStart: invalid configuration");
                return JNI_FALSE;
            }
        };
        if start_agent(config) {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

/// `AgentBridge.nativeFeedStream(fd: Int): Boolean`. Takes ownership of `fd`.
///
/// # Safety
/// `fd` must be an open descriptor the caller no longer uses/closes elsewhere
/// (e.g. obtained via `ParcelFileDescriptor.detachFd()`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_landevicefarm_agent_AgentBridge_nativeFeedStream<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    fd: jint,
) -> jboolean {
    jni_guard(JNI_FALSE, || {
        if feed_agent(fd as RawFd) {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

/// `AgentBridge.nativePollEvent(): String` — returns the next encoded
/// input/key event, or null when none is queued or no agent is running.
///
/// # Safety
/// Called by the JVM.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_landevicefarm_agent_AgentBridge_nativePollEvent<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    jni_guard(std::ptr::null_mut(), || {
        let Some(event) = poll_agent_event() else {
            return std::ptr::null_mut();
        };
        match env.new_string(event.as_str()) {
            Ok(value) => value.into_raw(),
            Err(err) => {
                tracing::warn!(%err, "nativePollEvent: failed to allocate Java string");
                std::ptr::null_mut()
            }
        }
    })
}

/// `AgentBridge.nativeUpdateTelemetry(batteryLevel: Float, temperatureC: Float):
/// Boolean` in package `com.landevicefarm.agent`.
///
/// # Safety
/// Called by the JVM. Non-finite or out-of-range values are rejected.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_landevicefarm_agent_AgentBridge_nativeUpdateTelemetry<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    battery_level: jfloat,
    temperature_celsius: jfloat,
) -> jboolean {
    jni_guard(JNI_FALSE, || {
        if update_agent_telemetry(battery_level, temperature_celsius) {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

/// `AgentBridge.nativeStop()`; idempotent.
///
/// # Safety
/// Called by the JVM.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_landevicefarm_agent_AgentBridge_nativeStop<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
) {
    jni_guard((), stop_agent);
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_farm_protocol::{
        frame::VideoNal,
        types::{InputEvent, InputKind, Key, Platform},
    };
    use std::{
        fs::File,
        io::Write,
        os::fd::FromRawFd,
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc;

    static AGENT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn pipe() -> (RawFd, File) {
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], unsafe { File::from_raw_fd(fds[1]) })
    }

    #[test]
    fn build_config_rejects_empty_identity_and_keeps_defaults() {
        assert!(
            build_config(
                " ".to_string(),
                "dev".to_string(),
                "Name".to_string(),
                1080,
                2400
            )
            .is_err()
        );
        assert!(
            build_config(
                "ws://127.0.0.1:8080/ws/devices".to_string(),
                " \t".to_string(),
                "Name".to_string(),
                1080,
                2400
            )
            .is_err()
        );

        let config = build_config(
            " ws://127.0.0.1:8080/ws/devices ".to_string(),
            " dev-1 ".to_string(),
            String::new(),
            1440,
            3120,
        )
        .unwrap();
        assert_eq!(config.server_url, "ws://127.0.0.1:8080/ws/devices");
        assert_eq!(config.device_id, "dev-1");
        assert_eq!(config.name, "dev-1");
        assert_eq!(config.screen_width, 1440);
        assert_eq!(config.screen_height, 3120);
        assert_eq!(config.platform, Platform::Android);

        let defaults = build_config(
            "ws://127.0.0.1:8080/ws/devices".to_string(),
            "dev".to_string(),
            "Name".to_string(),
            0,
            -1,
        )
        .unwrap();
        assert_eq!(defaults.name, "Name");
        assert_eq!(defaults.screen_width, 1080);
        assert_eq!(defaults.screen_height, 2400);
    }

    #[test]
    fn runtime_thread_connects_and_stops_promptly() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "jni-test", "JNI Test");
        let process = AgentProcess::start(config).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match listener.accept() {
                Ok((_stream, _)) => break,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "agent runtime never connected");
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("accept failed: {err}"),
            }
        }

        let started = Instant::now();
        process.stop();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn fd_reader_splits_partial_pipe_reads_and_marks_keyframes() {
        let (read_fd, mut writer) = pipe();
        let (tx, mut rx) = mpsc::channel::<VideoNal>(16);
        let task = spawn_fd_reader(
            &tokio::runtime::Handle::current(),
            read_fd,
            tx,
            Instant::now(),
        )
        .unwrap();

        let stream: Vec<u8> = [
            &[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e][..],
            &[0, 0, 1, 0x68, 0xce][..],
            &[0, 0, 0, 1, 0x65, 0x88, 0x84][..],
            &[0, 0, 1, 0x41, 0x9a][..],
            &[0, 0, 1][..],
        ]
        .concat();
        writer.write_all(&stream[..2]).unwrap();
        writer.flush().unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        writer.write_all(&stream[2..]).unwrap();
        writer.flush().unwrap();

        let mut got = Vec::new();
        while got.len() < 4 {
            let video = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("timed out waiting for NAL")
                .expect("video channel closed");
            got.push(video);
        }
        assert_eq!(got[0].data, vec![0x67, 0x42, 0x00, 0x1e]);
        assert!(!got[0].is_keyframe);
        assert_eq!(got[1].data, vec![0x68, 0xce]);
        assert_eq!(got[2].data, vec![0x65, 0x88, 0x84]);
        assert!(got[2].is_keyframe);
        assert_eq!(got[3].data, vec![0x41, 0x9a]);
        assert!(!got[3].is_keyframe);
        for pair in got.windows(2) {
            assert!(pair[0].pts_us <= pair[1].pts_us);
        }

        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("fd reader did not exit on EOF")
            .unwrap();
    }

    #[tokio::test]
    async fn fd_reader_rejects_negative_fd() {
        let (tx, _rx) = mpsc::channel::<VideoNal>(4);
        let err = match spawn_fd_reader(&tokio::runtime::Handle::current(), -1, tx, Instant::now())
        {
            Ok(_) => panic!("negative fd must be rejected"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn global_start_is_single_instance_and_restartable() {
        let _guard = AGENT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let config = || AgentConfig::new("ws://127.0.0.1:1/ws/devices", "jni-global", "JNI Global");
        assert!(start_agent(config()));
        assert!(!start_agent(config()));
        stop_agent();
        assert!(start_agent(config()));
        stop_agent();
        stop_agent();
    }

    #[test]
    fn feed_without_agent_consumes_non_negative_fd() {
        let _guard = AGENT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        stop_agent();
        let (read_fd, writer) = pipe();
        assert!(!feed_agent(read_fd));
        let byte = [0u8; 1];
        let written = unsafe { libc::write(writer.as_raw_fd(), byte.as_ptr().cast(), 1) };
        let err = std::io::Error::last_os_error();
        assert_eq!(written, -1, "read fd must be closed by native on failure");
        assert_eq!(err.raw_os_error(), Some(libc::EPIPE));
        assert!(!feed_agent(-1));
    }

    #[test]
    fn telemetry_updates_require_running_agent_and_validate() {
        let _guard = AGENT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        stop_agent();
        assert!(!update_agent_telemetry(0.5, 30.0));
        assert!(start_agent(AgentConfig::new(
            "ws://127.0.0.1:1/ws/devices",
            "jni-telemetry",
            "JNI Telemetry"
        )));
        assert!(update_agent_telemetry(0.42, 33.5));
        assert!(!update_agent_telemetry(-1.0, 30.0));
        stop_agent();
        assert!(!update_agent_telemetry(0.5, 30.0));
    }

    #[test]
    fn feed_fd_replaces_previous_reader_without_restarting_agent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let config = AgentConfig::new(format!("ws://{addr}/ws/devices"), "jni-feed", "JNI Feed");
        let mut process = AgentProcess::start(config).unwrap();

        let (read1, _write1) = pipe();
        let (read2, _write2) = pipe();
        process.feed_fd(read1).unwrap();
        process.feed_fd(read2).unwrap();
        assert_eq!(
            process.feed_fd(-1).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );

        let started = Instant::now();
        process.stop();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    fn input(kind: InputKind, x: f32, y: f32, pointer_id: i32) -> AgentEvent {
        AgentEvent::Input(InputEvent {
            kind,
            x,
            y,
            pointer_id,
        })
    }

    #[test]
    fn event_queue_encodes_inputs_and_keys_in_order() {
        let queue = EventQueue::default();
        queue.push(&input(InputKind::Tap, 0.25, 0.75, -1));
        queue.push(&input(InputKind::Down, 1.5, -0.2, 2));
        queue.push(&input(InputKind::Move, 0.5, 0.5, 2));
        queue.push(&input(InputKind::Up, 0.5, 0.5, 2));
        assert_eq!(
            queue.pop().as_deref(),
            Some("input|Tap|0.250000|0.750000|-1")
        );
        assert_eq!(
            queue.pop().as_deref(),
            Some("input|Down|1.000000|0.000000|2")
        );
        assert_eq!(
            queue.pop().as_deref(),
            Some("input|Move|0.500000|0.500000|2")
        );
        assert_eq!(queue.pop().as_deref(), Some("input|Up|0.500000|0.500000|2"));
        assert_eq!(queue.pop(), None);

        for (key, name) in [
            (Key::Back, "Back"),
            (Key::Home, "Home"),
            (Key::Recents, "Recents"),
            (Key::VolumeUp, "VolumeUp"),
            (Key::VolumeDown, "VolumeDown"),
            (Key::Power, "Power"),
            (Key::Menu, "Menu"),
            (Key::Search, "Search"),
        ] {
            queue.push(&AgentEvent::Key(key));
            assert_eq!(queue.pop(), Some(format!("key|{name}")));
        }

        queue.push(&AgentEvent::Text("hello 👋 | pipe".to_string()));
        assert_eq!(queue.pop().as_deref(), Some("text|hello 👋 | pipe"));
        queue.push(&AgentEvent::AppCommand {
            action: device_farm_protocol::types::AppAction::Launch,
            bundle_id: "com.apple.mobilesafari".to_string(),
        });
        assert_eq!(
            queue.pop().as_deref(),
            Some("app|launch|com.apple.mobilesafari")
        );
        queue.push(&AgentEvent::AppCommand {
            action: device_farm_protocol::types::AppAction::Terminate,
            bundle_id: "com.apple.mobilesafari".to_string(),
        });
        assert_eq!(
            queue.pop().as_deref(),
            Some("app|terminate|com.apple.mobilesafari")
        );
        queue.push(&AgentEvent::AppCommand {
            action: device_farm_protocol::types::AppAction::Launch,
            bundle_id: "bad id".to_string(),
        });

        queue.push(&input(InputKind::Tap, f32::NAN, 0.5, 0));
        queue.push(&input(InputKind::Key, 0.5, 0.5, 0));
        queue.push(&AgentEvent::Text(String::new()));
        queue.push(&AgentEvent::Text(
            "x".repeat(device_farm_protocol::frame::MAX_TEXT_INPUT_BYTES + 1),
        ));
        queue.push(&AgentEvent::Connected);
        queue.push(&AgentEvent::Disconnected {
            error: "gone".to_string(),
        });
        queue.push(&AgentEvent::Acquire {
            session_id: "s1".to_string(),
        });
        queue.push(&AgentEvent::Release {
            session_id: "s1".to_string(),
        });
        queue.push(&AgentEvent::KeyframeRequested);
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn event_queue_caps_length_and_drops_oldest() {
        let queue = EventQueue::default();
        for index in 0..(EVENT_QUEUE_CAP + 3) {
            queue.push(&input(InputKind::Tap, 0.5, 0.5, index as i32));
        }
        assert_eq!(queue.len(), EVENT_QUEUE_CAP);
        assert_eq!(
            queue.pop(),
            Some("input|Tap|0.500000|0.500000|3".to_string())
        );
        let mut count = 1;
        let mut last = String::new();
        while let Some(event) = queue.pop() {
            last = event;
            count += 1;
        }
        assert_eq!(count, EVENT_QUEUE_CAP);
        assert_eq!(
            last,
            format!("input|Tap|0.500000|0.500000|{}", EVENT_QUEUE_CAP + 2)
        );
    }

    #[test]
    fn poll_agent_event_without_agent_returns_none() {
        let _guard = AGENT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        stop_agent();
        assert_eq!(poll_agent_event(), None);
    }

    #[test]
    fn jni_on_load_returns_version_1_6() {
        let version = JNI_OnLoad(std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(version, jni::sys::JNI_VERSION_1_6);
    }
}
