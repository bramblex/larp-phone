mod config;
mod hub;
mod input;
mod music;
mod protocol;
mod render;
mod server;
mod shm;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

const SYNCHRONIZE: u32 = 0x0010_0000;

use crate::config::{HubConfig, resolve_config_path};
use crate::hub::{HubCommand, HubRuntimeOptions, HubShared, HubStatusSnapshot, HubView, PhoneState, run_hub_loop};
use crate::music::MusicEngine;
use crate::protocol::{DEFAULT_STATUS_SHM, DEFAULT_STREAM_SHM};

struct CliArgs {
    config: Option<PathBuf>,
    port: Option<u16>,
    watch_pid: Option<u32>,
    always_open: bool,
    open_ui: bool,
    stream_shm: String,
    status_shm: String,
}

fn parse_args() -> CliArgs {
    let mut out = CliArgs {
        config: None,
        port: None,
        watch_pid: None,
        always_open: false,
        open_ui: false,
        stream_shm: DEFAULT_STREAM_SHM.into(),
        status_shm: DEFAULT_STATUS_SHM.into(),
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" if i + 1 < args.len() => {
                out.config = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--port" if i + 1 < args.len() => {
                out.port = args[i + 1].parse().ok();
                i += 2;
            }
            "--watch-pid" if i + 1 < args.len() => {
                out.watch_pid = args[i + 1].parse().ok();
                i += 2;
            }
            "--shm" if i + 1 < args.len() => {
                out.stream_shm = args[i + 1].clone();
                i += 2;
            }
            "--status-shm" if i + 1 < args.len() => {
                out.status_shm = args[i + 1].clone();
                i += 2;
            }
            "--always-open" => {
                out.always_open = true;
                i += 1;
            }
            "--open-ui" => {
                out.open_ui = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = parse_args();
    let config_path = resolve_config_path(cli.config);
    let mut cfg = HubConfig::load_or_default(&config_path);
    if let Some(p) = cli.port {
        cfg.server.port = p;
    }
    let port = cfg.server.port;

    let music = MusicEngine::start(&cfg.music);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<HubCommand>();
    let init_status = HubStatusSnapshot {
        state: if cli.always_open {
            PhoneState::HubHome
        } else {
            PhoneState::Closed
        },
        view: HubView::Desktop,
        active_plugin_id: None,
        server_port: port,
        connected_plugins: Vec::new(),
        music: music.snapshot(),
    };

    let shared = Arc::new(HubShared {
        config_path: config_path.clone(),
        config: Mutex::new(cfg),
        status: Mutex::new(init_status),
        music,
        cmd_tx: cmd_tx.clone(),
    });

    // Spawn HTTP Config WebUI + WebSocket Plugin Bus
    let router = server::build_router(Arc::clone(&shared));
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!("cannot bind http/ws on {}: {}", addr, err);
            if cli.open_ui {
                open_browser(&format!("http://127.0.0.1:{}/", port));
            }
            return;
        }
    };
    tracing::info!("Phone Hub WebUI: http://127.0.0.1:{}/  |  Plugin WS: ws://127.0.0.1:{}/ws", port, port);

    if cli.open_ui {
        open_browser(&format!("http://127.0.0.1:{}/", port));
    }

    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // Watch target game PID if supplied (exit cleanly when game terminates)
    if let Some(pid) = cli.watch_pid {
        let tx_watch = cmd_tx.clone();
        std::thread::Builder::new()
            .name("phone-hub-pid-watch".into())
            .spawn(move || {
                let h = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
                if !h.is_null() {
                    loop {
                        let res = unsafe { WaitForSingleObject(h, 500) };
                        if res == WAIT_OBJECT_0 {
                            let _ = tx_watch.send(HubCommand::Shutdown);
                            break;
                        }
                    }
                    unsafe { CloseHandle(h) };
                }
            })
            .ok();
    }

    // Handle Ctrl+C gracefully
    {
        let tx_sig = cmd_tx.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = tx_sig.send(HubCommand::Shutdown);
        });
    }

    let hub_opts = HubRuntimeOptions {
        stream_shm: cli.stream_shm,
        status_shm: cli.status_shm,
        always_open: cli.always_open,
        watch_pid: cli.watch_pid,
    };

    let hub_shared = Arc::clone(&shared);
    let hub_join = tokio::task::spawn_blocking(move || {
        run_hub_loop(hub_shared, cmd_rx, hub_opts);
    });

    let _ = hub_join.await;
    server_task.abort();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

fn open_browser(url: &str) {
    let _ = std::process::Command::new("cmd.exe")
        .args(["/C", "start", "", url])
        .spawn();
}
