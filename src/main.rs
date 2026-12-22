mod apps;
mod config;
mod frame_pipe;
mod input;
mod music;
mod phone;
mod server;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use larp_phone_protocol::shm::ShmWriter;
use larp_phone_protocol::{
    DEFAULT_FRAME_PIPE, DEFAULT_HEIGHT, DEFAULT_STATUS_SHM, DEFAULT_STREAM_SHM, DEFAULT_WIDTH,
};
use larp_webview::{OsWebViewHandle, WebAppHostArgs, run_manager_window, run_os_webview_host, run_webapp_host};
use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

const SYNCHRONIZE: u32 = 0x0010_0000;

use crate::apps::{
    install_lpa_from_path_or_url, list_profile_sets, remove_installed_app, resolve_all_apps,
    validate_profile_set,
};
use crate::config::{PhoneConfig, resolve_config_path};
use crate::frame_pipe::{FramePipeCoordinator, run_frame_pipe_server};
use crate::music::MusicEngine;
use crate::phone::{
    HomeView, PhoneCommand, PhoneRuntimeOptions, PhoneShared, PhoneState, PhoneStatusSnapshot,
    run_phone_loop,
};

struct CliArgs {
    config: Option<PathBuf>,
    port: Option<u16>,
    watch_pid: Option<u32>,
    always_open: bool,
    open_ui: bool,
    stream_shm: String,
    status_shm: String,
    frame_pipe: String,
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
        frame_pipe: DEFAULT_FRAME_PIPE.into(),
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
            "--frame-pipe" if i + 1 < args.len() => {
                out.frame_pipe = args[i + 1].clone();
                i += 2;
            }
            "--always-open" => {
                out.always_open = true;
                i += 1;
            }
            "--open-ui" | "--open-manager" => {
                out.open_ui = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

fn run_webapp_host_cli(args: &[String]) -> i32 {
    let mut manifest_path: Option<PathBuf> = None;
    let mut login_mode = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" if i + 1 < args.len() => {
                manifest_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--mode" if i + 1 < args.len() => {
                login_mode = args[i + 1].eq_ignore_ascii_case("login");
                i += 2;
            }
            "--login" => {
                login_mode = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    let Some(manifest_path) = manifest_path else {
        eprintln!("Usage: larp-phone webapp-host --manifest <app.json> [--mode phone|login]");
        return 2;
    };
    run_webapp_host(WebAppHostArgs {
        manifest_path,
        login_mode,
    })
}

fn run_manager_cli(args: &[String]) -> i32 {
    let mut config_arg: Option<PathBuf> = None;
    let mut port_override: Option<u16> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" if i + 1 < args.len() => {
                config_arg = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--port" if i + 1 < args.len() => {
                port_override = args[i + 1].parse().ok();
                i += 2;
            }
            _ => i += 1,
        }
    }
    let config_path = resolve_config_path(config_arg);
    let cfg = PhoneConfig::load_or_default(&config_path);
    let port = port_override.unwrap_or(cfg.server.port);
    let webview_dir = cfg.resolve_manager_webview_dir(&config_path);
    run_manager_window(port, webview_dir)
}

fn run_app_cli(args: &[String]) -> i32 {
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
    let mut cfg = PhoneConfig::load_or_default(&config_path);
    let apps_dir = cfg.resolve_apps_dir(&config_path);
    let profiles_dir = cfg.resolve_profiles_dir(&config_path);
    let active_profile = cfg.effective_active_profile();

    match positional.first().map(|s| s.as_str()) {
        Some("list") | None => {
            let list = resolve_all_apps(&cfg, &config_path, &HashMap::new(), &HashMap::new());
            println!("Active profile: {active_profile}");
            println!("Apps dir      : {}", apps_dir.display());
            println!("Profiles dir  : {}", profiles_dir.display());
            if list.is_empty() {
                println!("(暂无已安装 LarpPhoneApp)");
            } else {
                for a in list {
                    println!(
                        "  {:<18} {:<8} {:<8} enabled={:<5} {}",
                        a.id,
                        format!("{:?}", a.runtime),
                        a.version,
                        a.enabled,
                        a.name
                    );
                }
            }
            0
        }
        Some("install") => {
            let Some(src) = positional.get(1) else {
                eprintln!("Usage: larp-phone app install <path.lpa | url> [--sha256 <hex>] [--config <path>]");
                return 2;
            };
            match install_lpa_from_path_or_url(
                src,
                &apps_dir,
                &profiles_dir,
                &active_profile,
                sha256_arg.as_deref(),
            ) {
                Ok(mf) => {
                    println!(
                        "Installed LarpPhoneApp '{}' ({}) v{} [{:?}] -> {}",
                        mf.id,
                        mf.name,
                        mf.version,
                        mf.runtime,
                        apps_dir.join(&mf.id).display()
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
                eprintln!("Usage: larp-phone app remove <id> [--config <path>]");
                return 2;
            };
            match remove_installed_app(&apps_dir, id) {
                Ok(()) => {
                    println!("Removed LarpPhoneApp '{id}' (profiles preserved under {}).", profiles_dir.display());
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
                for s in list_profile_sets(&profiles_dir, &active_profile) {
                    let marker = if s == active_profile { "*" } else { " " };
                    println!("{marker} {s}");
                }
                0
            }
            Some("use") => {
                let Some(target) = positional.get(2) else {
                    eprintln!("Usage: larp-phone app profile use <profile_set> [--config <path>]");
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
                eprintln!("Usage: larp-phone app profile <list | use <name>>");
                2
            }
        },
        _ => {
            eprintln!("Usage: larp-phone app <list | install <path|url> | remove <id> | profile <list|use>>");
            2
        }
    }
}

fn spawn_manager_window_process(config_path: &Path, port: u16) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = Command::new(exe)
        .args([
            "manager",
            "--config",
            &config_path.to_string_lossy(),
            "--port",
            &port.to_string(),
        ])
        .spawn();
}

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();

    match raw_args.first().map(|s| s.as_str()) {
        Some("app") => {
            std::process::exit(run_app_cli(&raw_args[1..]));
        }
        Some("webapp-host") => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .init();
            std::process::exit(run_webapp_host_cli(&raw_args[1..]));
        }
        Some("manager") => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .init();
            std::process::exit(run_manager_cli(&raw_args[1..]));
        }
        _ => {}
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = parse_args(&raw_args);
    let config_path = resolve_config_path(cli.config);
    let mut cfg = PhoneConfig::load_or_default(&config_path);
    if let Some(p) = cli.port {
        cfg.server.port = p;
    }
    let port = cfg.server.port;
    let os_webview_dir = cfg.resolve_os_webview_dir(&config_path);
    let active_profile = cfg.effective_active_profile();
    let profile_sets = list_profile_sets(&cfg.resolve_profiles_dir(&config_path), &active_profile);
    let initial_apps = resolve_all_apps(&cfg, &config_path, &HashMap::new(), &HashMap::new());

    // Bind TCP listener synchronously first to check single-instance / port availability
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let std_listener = match std::net::TcpListener::bind(addr) {
        Ok(l) => {
            let _ = l.set_nonblocking(true);
            l
        }
        Err(err) => {
            tracing::warn!("port {} already in use ({}); opening LarpPhone Manager window", port, err);
            if cli.open_ui {
                let code = run_manager_window(port, cfg.resolve_manager_webview_dir(&config_path));
                std::process::exit(code);
            }
            return;
        }
    };

    let cache_dir = config_path.parent().map(|p| p.to_path_buf());
    let music = MusicEngine::start(&cfg.music, cache_dir);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<PhoneCommand>();
    let init_status = PhoneStatusSnapshot {
        state: if cli.always_open {
            PhoneState::PhoneHome
        } else {
            PhoneState::Closed
        },
        view: HomeView::Desktop,
        active_app_id: None,
        active_profile,
        profile_sets,
        server_port: port,
        connected_apps: Vec::new(),
        music: music.snapshot(),
    };

    let shared = Arc::new(PhoneShared {
        config_path: config_path.clone(),
        config: Mutex::new(cfg),
        resolved_apps: Mutex::new(initial_apps),
        status: Mutex::new(init_status),
        music,
        cmd_tx: cmd_tx.clone(),
    });

    let start_instant = Instant::now();
    let master_writer = match ShmWriter::create(&cli.stream_shm, DEFAULT_WIDTH, DEFAULT_HEIGHT) {
        Ok(w) => w,
        Err(err) => {
            tracing::error!("failed to create master SHM {}: {}", cli.stream_shm, err);
            std::process::exit(1);
        }
    };
    let frame_coord = FramePipeCoordinator::new(cli.frame_pipe.clone(), master_writer, start_instant);

    // Background Tokio runtime: Axum internal HTTP/WS bus + FramePipeServer + Ctrl+C signal
    let shared_srv = Arc::clone(&shared);
    let coord_srv = Arc::clone(&frame_coord);
    let tx_sig = cmd_tx.clone();
    std::thread::Builder::new()
        .name("larp-phone-tokio".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(std_listener)
                    .expect("convert tcp listener");
                let router = server::build_router(shared_srv);
                tracing::info!(
                    "LarpPhone OS ready | Internal WS: ws://127.0.0.1:{}/ws | Frame Pipe: {} | Manager: http://manager.larpphone.local/",
                    port,
                    coord_srv.pipe_name()
                );
                tokio::spawn(run_frame_pipe_server(coord_srv));
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    let _ = tx_sig.send(PhoneCommand::Shutdown);
                });
                let _ = axum::serve(listener, router).await;
            });
        })
        .expect("spawn tokio thread");

    // Watch target game PID if supplied
    if let Some(pid) = cli.watch_pid {
        let tx_watch = cmd_tx.clone();
        std::thread::Builder::new()
            .name("larp-phone-pid-watch".into())
            .spawn(move || {
                let h = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
                if !h.is_null() {
                    loop {
                        let res = unsafe { WaitForSingleObject(h, 200) };
                        if res == WAIT_OBJECT_0 {
                            let _ = tx_watch.send(PhoneCommand::Shutdown);
                            break;
                        }
                    }
                    unsafe { CloseHandle(h) };
                }
            })
            .ok();
    }

    // Open standalone WebView2 Manager window if `--open-ui` was passed (NEVER opens Chrome/Edge!)
    if cli.open_ui {
        spawn_manager_window_process(&config_path, port);
    }

    let os_handle = OsWebViewHandle::new(DEFAULT_WIDTH, DEFAULT_HEIGHT);
    let os_handle_bg = Arc::clone(&os_handle);
    let shared_loop = Arc::clone(&shared);
    let coord_loop = Arc::clone(&frame_coord);
    let opts = PhoneRuntimeOptions {
        status_shm: cli.status_shm,
        always_open: cli.always_open,
        watch_pid: cli.watch_pid,
    };

    let loop_join = std::thread::Builder::new()
        .name("larp-phone-loop".into())
        .spawn(move || {
            run_phone_loop(shared_loop, cmd_rx, os_handle_bg, coord_loop, opts);
        })
        .expect("spawn phone loop");

    // Main STA thread hosts the built-in hidden OS WebView2 (`http://os.larpphone.local/os`)
    run_os_webview_host(port, os_webview_dir, os_handle);

    // Ensure background loop finishes clean Job Object teardown before exiting
    let _ = cmd_tx.send(PhoneCommand::Shutdown);
    let _ = loop_join.join();
    std::thread::sleep(Duration::from_millis(40));
}
