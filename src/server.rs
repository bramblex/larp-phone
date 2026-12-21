use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::config::HubConfig;
use crate::hub::{HubCommand, HubShared};
use crate::protocol::{HubToPluginMessage, PluginToHubMessage};

const WEBUI_HTML: &str = include_str!("webui.html");

pub fn build_router(shared: Arc<HubShared>) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/ws", get(ws_upgrade))
        .route("/api/status", get(api_status))
        .route("/api/config", get(api_get_config).post(api_save_config))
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
    let _ = shared.cmd_tx.send(HubCommand::UpdateConfig(cfg.clone()));
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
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
                        shm_name,
                        ..
                    } => {
                        let clean_id = app_id.trim().to_string();
                        if clean_id.is_empty() {
                            continue;
                        }
                        registered_id = Some(clean_id.clone());
                        let _ = shared.cmd_tx.send(HubCommand::PluginConnected {
                            app_id: clean_id,
                            name,
                            shm_name,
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
        let _ = shared.cmd_tx.send(HubCommand::PluginDisconnected { app_id });
    }
}
