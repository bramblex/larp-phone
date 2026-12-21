mod config;
mod hub;
mod input;
mod music;
mod plugins;
mod protocol;
mod render;
mod server;
mod shm;

use std::collections::HashMap;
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
use crate::plugins::{
    install_lpp_from_path_or_url, list_profile_sets, remove_installed_plugin, resolve_all_plugins,
    validate_profile_set,
};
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

fn parse_args(args: &[String]) -> CliArgs {
    let mut out = CliArgs {
        config: None,
        port: None,
        watch_pid: None,
        always_open: false,
        open_ui: false,
        stream_shm: DEFAULT_STREAM_SHM.into(),
        status_shm: DEFAULT_STATUS_SHM.into(),
    };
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

/// Handles `phone-hub plugin <install|remove|list|profile>` subcommands synchronously.
fn run_plugin_cli(args: &[String]) -> i32 {
    let mut config_arg: Option<PathBuf> = None;
    let mut sha256_arg: Option<String> = None;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" if i + 1 < args.len() => {
                config_arg = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--sha256" if i + 1 < args.len() => {
                sha256_arg = Some(args[i + 1].clone());
                i += 2;
            }
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }

    let config_path = resolve_config_path(config_arg);
    let mut cfg = HubConfig::load_or_default(&config_path);
    let plugins_dir = cfg.resolve_plugins_dir(&config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&config_path);
    let active_profile = cfg.effective_active_profile();

    match positional.first().map(|s| s.as_str()) {
        Some("list") | None => {
            let list = resolve_all_plugins(&cfg, &config_path, &HashMap::new(), &HashMap::new());
            println!("Active profile: {active_profile}");
            println!("Plugins dir   : {}", plugins_dir.display());
            println!("Profiles dir  : {}", profiles_dir.display());
            if list.is_empty() {
                println!("(暂无插件)");
            } else {
                for p in list {
                    println!(
                        "  {:<18} {:<10} {:<8} enabled={:<5} {}",
                        p.id,
                        format!("{:?}", p.source),
                        p.version,
                        p.enabled,
                        p.name
                    );
                }
            }
            0
        }
        Some("install") => {
            let Some(src) = positional.get(1) else {
                eprintln!("Usage: phone-hub plugin install <path.lpp | url> [--sha256 <hex>] [--config <path>]");
                return 2;
            };
            match install_lpp_from_path_or_url(
                src,
                &plugins_dir,
                &profiles_dir,
                &active_profile,
                sha256_arg.as_deref(),
            ) {
                Ok(mf) => {
                    println!(
                        "Installed plugin '{}' ({}) v{} -> {}",
                        mf.id,
                        mf.name,
                        mf.version,
                        plugins_dir.join(&mf.id).display()
                    );
                    0
                }
                Err(err) => {
                    eprintln!("Error: {err}");
                    1
                }
            }
        }
        Some("remove") | Some("uninstall") => {
            let Some(id) = positional.get(1) else {
                eprintln!("Usage: phone-hub plugin remove <id> [--config <path>]");
                return 2;
            };
            match remove_installed_plugin(&plugins_dir, id) {
                Ok(()) => {
                    println!("Removed plugin '{id}' (profiles preserved under {}).", profiles_dir.display());
                    0
                }
                Err(err) => {
                    eprintln!("Error: {err}");
                    1
                }
            }
        }
        Some("profile") => match positional.get(1).map(|s| s.as_str()) {
            Some("list") | None => {
                let sets = list_profile_sets(&profiles_dir, &active_profile);
                for s in sets {
                    let marker = if s == active_profile { "*" } else { " " };
                    println!("{marker} {s}");
                }
                0
            }
            Some("use") => {
                let Some(target) = positional.get(2) else {
                    eprintln!("Usage: phone-hub plugin profile use <profile_set> [--config <path>]");
                    return 2;
                };
                match validate_profile_set(target) {
                    Ok(clean) => {
                        let _ = std::fs::create_dir_all(profiles_dir.join(&clean));
                        cfg.active_profile = clean.clone();
                        if let Err(err) = cfg.save(&config_path) {
                            eprintln!("Failed to save config: {err}");
                            return 1;
                        }
                        println!("Switched active profile to '{clean}'.");
                        0
                    }
                    Err(err) => {
                        eprintln!("Error: {err}");
                        1
                    }
                }
            }
            _ => {
                eprintln!("Usage: phone-hub plugin profile <list | use <name>>");
                2
            }
        },
        _ => {
            eprintln!("Usage: phone-hub plugin <list | install <path|url> | remove <id> | profile <list|use>>");
            2
        }
    }
}

#[tokio::main]
async fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(|s| s.as_str()) == Some("plugin") {
        let code = run_plugin_cli(&raw_args[1..]);
        std::process::exit(code);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = parse_args(&raw_args);
    let config_path = resolve_config_path(cli.config);
    let mut cfg = HubConfig::load_or_default(&config_path);
    if let Some(p) = cli.port {
        cfg.server.port = p;
    }
    let port = cfg.server.port;
    let active_profile = cfg.effective_active_profile();
    let profile_sets = list_profile_sets(&cfg.resolve_profiles_dir(&config_path), &active_profile);
    let initial_plugins = resolve_all_plugins(&cfg, &config_path, &HashMap::new(), &HashMap::new());

    let cache_dir = config_path.parent().map(|p| p.to_path_buf());
    let music = MusicEngine::start(&cfg.music, cache_dir);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<HubCommand>();
    let init_status = HubStatusSnapshot {
        state: if cli.always_open {
            PhoneState::HubHome
        } else {
            PhoneState::Closed
        },
        view: HubView::Desktop,
        active_plugin_id: None,
        active_profile,
        profile_sets,
        server_port: port,
        connected_plugins: Vec::new(),
        music: music.snapshot(),
    };

    let shared = Arc::new(HubShared {
        config_path: config_path.clone(),
        config: Mutex::new(cfg),
        resolved_plugins: Mutex::new(initial_plugins),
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
                        let res = unsafe { WaitForSingleObject(h, 200) };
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
