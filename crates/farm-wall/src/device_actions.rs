//! Non-blocking background workers for Phase 3 device actions:
//! - App installation (`POST /api/devices/{id}/install` for `.apk` / `.ipa`)
//! - Video recording finalization & optional lossless `.mp4` remux

use std::{
    fs::File,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::Deserialize;

use crate::capture::ActiveRecorder;

const INSTALL_HTTP_TIMEOUT: Duration = Duration::from_secs(200);

/// One status toast/notice produced by a background device action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActionNotice {
    pub(crate) ok: bool,
    pub(crate) message: String,
    /// When `true`, stays visible until replaced (e.g. "Installing MyApp.ipa…").
    pub(crate) sticky: bool,
}

#[derive(Default)]
struct ActionsInner {
    pending: Mutex<Option<ActionNotice>>,
    installing: Mutex<Option<String>>,
    waker: Mutex<Option<rune::Waker>>,
}

/// Shared non-blocking worker handle owned by `State`.
#[derive(Clone, Default)]
pub(crate) struct DeviceActions {
    inner: Arc<ActionsInner>,
}

impl DeviceActions {
    pub(crate) fn set_waker(&self, waker: rune::Waker) {
        *self
            .inner
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
    }

    fn push_notice(&self, notice: ActionNotice) {
        *self
            .inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(notice);
        if let Some(waker) = self
            .inner
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            waker();
        }
    }

    pub(crate) fn take_notice(&self) -> Option<ActionNotice> {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub(crate) fn is_installing(&self, device_id: &str) -> bool {
        self.inner
            .installing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            == Some(device_id)
    }

    /// Streams a local `.apk` or `.ipa` package to `farm-server`'s
    /// `POST /api/devices/{id}/install` endpoint on a background thread.
    pub(crate) fn install_app(
        &self,
        server_url: String,
        device_id: String,
        device_name: String,
        file_path: PathBuf,
    ) {
        let filename = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("app")
            .to_string();
        *self
            .inner
            .installing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(device_id.clone());
        self.push_notice(ActionNotice {
            ok: true,
            message: format!("Installing {filename} on {device_name}…"),
            sticky: true,
        });

        let actions = self.clone();
        std::thread::spawn(move || {
            let result = upload_and_install(&server_url, &device_id, &filename, &file_path);
            {
                let mut guard = actions
                    .inner
                    .installing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.as_deref() == Some(device_id.as_str()) {
                    *guard = None;
                }
            }
            let notice = match result {
                Ok(msg) => ActionNotice {
                    ok: true,
                    message: msg,
                    sticky: false,
                },
                Err(err) => ActionNotice {
                    ok: false,
                    message: err,
                    sticky: false,
                },
            };
            actions.push_notice(notice);
        });
    }

    /// Finalizes (and optionally remuxes to `.mp4`) a stopped `ActiveRecorder`
    /// on a background thread so UI frames stay smooth at 60 fps.
    pub(crate) fn finish_recording(&self, recorder: ActiveRecorder) {
        self.push_notice(ActionNotice {
            ok: true,
            message: "Saving recording…".to_string(),
            sticky: true,
        });
        let actions = self.clone();
        std::thread::spawn(move || {
            let reason = recorder
                .stop_reason
                .map(|msg| format!("{msg} "))
                .unwrap_or_default();
            let notice = match recorder.finish() {
                Ok(done) => {
                    let name = done
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("recording");
                    ActionNotice {
                        ok: true,
                        message: format!(
                            "{reason}Saved {name} ({:.1}s · {} frames)",
                            done.duration_secs, done.frames
                        ),
                        sticky: false,
                    }
                }
                Err(err) => ActionNotice {
                    ok: false,
                    message: err,
                    sticky: false,
                },
            };
            actions.push_notice(notice);
        });
    }
}

#[derive(Deserialize)]
struct InstallApiResponse {
    ok: bool,
    message: String,
}

fn upload_and_install(
    server_url: &str,
    device_id: &str,
    filename: &str,
    file_path: &PathBuf,
) -> Result<String, String> {
    let file = File::open(file_path)
        .map_err(|e| format!("Could not open {}: {e}", file_path.display()))?;
    let endpoint = format!(
        "{}/api/devices/{}/install",
        server_url.trim_end_matches('/'),
        encode_path_segment(device_id)
    );
    let agent = ureq::AgentBuilder::new()
        .timeout(INSTALL_HTTP_TIMEOUT)
        .build();
    let mut req = agent
        .post(&endpoint)
        .set("Content-Type", "application/octet-stream")
        .set("X-Filename", filename);
    if let Some(token) = crate::auth::bearer_token_for_url(&endpoint) {
        req = req.set("Authorization", &format!("Bearer {token}"));
    }
    match req.send(file) {
        Ok(resp) => parse_install_resp(resp),
        Err(ureq::Error::Status(_, resp)) => parse_install_resp(resp),
        Err(err) => Err(format!("App install request failed: {err}")),
    }
}

fn parse_install_resp(resp: ureq::Response) -> Result<String, String> {
    let text = resp
        .into_string()
        .map_err(|e| format!("Failed reading install response: {e}"))?;
    if let Ok(parsed) = serde_json::from_str::<InstallApiResponse>(&text) {
        if parsed.ok {
            Ok(parsed.message)
        } else {
            Err(parsed.message)
        }
    } else if text.trim().is_empty() {
        Err("Unexpected empty response from server".to_string())
    } else {
        Err(text.trim().to_string())
    }
}

fn encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
