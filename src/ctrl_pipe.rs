use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use larp_phone_protocol::{AppToPhoneMessage, PhoneToAppMessage};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{mpsc, watch};

use crate::phone::{PhoneCommand, PhoneShared};

const CTRL_PIPE_BUFFER_BYTES: u32 = 64 * 1024;
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

fn create_ctrl_pipe_instance(pipe_name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first)
        .access_inbound(true)
        .access_outbound(true)
        .in_buffer_size(CTRL_PIPE_BUFFER_BYTES)
        .out_buffer_size(CTRL_PIPE_BUFFER_BYTES);
    opts.create(pipe_name)
}

/// Checks if the control pipe can be exclusively created as the first instance (single-instance guard).
/// Returns the ready-to-serve first `NamedPipeServer` instance on success.
pub fn bind_first_ctrl_pipe(pipe_name: &str) -> std::io::Result<NamedPipeServer> {
    create_ctrl_pipe_instance(pipe_name, true)
}

/// Single-endpoint multi-instance duplex Windows Named Pipe control server (`\\.\pipe\LarpPhoneCtrl`).
/// Speaks newline-delimited JSON (NDJSON) in both directions — completely replaces WebSocket/TCP
/// and stays 100% isolated from video frame-pipe backpressure.
pub async fn run_ctrl_pipe_server(
    pipe_name: String,
    mut server: NamedPipeServer,
    shared: Arc<PhoneShared>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tracing::info!("CtrlPipeServer listening on {} (duplex NDJSON)", pipe_name);

    loop {
        let connected = tokio::select! {
            res = server.connect() => match res {
                Ok(()) => server,
                Err(err) => {
                    tracing::warn!("ctrl pipe connect error on {}: {}", pipe_name, err);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        // Immediately replenish the next waiting instance BEFORE spawning the handler
        server = match create_ctrl_pipe_instance(&pipe_name, false) {
            Ok(next) => next,
            Err(err) => {
                tracing::error!("failed to create next ctrl pipe instance on {}: {}", pipe_name, err);
                break;
            }
        };

        let shared_client = Arc::clone(&shared);
        let shutdown_client = shutdown_rx.clone();
        tokio::spawn(async move {
            handle_ctrl_client(connected, shared_client, shutdown_client).await;
        });
    }
}

async fn handle_ctrl_client(
    pipe: NamedPipeServer,
    shared: Arc<PhoneShared>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    let (read_half, mut write_half) = tokio::io::split(pipe);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<PhoneToAppMessage>();

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Ok(mut text) = serde_json::to_string(&msg) {
                text.push('\n');
                if write_half.write_all(text.as_bytes()).await.is_err() {
                    break;
                }
                let _ = write_half.flush().await;
            }
        }
    });

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut registered_id: Option<String> = None;

    loop {
        line.clear();
        let n = tokio::select! {
            res = reader.read_line(&mut line) => match res {
                Ok(n) => n,
                Err(_) => 0,
            },
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<AppToPhoneMessage>(trimmed) else {
            tracing::warn!("invalid ctrl pipe NDJSON message: {}", trimmed);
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

    writer_task.abort();
    if let Some(app_id) = registered_id {
        let _ = shared.cmd_tx.send(PhoneCommand::AppDisconnected { app_id, conn_id });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PhoneConfig;
    use crate::music::MusicEngine;
    use crate::phone::{HomeView, PhoneState, PhoneStatusSnapshot};
    use larp_phone_protocol::{CtrlPipeClient, LogicalKey, PHONE_PROTOCOL_VERSION};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn duplex_ndjson_ctrl_pipe_exchanges_hello_welcome_and_input() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pipe_name = format!(r"\\.\pipe\LarpPhoneCtrlTest_{nonce}");
        let first = bind_first_ctrl_pipe(&pipe_name).expect("bind first ctrl pipe");

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let cfg = PhoneConfig::default();
        let music = MusicEngine::start(&cfg.music, None);
        let shared = Arc::new(PhoneShared {
            config_path: PathBuf::from("test.json"),
            config: Mutex::new(cfg),
            resolved_apps: Mutex::new(Vec::new()),
            status: Mutex::new(PhoneStatusSnapshot {
                state: PhoneState::PhoneHome,
                view: HomeView::Desktop,
                active_app_id: None,
                active_profile: "default".into(),
                profile_sets: vec!["default".into()],
                server_port: 0,
                ctrl_pipe: pipe_name.clone(),
                frame_pipe: larp_phone_protocol::DEFAULT_FRAME_PIPE.into(),
                connected_apps: Vec::new(),
                locale: larp_phone_protocol::LOCALE_ZH_CN.into(),
                locale_pref: larp_phone_protocol::LOCALE_AUTO.into(),
                game_locale: None,
                music: music.snapshot(),
            }),
            music,
            cmd_tx,
        });

        let (shut_tx, shut_rx) = watch::channel(false);
        let srv_pipe = pipe_name.clone();
        let srv_task = tokio::spawn(run_ctrl_pipe_server(srv_pipe, first, shared, shut_rx));

        let client_task = tokio::task::spawn_blocking(move || {
            let mut client = CtrlPipeClient::new(pipe_name);
            client.connect().expect("connect ctrl pipe");
            client
                .send_line(
                    &serde_json::json!({
                        "type": "hello",
                        "protocol_version": PHONE_PROTOCOL_VERSION,
                        "app_id": "unit-demo"
                    })
                    .to_string(),
                )
                .expect("send hello");

            let mut got_input = false;
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                if let Ok(lines) = client.poll_lines() {
                    for l in lines {
                        let v: serde_json::Value = serde_json::from_str(&l).unwrap();
                        if v.get("type").and_then(|x| x.as_str()) == Some("input")
                            && v.get("key").and_then(|x| x.as_str()) == Some("rb")
                        {
                            got_input = true;
                            client
                                .send_line(&serde_json::json!({ "type": "pong", "ts": 777 }).to_string())
                                .unwrap();
                        }
                    }
                    if got_input {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            assert!(got_input, "client must receive duplex input over ctrl pipe");
            client.close();
        });

        // Receive AppConnected and push a duplex Input message back immediately
        let conn_cmd = tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
            .await
            .expect("receive connect")
            .unwrap();
        match conn_cmd {
            PhoneCommand::AppConnected { app_id, tx, .. } => {
                assert_eq!(app_id, "unit-demo");
                tx.send(PhoneToAppMessage::Input {
                    key: LogicalKey::Rb,
                    phase: "press".into(),
                    repeat: false,
                })
                .unwrap();
            }
            _ => panic!("expected AppConnected"),
        }

        let pong_cmd = tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
            .await
            .expect("receive pong")
            .unwrap();
        match pong_cmd {
            PhoneCommand::AppMessage { app_id, msg } => {
                assert_eq!(app_id, "unit-demo");
                assert!(matches!(msg, AppToPhoneMessage::Pong { ts: 777 }));
            }
            _ => panic!("expected Pong AppMessage"),
        }

        client_task.await.unwrap();
        let _ = shut_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(1), srv_task).await;
    }
}
