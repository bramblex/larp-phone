use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::config::{HubConfig, PluginManifest, PluginProfile};
use crate::hub::{HubCommand, HubShared};
use crate::plugins::{
    create_link_plugin, fetch_registry, install_lpp_bytes, install_lpp_from_path_or_url,
    list_profile_sets, remove_installed_plugin, validate_profile_set,
};
use crate::protocol::{HubToPluginMessage, PluginToHubMessage};

const WEBUI_HTML: &str = include_str!("webui.html");
const MAX_LPP_UPLOAD_BYTES: usize = 256 * 1024 * 1024;
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

pub fn build_router(shared: Arc<HubShared>) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/ws", get(ws_upgrade))
        .route("/api/status", get(api_status))
        .route("/api/config", get(api_get_config).post(api_save_config))
        .route("/api/plugins", get(api_list_plugins))
        .route("/api/plugins/rescan", post(api_plugins_rescan))
        .route(
            "/api/plugins/install-lpp",
            post(api_plugins_install_lpp).layer(DefaultBodyLimit::max(MAX_LPP_UPLOAD_BYTES)),
        )
        .route("/api/plugins/install-url", post(api_plugins_install_url))
        .route("/api/plugins/link", post(api_plugins_link))
        .route("/api/plugins/{id}", delete(api_plugins_remove))
        .route("/api/plugins/{id}/remove", post(api_plugins_remove))
        .route("/api/plugins/{id}/profile", post(api_plugin_save_profile))
        .route("/api/plugins/{id}/login", post(api_plugin_open_login))
        .route("/api/profiles/switch", post(api_profiles_switch))
        .route("/api/registry", get(api_registry))
        .route("/api/music/toggle", post(api_music_toggle))
        .route("/api/music/next", post(api_music_next))
        .route("/api/music/prev", post(api_music_prev))
        .route("/api/music/rescan", post(api_music_rescan))
        .route("/api/music/volume", post(api_music_volume))
        .route("/api/music/play/{idx}", post(api_music_play_idx))
        .route("/api/hub/enter", post(api_hub_enter))
        .route("/api/hub/exit", post(api_hub_exit))
        .route("/api/hub/exit-app", post(api_hub_exit_app))
        .route("/api/hub/launch/{id}", post(api_hub_launch))
        .with_state(shared)
}

async fn index_page() -> Html<&'static str> {
    Html(WEBUI_HTML)
}

async fn api_status(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    Json(shared.snapshot_status())
}

async fn api_get_config(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    Json(shared.snapshot_config())
}

async fn api_save_config(
    State(shared): State<Arc<HubShared>>,
    Json(cfg): Json<HubConfig>,
) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(HubCommand::UpdateConfig(cfg));
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

async fn api_list_plugins(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    let cfg = shared.snapshot_config();
    let plugins_dir = cfg.resolve_plugins_dir(&shared.config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
    let active_profile = cfg.effective_active_profile();
    let profile_sets = list_profile_sets(&profiles_dir, &active_profile);
    let plugins = shared.snapshot_resolved_plugins();
    Json(serde_json::json!({
        "active_profile": active_profile,
        "profile_sets": profile_sets,
        "plugins_dir": plugins_dir.to_string_lossy(),
        "profiles_dir": profiles_dir.to_string_lossy(),
        "plugins": plugins,
    }))
}

async fn api_plugins_rescan(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(HubCommand::RescanPlugins);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_plugins_install_lpp(
    State(shared): State<Arc<HubShared>>,
    body: Bytes,
) -> impl IntoResponse {
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "上传的安装包为空" })),
        );
    }
    let cfg = shared.snapshot_config();
    let plugins_dir = cfg.resolve_plugins_dir(&shared.config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
    let active_profile = cfg.effective_active_profile();

    let res = tokio::task::spawn_blocking(move || {
        install_lpp_bytes(&body, &plugins_dir, &profiles_dir, &active_profile)
    })
    .await;

    match res {
        Ok(Ok(manifest)) => {
            let _ = shared.cmd_tx.send(HubCommand::RescanPlugins);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "manifest": manifest })),
            )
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

async fn api_plugins_install_url(
    State(shared): State<Arc<HubShared>>,
    Json(req): Json<InstallUrlReq>,
) -> impl IntoResponse {
    let cfg = shared.snapshot_config();
    let plugins_dir = cfg.resolve_plugins_dir(&shared.config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
    let active_profile = cfg.effective_active_profile();

    let res = tokio::task::spawn_blocking(move || {
        install_lpp_from_path_or_url(
            &req.url,
            &plugins_dir,
            &profiles_dir,
            &active_profile,
            req.sha256.as_deref(),
        )
    })
    .await;

    match res {
        Ok(Ok(manifest)) => {
            let _ = shared.cmd_tx.send(HubCommand::RescanPlugins);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "manifest": manifest })),
            )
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

async fn api_plugins_link(
    State(shared): State<Arc<HubShared>>,
    Json(manifest): Json<PluginManifest>,
) -> impl IntoResponse {
    let cfg = shared.snapshot_config();
    let plugins_dir = cfg.resolve_plugins_dir(&shared.config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
    let active_profile = cfg.effective_active_profile();

    match create_link_plugin(&plugins_dir, &profiles_dir, &active_profile, manifest) {
        Ok(saved) => {
            let _ = shared.cmd_tx.send(HubCommand::RescanPlugins);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "manifest": saved })),
            )
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
    }
}

async fn api_plugins_remove(
    State(shared): State<Arc<HubShared>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cfg = shared.snapshot_config();
    let plugins_dir = cfg.resolve_plugins_dir(&shared.config_path);
    match remove_installed_plugin(&plugins_dir, &id) {
        Ok(()) => {
            let _ = shared.cmd_tx.send(HubCommand::RescanPlugins);
            (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        ),
    }
}

async fn api_plugin_save_profile(
    State(shared): State<Arc<HubShared>>,
    Path(id): Path<String>,
    Json(profile): Json<PluginProfile>,
) -> impl IntoResponse {
    let clean_id = id.trim().to_string();
    if clean_id.is_empty() || clean_id == "music" {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "非法插件 ID" })),
        );
    }
    let _ = shared.cmd_tx.send(HubCommand::UpdatePluginProfile {
        app_id: clean_id,
        profile,
    });
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

async fn api_plugin_open_login(
    State(shared): State<Arc<HubShared>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let resolved = shared.snapshot_resolved_plugins();
    let Some(plugin) = resolved.iter().find(|p| p.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "未找到该插件" })),
        );
    };
    if plugin.launch_login_args.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "该插件未声明 login_args 外部登录入口" })),
        );
    }
    let _ = shared.cmd_tx.send(HubCommand::WebOpenLogin(id));
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SwitchProfileReq {
    profile_set: String,
}

async fn api_profiles_switch(
    State(shared): State<Arc<HubShared>>,
    Json(req): Json<SwitchProfileReq>,
) -> impl IntoResponse {
    match validate_profile_set(&req.profile_set) {
        Ok(clean) => {
            let _ = shared.cmd_tx.send(HubCommand::SwitchProfileSet(clean.clone()));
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

async fn api_registry(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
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

async fn api_music_toggle(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    shared.music.toggle();
    Json(serde_json::json!({ "ok": true }))
}

async fn api_music_next(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    shared.music.next();
    Json(serde_json::json!({ "ok": true }))
}

async fn api_music_prev(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    shared.music.prev();
    Json(serde_json::json!({ "ok": true }))
}

async fn api_music_rescan(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    shared.music.rescan();
    Json(serde_json::json!({ "ok": true }))
}

#[derive(Deserialize)]
struct VolumeReq {
    volume: u8,
}

async fn api_music_volume(
    State(shared): State<Arc<HubShared>>,
    Json(req): Json<VolumeReq>,
) -> impl IntoResponse {
    shared.music.set_volume(req.volume);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_music_play_idx(
    State(shared): State<Arc<HubShared>>,
    Path(idx): Path<usize>,
) -> impl IntoResponse {
    shared.music.play_index(idx);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_hub_enter(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(HubCommand::WebForceEnterHub);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_hub_exit(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(HubCommand::WebForceExitToNative);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_hub_exit_app(State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(HubCommand::WebForceExitApp);
    Json(serde_json::json!({ "ok": true }))
}

async fn api_hub_launch(
    State(shared): State<Arc<HubShared>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let _ = shared.cmd_tx.send(HubCommand::WebLaunchApp(id));
    Json(serde_json::json!({ "ok": true }))
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(shared): State<Arc<HubShared>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_plugin_socket(socket, shared))
}

async fn handle_plugin_socket(socket: WebSocket, shared: Arc<HubShared>) {
    let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<HubToPluginMessage>();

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
                let Ok(parsed) = serde_json::from_str::<PluginToHubMessage>(&text) else {
                    tracing::warn!("invalid WS plugin message: {}", text);
                    continue;
                };
                match parsed {
                    PluginToHubMessage::Hello {
                        app_id,
                        name,
                        subtitle,
                        accent,
                        shm_name,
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
                        let _ = shared.cmd_tx.send(HubCommand::PluginConnected {
                            app_id: clean_id,
                            conn_id,
                            name,
                            subtitle,
                            accent,
                            shm_name,
                            capabilities: caps,
                            tx: out_tx.clone(),
                        });
                    }
                    other => {
                        if let Some(ref app_id) = registered_id {
                            let _ = shared.cmd_tx.send(HubCommand::PluginMessage {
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
        let _ = shared.cmd_tx.send(HubCommand::PluginDisconnected { app_id, conn_id });
    }
}
