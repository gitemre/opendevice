//! REST endpoints: liveness probe + device listing.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Json, Router,
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::state::Hub;

/// REST router, merged with the device WS router in [`crate::router`].
pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/devices", get(list_devices))
        .route("/api/devices/{id}", get(get_device))
        .route(
            "/api/devices/{id}/install",
            post(install_app).layer(DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .route(
            "/api/devices/{id}/remote-share",
            get(get_remote_share)
                .post(start_remote_share)
                .delete(stop_remote_share),
        )
        .route(
            "/api/devices/{id}/remote-share/decision",
            post(decide_remote_share),
        )
        .route("/api/sessions", get(list_sessions))
        .route("/api/sharing", get(get_sharing).post(set_sharing))
        .route("/api/recordings", get(list_recordings))
        .route(
            "/api/recordings/{id}",
            get(download_recording).delete(delete_recording),
        )
        .with_state(hub)
}

/// `GET /health` — liveness probe with server identity header.
async fn health(State(hub): State<Arc<Hub>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [("x-opendevice-server", hub.server_id().to_string())],
        "ok",
    )
}

/// `GET /api/devices` — JSON array of registered devices (empty until an
/// agent registers).
async fn list_devices(State(hub): State<Arc<Hub>>) -> impl IntoResponse {
    Json(hub.list_devices())
}

/// `GET /api/devices/:id` — one device or 404.
async fn get_device(State(hub): State<Arc<Hub>>, Path(id): Path<String>) -> Response {
    match hub.get_device(&id) {
        Some(device) => Json(device).into_response(),
        None => (StatusCode::NOT_FOUND, "unknown device").into_response(),
    }
}

/// `GET /api/sessions` — JSON array of active device sessions.
async fn list_sessions(State(hub): State<Arc<Hub>>) -> impl IntoResponse {
    Json(hub.list_sessions())
}

#[derive(Debug, Clone, Serialize)]
struct SharingStatus {
    shared: bool,
    server_id: String,
    server_name: String,
    lan_address: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SharingUpdate {
    shared: bool,
}

fn sharing_status(hub: &Hub) -> SharingStatus {
    let shared = hub.lan_shared();
    let lan_address = shared
        .then(crate::discovery::local_ipv4)
        .flatten()
        .map(|ip| ip.to_string());
    SharingStatus {
        shared,
        server_id: hub.server_id().to_string(),
        server_name: hub.server_name().to_string(),
        lan_address,
    }
}

/// `GET /api/sharing` — whether this host shares its USB devices on the LAN.
async fn get_sharing(State(hub): State<Arc<Hub>>) -> impl IntoResponse {
    Json(sharing_status(&hub))
}

/// `POST /api/sharing` — toggle LAN sharing (loopback-only).
async fn set_sharing(
    State(hub): State<Arc<Hub>>,
    connect_info: Option<axum::extract::Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<SharingUpdate>,
) -> Response {
    if is_remote_peer(&connect_info) {
        return (
            StatusCode::FORBIDDEN,
            "sharing settings can only be changed locally",
        )
            .into_response();
    }
    hub.set_lan_shared(body.shared);
    Json(sharing_status(&hub)).into_response()
}

fn is_remote_peer(
    connect_info: &Option<axum::extract::Extension<ConnectInfo<SocketAddr>>>,
) -> bool {
    matches!(
        connect_info,
        Some(axum::extract::Extension(ConnectInfo(addr))) if !addr.ip().is_loopback()
    )
}

/// `GET /api/devices/{id}/remote-share` — current E2EE global share status (loopback-only).
async fn get_remote_share(
    State(hub): State<Arc<Hub>>,
    connect_info: Option<axum::extract::Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
) -> Response {
    if is_remote_peer(&connect_info) {
        return (
            StatusCode::FORBIDDEN,
            "remote share status is only accessible locally",
        )
            .into_response();
    }
    Json(hub.remote_shares().status(&id)).into_response()
}

/// `POST /api/devices/{id}/remote-share` — start E2EE global sharing & return invite link (loopback-only).
async fn start_remote_share(
    State(hub): State<Arc<Hub>>,
    connect_info: Option<axum::extract::Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
    Json(body): Json<crate::remote_share::StartRemoteShareRequest>,
) -> Response {
    if is_remote_peer(&connect_info) {
        return (
            StatusCode::FORBIDDEN,
            "remote sharing can only be started locally",
        )
            .into_response();
    }
    match hub.remote_shares().start(Arc::clone(&hub), id, body).await {
        Ok(status) => Json(status).into_response(),
        Err(message) => (
            StatusCode::BAD_REQUEST,
            Json(crate::remote_share::RemoteShareStatus::Error { message }),
        )
            .into_response(),
    }
}

/// `DELETE /api/devices/{id}/remote-share` — revoke invite / stop active global session (loopback-only).
async fn stop_remote_share(
    State(hub): State<Arc<Hub>>,
    connect_info: Option<axum::extract::Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
) -> Response {
    if is_remote_peer(&connect_info) {
        return (
            StatusCode::FORBIDDEN,
            "remote sharing can only be stopped locally",
        )
            .into_response();
    }
    hub.remote_shares().stop(&id);
    Json(crate::remote_share::RemoteShareStatus::Idle).into_response()
}

#[derive(Deserialize)]
struct RemoteShareDecisionRequest {
    approve: bool,
}

#[derive(Serialize)]
struct RemoteShareDecisionResponse {
    ok: bool,
    message: String,
}

/// `POST /api/devices/{id}/remote-share/decision` — accept or reject an
/// incoming remote connection request waiting in `pending_approval` (loopback-only).
async fn decide_remote_share(
    State(hub): State<Arc<Hub>>,
    connect_info: Option<axum::extract::Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
    Json(body): Json<RemoteShareDecisionRequest>,
) -> Response {
    if is_remote_peer(&connect_info) {
        return (
            StatusCode::FORBIDDEN,
            "remote share decisions can only be made locally",
        )
            .into_response();
    }
    match hub.remote_shares().decide(&id, body.approve) {
        Ok(()) => Json(RemoteShareDecisionResponse {
            ok: true,
            message: if body.approve {
                "accepted".to_string()
            } else {
                "rejected".to_string()
            },
        })
        .into_response(),
        Err(message) => (
            StatusCode::CONFLICT,
            Json(RemoteShareDecisionResponse { ok: false, message }),
        )
            .into_response(),
    }
}

/// `GET /api/recordings` — newest-first recording library.
async fn list_recordings(State(hub): State<Arc<Hub>>) -> Response {
    match hub.recordings() {
        Some(store) => {
            let list = tokio::task::spawn_blocking(move || store.list())
                .await
                .unwrap_or_default();
            Json(list).into_response()
        }
        None => Json(Vec::<crate::recordings::RecordingInfo>::new()).into_response(),
    }
}

/// `DELETE /api/recordings/{id}` — remove a recording and its sidecar.
async fn delete_recording(State(hub): State<Arc<Hub>>, Path(id): Path<String>) -> Response {
    let Some(store) = hub.recordings() else {
        return (StatusCode::NOT_FOUND, "recordings disabled").into_response();
    };
    if store.is_active(&id) {
        return (StatusCode::CONFLICT, "recording in progress").into_response();
    }
    let lookup_id = id.clone();
    match tokio::task::spawn_blocking(move || store.delete(&lookup_id)).await {
        Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(false)) => (StatusCode::NOT_FOUND, "unknown recording").into_response(),
        Ok(Err(err)) => {
            tracing::warn!(%err, %id, "failed to delete recording");
            (StatusCode::INTERNAL_SERVER_ERROR, "delete failed").into_response()
        }
        Err(err) => {
            tracing::warn!(%err, %id, "delete task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "delete failed").into_response()
        }
    }
}

/// `GET /api/recordings/{id}` — download one Annex-B file.
async fn download_recording(State(hub): State<Arc<Hub>>, Path(id): Path<String>) -> Response {
    let Some(store) = hub.recordings() else {
        return (StatusCode::NOT_FOUND, "recordings disabled").into_response();
    };
    let lookup_id = id.clone();
    let path = match tokio::task::spawn_blocking(move || store.path_for(&lookup_id)).await {
        Ok(Some(path)) => path,
        _ => return (StatusCode::NOT_FOUND, "unknown recording").into_response(),
    };
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("recording.h264");
    let disposition = match HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        Ok(value) => value,
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "invalid filename").into_response();
        }
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(%err, %id, "failed to open recording");
            return (StatusCode::INTERNAL_SERVER_ERROR, "read failed").into_response();
        }
    };
    let length = match file.metadata().await {
        Ok(metadata) => metadata.len(),
        Err(err) => {
            tracing::warn!(%err, %id, "failed to stat recording");
            return (StatusCode::INTERNAL_SERVER_ERROR, "read failed").into_response();
        }
    };

    // Stream from disk instead of buffering a potentially large recording.
    let body = stream::try_unfold(file, |mut file| async move {
        let mut buffer = vec![0u8; 64 * 1024];
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            Ok::<_, std::io::Error>(None)
        } else {
            buffer.truncate(read);
            Ok(Some((buffer, file)))
        }
    });
    let content_type = match path.extension().and_then(|ext| ext.to_str()) {
        Some("h265") => HeaderValue::from_static("video/h265"),
        _ => HeaderValue::from_static("video/h264"),
    };
    let mut response = Response::new(Body::from_stream(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    response
}

const MAX_INSTALL_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Serialize)]
struct InstallAppResponse {
    ok: bool,
    message: String,
}

/// RAII guard that removes a staged package file on drop (even on client
/// disconnect, timeout, or handler cancellation).
struct StagedFileGuard(std::path::PathBuf);

impl Drop for StagedFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// RAII guard that releases the per-device active-install marker on drop.
struct ActiveInstallGuard {
    hub: Arc<Hub>,
    device_id: String,
}

impl Drop for ActiveInstallGuard {
    fn drop(&mut self) {
        self.hub.finish_device_install(&self.device_id);
    }
}

/// `POST /api/devices/{id}/install` — streams an `.apk` or `.ipa` package into
/// a private (`0700`/`0600`) temporary staging file and forwards it to the
/// connected device agent.
async fn install_app(
    State(hub): State<Arc<Hub>>,
    connect_info: Option<axum::extract::Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if is_remote_peer(&connect_info) && !hub.allow_lan_install() {
        return (
            StatusCode::FORBIDDEN,
            Json(InstallAppResponse {
                ok: false,
                message: "LAN app installation requires FARM_AUTH_TOKEN or FARM_ALLOW_LAN_INSTALL=1"
                    .to_string(),
            }),
        )
            .into_response();
    }
    let Some(device) = hub.get_device(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(InstallAppResponse {
                ok: false,
                message: "unknown device".to_string(),
            }),
        )
            .into_response();
    };
    let Some(control_tx) = hub.device_control_tx(&id) else {
        return (
            StatusCode::CONFLICT,
            Json(InstallAppResponse {
                ok: false,
                message: "device is offline".to_string(),
            }),
        )
            .into_response();
    };

    let Ok(_permit) = hub.install_semaphore().try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(InstallAppResponse {
                ok: false,
                message: "too many concurrent app installs; try again shortly".to_string(),
            }),
        )
            .into_response();
    };
    if !hub.try_start_device_install(&id) {
        return (
            StatusCode::CONFLICT,
            Json(InstallAppResponse {
                ok: false,
                message: "an app installation is already in progress on this device".to_string(),
            }),
        )
            .into_response();
    }
    let _device_guard = ActiveInstallGuard {
        hub: Arc::clone(&hub),
        device_id: id.clone(),
    };

    let raw_name = headers
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("app.bin");
    let filename = std::path::Path::new(raw_name)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.starts_with('.') && *s != "." && *s != "..")
        .unwrap_or("app.bin")
        .to_string();
    let lower = filename.to_ascii_lowercase();
    let is_ios = matches!(
        device.platform,
        device_farm_protocol::Platform::Ios | device_farm_protocol::Platform::EmulatorIos
    );
    let expected_ext = if is_ios { ".ipa" } else { ".apk" };
    if !lower.ends_with(expected_ext) {
        return (
            StatusCode::BAD_REQUEST,
            Json(InstallAppResponse {
                ok: false,
                message: format!(
                    "expected a {expected_ext} package for {} (got {filename})",
                    device.name
                ),
            }),
        )
            .into_response();
    }

    let staging_dir = match crate::state::ensure_install_staging_dir() {
        Ok(dir) => dir,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(InstallAppResponse {
                    ok: false,
                    message: format!("failed to prepare staging directory: {err}"),
                }),
            )
                .into_response();
        }
    };
    let staged_path = staging_dir.join(format!(
        "opendevice-install-{}{expected_ext}",
        uuid::Uuid::new_v4()
    ));

    let mut open_opts = tokio::fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(0o600);
    let mut file = match open_opts.open(&staged_path).await {
        Ok(f) => f,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(InstallAppResponse {
                    ok: false,
                    message: format!("failed to stage package: {err}"),
                }),
            )
                .into_response();
        }
    };
    let _staged_guard = StagedFileGuard(staged_path.clone());

    let mut total_bytes: u64 = 0;
    let mut data_stream = body.into_data_stream();
    while let Some(chunk) = data_stream.next().await {
        match chunk {
            Ok(bytes) => {
                total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                if total_bytes > MAX_INSTALL_BYTES {
                    drop(file);
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        Json(InstallAppResponse {
                            ok: false,
                            message: "package exceeds 512 MiB limit".to_string(),
                        }),
                    )
                        .into_response();
                }
                if let Err(err) = file.write_all(&bytes).await {
                    drop(file);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(InstallAppResponse {
                            ok: false,
                            message: format!("failed writing staged package: {err}"),
                        }),
                    )
                        .into_response();
                }
            }
            Err(err) => {
                drop(file);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(InstallAppResponse {
                        ok: false,
                        message: format!("upload interrupted: {err}"),
                    }),
                )
                    .into_response();
            }
        }
    }
    let _ = file.flush().await;
    drop(file);

    if total_bytes == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(InstallAppResponse {
                ok: false,
                message: "empty package upload".to_string(),
            }),
        )
            .into_response();
    }

    let (request_id, rx) = hub.register_install_waiter();
    let req_msg = device_farm_protocol::ControlMsg::InstallAppRequest {
        request_id,
        path: staged_path.to_string_lossy().into_owned(),
        filename: filename.clone(),
    };
    if control_tx
        .send(crate::state::ServerCmd::Control(req_msg))
        .await
        .is_err()
    {
        hub.cancel_install_waiter(request_id);
        return (
            StatusCode::BAD_GATEWAY,
            Json(InstallAppResponse {
                ok: false,
                message: "device agent disconnected before install started".to_string(),
            }),
        )
            .into_response();
    }

    let result = tokio::time::timeout(std::time::Duration::from_secs(180), rx).await;

    match result {
        Ok(Ok((ok, message))) => {
            let status = if ok {
                StatusCode::OK
            } else {
                StatusCode::BAD_GATEWAY
            };
            (status, Json(InstallAppResponse { ok, message })).into_response()
        }
        Ok(Err(_)) => (
            StatusCode::BAD_GATEWAY,
            Json(InstallAppResponse {
                ok: false,
                message: "install channel closed unexpectedly".to_string(),
            }),
        )
            .into_response(),
        Err(_) => {
            hub.cancel_install_waiter(request_id);
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(InstallAppResponse {
                    ok: false,
                    message: format!("installing {filename} timed out"),
                }),
            )
                .into_response()
        }
    }
}
