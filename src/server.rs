use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use larp_phone_protocol::{AppProfile, AppToPhoneMessage, PhoneToAppMessage};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::apps::{
    fetch_registry, install_lpa_bytes, install_lpa_from_path_or_url, list_profile_sets,
    remove_installed_app, validate_profile_set,
};
use crate::config::PhoneConfig;
use crate::phone::{PhoneCommand, PhoneShared};

const OS_UI_HTML: &str = include_str!("os_ui.html");
const MANAGER_UI_HTML: &str = include_str!("manager_ui.html");
const MAX_LPA_UPLOAD_BYTES: usize = 256 * 1024 * 1024;
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

pub fn build_router(shared: Arc<PhoneShared>) -> Router {
    Router::new()
        .route("/", get(manager_page))
        .route("/os", get(os_page))
        .route("/ws", get(ws_upgrade))
        .route("/api/status", get(api_status))
        .route("/api/config", get(api_get_config).post(api_save_config))
        .route("/api/apps", get(api_list_apps))
        .route("/api/apps/{id}/icon", get(api_app_icon))
        .route("/api/apps/rescan", post(api_apps_rescan))
        .route(
            "/api/apps/install-lpa",
            post(api_apps_install_lpa).layer(DefaultBodyLimit::max(MAX_LPA_UPLOAD_BYTES)),
        )
        .route("/api/apps/install-url", post(api_apps_install_url))
        .route("/api/apps/{id}", delete(api_apps_remove))
        .route("/api/apps/{id}/remove", post(api_apps_remove))
        .route("/api/apps/{id}/profile", post(api_app_save_profile))
        .route("/api/apps/{id}/login", post(api_app_open_login))
        .route("/api/profiles/switch", post(api_profiles_switch))
        .route("/api/registry", get(api_registry))
        .route("/api/music/toggle", post(api_music_toggle))
        .route("/api/music/next", post(api_music_next))
        .route("/api/music/prev", post(api_music_prev))
        .route("/api/music/rescan", post(api_music_rescan))
        .route("/api/music/volume", post(api_music_volume))
        .route("/api/music/play/{idx}", post(api_music_play_idx))
        .route("/api/phone/enter", post(api_phone_enter))
        .route("/api/phone/exit", post(api_phone_exit))
        .route("/api/phone/exit-app", post(api_phone_exit_app))
        .route("/api/phone/launch/{id}", post(api_phone_launch))
        .with_state(shared)
}

async fn manager_page() -> Html<&'static str> {
    Html(MANAGER_UI_HTML)
}

async fn os_page() -> Html<&'static str> {
    Html(OS_UI_HTML)
}

async fn api_status(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    Json(shared.snapshot_status())
}

async fn api_get_config(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    Json(shared.snapshot_config())
}

async fn api_save_config(
    State(shared): State<Arc<PhoneShared>>,
    Json(cfg): Json<PhoneConfig>,
) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(PhoneCommand::UpdateConfig(cfg));
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

async fn api_list_apps(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    let cfg = shared.snapshot_config();
    let apps_dir = cfg.resolve_apps_dir(&shared.config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
    let active_profile = cfg.effective_active_profile();
    let profile_sets = list_profile_sets(&profiles_dir, &active_profile);
    let apps = shared.snapshot_resolved_apps();
    Json(serde_json::json!({
        "active_profile": active_profile,
        "profile_sets": profile_sets,
        "apps_dir": apps_dir.to_string_lossy(),
        "profiles_dir": profiles_dir.to_string_lossy(),
        "apps": apps,
    }))
}

async fn api_app_icon(
    State(shared): State<Arc<PhoneShared>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let apps = shared.snapshot_resolved_apps();
    let Some(app) = apps.into_iter().find(|a| a.id == id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if app.icon_path.trim().is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(bytes) = std::fs::read(&app.icon_path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let lower = app.icon_path.to_ascii_lowercase();
    let mime = if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else {
        "image/png"
    };
    ([(header::CONTENT_TYPE, mime)], bytes).into_response()
}

async fn api_apps_rescan(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(PhoneCommand::RescanApps);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_apps_install_lpa(
    State(shared): State<Arc<PhoneShared>>,
    body: Bytes,
) -> impl IntoResponse {
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "上传的 .lpa 安装包为空" })),
        );
    }
    let cfg = shared.snapshot_config();
    let apps_dir = cfg.resolve_apps_dir(&shared.config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
    let active_profile = cfg.effective_active_profile();

    let res = tokio::task::spawn_blocking(move || {
        install_lpa_bytes(&body, &apps_dir, &profiles_dir, &active_profile)
    })
    .await;

    match res {
        Ok(Ok(manifest)) => {
            let _ = shared.cmd_tx.send(PhoneCommand::RescanApps);
            (StatusCode::OK, Json(serde_json::json!({ "ok": true, "manifest": manifest })))
        }
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": format!("安装任务异常: {err}") })),
        ),
    }
}

#[derive(Deserialize)]
struct InstallUrlReq {
    url: String,
    #[serde(default)]
    sha256: Option<String>,
}

async fn api_apps_install_url(
    State(shared): State<Arc<PhoneShared>>,
    Json(req): Json<InstallUrlReq>,
) -> impl IntoResponse {
    let cfg = shared.snapshot_config();
    let apps_dir = cfg.resolve_apps_dir(&shared.config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
    let active_profile = cfg.effective_active_profile();

    let res = tokio::task::spawn_blocking(move || {
        install_lpa_from_path_or_url(
            &req.url,
            &apps_dir,
            &profiles_dir,
            &active_profile,
            req.sha256.as_deref(),
        )
    })
    .await;

    match res {
        Ok(Ok(manifest)) => {
            let _ = shared.cmd_tx.send(PhoneCommand::RescanApps);
            (StatusCode::OK, Json(serde_json::json!({ "ok": true, "manifest": manifest })))
        }
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": format!("安装任务异常: {err}") })),
        ),
    }
}

async fn api_apps_remove(
    State(shared): State<Arc<PhoneShared>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cfg = shared.snapshot_config();
    let apps_dir = cfg.resolve_apps_dir(&shared.config_path);
    match remove_installed_app(&apps_dir, &id) {
        Ok(()) => {
            let _ = shared.cmd_tx.send(PhoneCommand::RescanApps);
            (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
    }
}

async fn api_app_save_profile(
    State(shared): State<Arc<PhoneShared>>,
    Path(id): Path<String>,
    Json(profile): Json<AppProfile>,
) -> impl IntoResponse {
    let clean_id = id.trim().to_string();
    if clean_id.is_empty() || clean_id == "music" {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "非法应用 ID" })),
        );
    }
    let _ = shared.cmd_tx.send(PhoneCommand::UpdateAppProfile {
        app_id: clean_id,
        profile,
    });
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

async fn api_app_open_login(
    State(shared): State<Arc<PhoneShared>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let resolved = shared.snapshot_resolved_apps();
    let Some(app) = resolved.iter().find(|a| a.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "未找到该应用" })),
        );
    };
    if app.launch_login_args.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "该应用未声明登录/设置窗口入口" })),
        );
    }
    let _ = shared.cmd_tx.send(PhoneCommand::WebOpenLogin(id));
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SwitchProfileReq {
    profile_set: String,
}

async fn api_profiles_switch(
    State(shared): State<Arc<PhoneShared>>,
    Json(req): Json<SwitchProfileReq>,
) -> impl IntoResponse {
    match validate_profile_set(&req.profile_set) {
        Ok(clean) => {
            let _ = shared.cmd_tx.send(PhoneCommand::SwitchProfileSet(clean.clone()));
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "active_profile": clean })),
            )
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
    }
}

async fn api_registry(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    let url = shared.snapshot_config().registry_url;
    let res = tokio::task::spawn_blocking(move || fetch_registry(&url)).await;
    match res {
        Ok(Ok(entries)) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "entries": entries })),
        ),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err, "entries": [] })),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": format!("{err}"), "entries": [] })),
        ),
    }
}

async fn api_music_toggle(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    shared.music.toggle();
    Json(serde_json::json!({ "ok": true }))
}

async fn api_music_next(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    shared.music.next();
    Json(serde_json::json!({ "ok": true }))
}

async fn api_music_prev(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    shared.music.prev();
    Json(serde_json::json!({ "ok": true }))
}

async fn api_music_rescan(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    shared.music.rescan();
    Json(serde_json::json!({ "ok": true }))
}

#[derive(Deserialize)]
struct VolumeReq {
    volume: u8,
}

async fn api_music_volume(
    State(shared): State<Arc<PhoneShared>>,
    Json(req): Json<VolumeReq>,
) -> impl IntoResponse {
    shared.music.set_volume(req.volume);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_music_play_idx(
    State(shared): State<Arc<PhoneShared>>,
    Path(idx): Path<usize>,
) -> impl IntoResponse {
    shared.music.play_index(idx);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_phone_enter(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(PhoneCommand::WebForceEnterPhone);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_phone_exit(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(PhoneCommand::WebForceExitToNative);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_phone_exit_app(State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(PhoneCommand::WebForceExitApp);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_phone_launch(
    State(shared): State<Arc<PhoneShared>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(PhoneCommand::WebLaunchApp(id));
    Json(serde_json::json!({ "ok": true }))
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(shared): State<Arc<PhoneShared>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_app_socket(socket, shared))
}

async fn handle_app_socket(socket: WebSocket, shared: Arc<PhoneShared>) {
    let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<PhoneToAppMessage>();

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Ok(text) = serde_json::to_string(&msg) {
                if ws_tx.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        }
    });

    let mut registered_id: Option<String> = None;

    while let Some(Ok(frame)) = ws_rx.next().await {
        match frame {
            Message::Text(text) => {
                let Ok(parsed) = serde_json::from_str::<AppToPhoneMessage>(&text) else {
                    tracing::warn!("invalid WS app message: {}", text);
                    continue;
                };
                match parsed {
                    AppToPhoneMessage::Hello {
                        app_id,
                        name,
                        subtitle,
                        accent,
                        disable_hold_exit,
                        background_audio,
                        key_release,
                        capabilities,
                        ..
                    } => {
                        let clean_id = app_id.trim().to_string();
                        if clean_id.is_empty() {
                            continue;
                        }
                        let mut caps = capabilities.unwrap_or_default();
                        if let Some(v) = disable_hold_exit {
                            caps.disable_hold_exit |= v;
                        }
                        if let Some(v) = background_audio {
                            caps.background_audio |= v;
                        }
                        if let Some(v) = key_release {
                            caps.key_release |= v;
                        }
                        registered_id = Some(clean_id.clone());
                        let _ = shared.cmd_tx.send(PhoneCommand::AppConnected {
                            app_id: clean_id,
                            conn_id,
                            name,
                            subtitle,
                            accent,
                            capabilities: caps,
                            tx: out_tx.clone(),
                        });
                    }
                    other => {
                        if let Some(ref app_id) = registered_id {
                            let _ = shared.cmd_tx.send(PhoneCommand::AppMessage {
                                app_id: app_id.clone(),
                                msg: other,
                            });
                        }
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    writer_task.abort();
    if let Some(app_id) = registered_id {
        let _ = shared.cmd_tx.send(PhoneCommand::AppDisconnected { app_id, conn_id });
    }
}
