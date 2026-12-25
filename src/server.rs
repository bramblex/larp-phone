use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use larp_phone_protocol::{AppProfile, HudPriority, LOCALE_ZH_CN};
use serde::Deserialize;

use crate::apps::{
    fetch_registry, install_lpa_bytes, install_lpa_from_path_or_url, list_profile_sets,
    remove_installed_app, save_apps_order, validate_profile_set,
};
use crate::config::PhoneConfig;
use crate::phone::{PhoneCommand, PhoneShared};

const OS_UI_HTML: &str = include_str!(concat!(env!("OUT_DIR"), "/os_ui.html"));
const MANAGER_UI_HTML: &str = include_str!(concat!(env!("OUT_DIR"), "/manager_ui.html"));
const MAX_LPA_UPLOAD_BYTES: usize = 256 * 1024 * 1024;

pub fn build_router(shared: Arc<PhoneShared>) -> Router {
    Router::new()
        .route("/", get(manager_page))
        .route("/os", get(os_page))
        .route("/api/status", get(api_status))
        .route("/api/config", get(api_get_config).post(api_save_config))
        .route("/api/apps", get(api_list_apps))
        .route("/api/apps/{id}/icon", get(api_app_icon))
        .route("/api/apps/rescan", post(api_apps_rescan))
        .route("/api/apps/reorder", post(api_apps_reorder))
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
        .route("/api/overlay/notify", post(api_overlay_notify))
        .route("/api/system/pick-folder", post(api_pick_folder))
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

#[derive(Deserialize)]
struct ReorderAppsReq {
    order: Vec<String>,
}

async fn api_apps_reorder(
    State(shared): State<Arc<PhoneShared>>,
    Json(req): Json<ReorderAppsReq>,
) -> impl IntoResponse {
    if req.order.is_empty() {
        let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": if is_zh { "排序列表不能为空" } else { "Order list cannot be empty" }
            })),
        );
    }
    let cfg = shared.snapshot_config();
    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
    let active_profile = cfg.effective_active_profile();
    match save_apps_order(&profiles_dir, &active_profile, &req.order) {
        Ok(updated) => {
            // Immediately apply the new sort order to the cached list so the next GET /api/apps never flickers
            {
                let mut apps = shared.resolved_apps.lock().unwrap_or_else(|e| e.into_inner());
                let pos_map: std::collections::HashMap<&str, i32> = req
                    .order
                    .iter()
                    .enumerate()
                    .map(|(i, id)| (id.as_str(), ((i as i32) + 1) * 10))
                    .collect();
                for app in apps.iter_mut() {
                    if let Some(&ord) = pos_map.get(app.id.as_str()) {
                        app.sort_order = ord;
                        app.profile.sort_order = ord;
                    }
                }
                apps.sort_by(|a, b| a.sort_order.cmp(&b.sort_order).then_with(|| a.id.cmp(&b.id)));
            }
            let _ = shared.cmd_tx.send(PhoneCommand::AppsReordered);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "updated": updated })),
            )
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
    }
}

async fn api_apps_install_lpa(
    State(shared): State<Arc<PhoneShared>>,
    body: Bytes,
) -> impl IntoResponse {
    if body.is_empty() {
        let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": if is_zh { "上传的 .lpa 安装包为空" } else { "Uploaded .lpa package is empty" }
            })),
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
        Err(err) => {
            let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "ok": false,
                    "error": if is_zh { format!("安装任务异常: {err}") } else { format!("Install task failed: {err}") }
                })),
            )
        }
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
        Err(err) => {
            let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "ok": false,
                    "error": if is_zh { format!("安装任务异常: {err}") } else { format!("Install task failed: {err}") }
                })),
            )
        }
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
        let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": if is_zh { "非法应用 ID" } else { "Invalid app ID" }
            })),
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
        let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "ok": false,
                "error": if is_zh { "未找到该应用" } else { "App not found" }
            })),
        );
    };
    if app.launch_login_args.is_empty() {
        let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": if is_zh { "该应用未声明登录/设置窗口入口" } else { "App does not declare a login/settings window" }
            })),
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

#[derive(Deserialize)]
struct OverlayNotifyReq {
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    app_name: Option<String>,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    accent: Option<String>,
    #[serde(default)]
    tag: Option<String>,
}

async fn api_overlay_notify(
    State(shared): State<Arc<PhoneShared>>,
    Json(req): Json<OverlayNotifyReq>,
) -> impl IntoResponse {
    if req.title.trim().is_empty() && req.body.trim().is_empty() {
        let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": if is_zh { "通知标题和内容不能同时为空" } else { "Notification title and body cannot both be empty" }
            })),
        );
    }
    let priority = req
        .priority
        .as_deref()
        .map(HudPriority::from_str_lossy)
        .unwrap_or(HudPriority::Normal);
    let _ = shared.cmd_tx.send(PhoneCommand::PushNotification {
        app_id: req.app_id,
        app_name: req.app_name.unwrap_or_else(|| "Vice Phone".to_string()),
        title: req.title,
        body: req.body,
        priority,
        duration_ms: req.duration_ms,
        accent: req.accent,
        tag: req.tag,
    });
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct PickFolderReq {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    initial_dir: Option<String>,
}

async fn api_pick_folder(
    State(shared): State<Arc<PhoneShared>>,
    Json(req): Json<PickFolderReq>,
) -> impl IntoResponse {
    let is_zh = shared.effective_locale() == LOCALE_ZH_CN;
    let title = req
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| if is_zh { "选择文件夹" } else { "Select Folder" }.to_string());
    let initial = req
        .initial_dir
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from);
    let picked = tokio::task::spawn_blocking(move || {
        larp_webview::pick_folder_dialog(&title, initial.as_deref())
    })
    .await
    .ok()
    .flatten();
    match picked {
        Some(p) => Json(serde_json::json!({
            "ok": true,
            "path": p.to_string_lossy(),
        })),
        None => Json(serde_json::json!({
            "ok": false,
            "cancelled": true,
        })),
    }
}
