pub mod backend;
pub mod bridge;
pub mod capture;
pub mod router;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use larp_phone_protocol::{
    AppManifest, CtrlPipeClient, DEFAULT_CTRL_PIPE, DEFAULT_FRAME_PIPE, DEFAULT_HEIGHT,
    DEFAULT_WIDTH, FramePipeClient, LOCALE_ZH_CN, MANAGER_VIRTUAL_HOST, OS_VIRTUAL_HOST,
    app_virtual_host, app_virtual_origin, detect_system_locale, resolve_ui_locale,
    resolve_webapp_url,
};
use serde_json::{Value, json};
use tao::dpi::{LogicalSize, PhysicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows, WindowExtWindows};
use tao::window::WindowBuilder;
use wry::{PageLoadEvent, WebContext, WebViewBuilder, WebViewBuilderExtWindows};

/// Unified Leonida dark background (`#0c0a14`) eliminating WebView2 cold-start white flash.
const DARK_BG_RGBA: (u8, u8, u8, u8) = (12, 10, 20, 255);

/// Applies Win11/Win10 dark title bar + Leonida dark caption color (`#0c0a14`) to visible desktop WebView2 windows.
fn apply_dark_window_frame(hwnd_raw: isize) {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attr: u32,
            val: *const core::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    let dark: i32 = 1;
    let caption_rgb: u32 = 0x0014_0A0C;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd_raw,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd_raw,
            DWMWA_CAPTION_COLOR,
            (&caption_rgb as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

use crate::backend::BackendSupervisor;
use crate::bridge::{CtrlBridgeConfig, WebAppHostEvent, spawn_ctrl_bridge};
use crate::capture::{
    FrameCaptureBackend, PrintWindowBackend, configure_hidden_tool_window, enable_per_monitor_dpi,
};
use crate::router::{VirtualHostConfig, VirtualHostRouter};

const IOS_MOBILE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
const ANDROID_MOBILE_UA: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";
const SDK_JS: &str = include_str!("sdk.js");

fn resolve_user_agent(spec: &str) -> Option<&str> {
    match spec.trim().to_ascii_lowercase().as_str() {
        "" | "ios" => Some(IOS_MOBILE_UA),
        "android" => Some(ANDROID_MOBILE_UA),
        "desktop" => None,
        _ => Some(spec.trim()),
    }
}

fn load_effective_settings(manifest: &AppManifest, profile_path: Option<&Path>) -> Value {
    let mut map = serde_json::Map::new();
    for field in &manifest.settings_schema {
        if !field.default.is_null() {
            map.insert(field.key.clone(), field.default.clone());
        }
    }
    if let Some(p) = profile_path {
        if let Ok(raw) = fs::read_to_string(p) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                let settings = val.get("settings").unwrap_or(&val);
                if let Some(obj) = settings.as_object() {
                    for (k, v) in obj {
                        map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
    Value::Object(map)
}

fn build_style_injection_js(css: &str) -> String {
    let css_json = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(() => {{ const s = document.createElement('style'); s.textContent = {css_json}; (document.head || document.documentElement).appendChild(s); }})();\n"
    )
}

/// CLI arguments for `larp-phone webapp-host`.
#[derive(Clone, Debug)]
pub struct WebAppHostArgs {
    pub manifest_path: PathBuf,
    pub login_mode: bool,
}

/// Runs a managed Vice Phone App inside a hidden (or `--mode login` desktop) system WebView2 host.
pub fn run_webapp_host(args: WebAppHostArgs) -> i32 {
    enable_per_monitor_dpi();

    let raw_mf = match fs::read_to_string(&args.manifest_path) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!("cannot read manifest {:?}: {}", args.manifest_path, err);
            return 1;
        }
    };
    let manifest: AppManifest = match serde_json::from_str(&raw_mf) {
        Ok(m) => m,
        Err(err) => {
            tracing::error!("invalid app.json {:?}: {}", args.manifest_path, err);
            return 1;
        }
    };
    let Some(webapp) = manifest.webapp.clone() else {
        tracing::error!("app '{}' missing `webapp` section in app.json", manifest.id);
        return 1;
    };

    let app_dir = args
        .manifest_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let app_id = std::env::var("LARP_PHONE_APP_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| manifest.id.clone());
    let ctrl_pipe = std::env::var("LARP_PHONE_CTRL_PIPE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CTRL_PIPE.to_string());
    let frame_pipe = std::env::var("LARP_PHONE_FRAME_PIPE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_FRAME_PIPE.to_string());
    let width: u32 = std::env::var("LARP_PHONE_WIDTH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_WIDTH);
    let height: u32 = std::env::var("LARP_PHONE_HEIGHT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_HEIGHT);

    let data_dir = std::env::var("LARP_PHONE_DATA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| app_dir.join("data"));
    let webview_dir = std::env::var("WEBVIEW2_USER_DATA_FOLDER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("webview2"));
    let _ = fs::create_dir_all(&webview_dir);

    let profile_path = std::env::var("LARP_PHONE_PROFILE_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let settings = load_effective_settings(&manifest, profile_path.as_deref());
    let proxy_setting = settings
        .get("proxy")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let mode_str = if args.login_mode { "login" } else { "phone" };

    // 1. Start managed local backend if declared
    let mut backend_supervisor: Option<BackendSupervisor> = None;
    let mut backend_port: Option<u16> = None;
    if let Some(ref bspec) = webapp.backend {
        let should_start = !args.login_mode || bspec.start_in_login_mode;
        if should_start && !bspec.cmd.trim().is_empty() {
            match BackendSupervisor::start(
                bspec,
                &app_id,
                &app_dir,
                &data_dir,
                profile_path.as_deref(),
                &settings,
                mode_str,
            ) {
                Ok(sup) => {
                    backend_port = Some(sup.port());
                    backend_supervisor = Some(sup);
                }
                Err(err) => {
                    tracing::error!("backend startup failed for {}: {}", app_id, err);
                    send_one_shot_ctrl_toast(&ctrl_pipe, &app_id, &err);
                    return 1;
                }
            }
        }
    }

    // 2. Start VirtualHost Router (`http://<app_id>.larpphone.local/`) whenever static_dir or backend is present
    let static_dir_abs = if webapp.static_dir.trim().is_empty() {
        None
    } else {
        Some(app_dir.join(webapp.static_dir.trim()))
    };
    let vhost_name = app_virtual_host(&app_id);
    let needs_vhost = static_dir_abs.is_some() || backend_port.is_some();
    let vhost_router = if needs_vhost {
        let api_prefix = webapp
            .backend
            .as_ref()
            .map(|b| b.api_prefix.clone())
            .unwrap_or_default();
        match VirtualHostRouter::start(VirtualHostConfig {
            virtual_host: vhost_name.clone(),
            static_dir: static_dir_abs,
            backend_port,
            api_prefix,
            upstream_proxy: proxy_setting.clone(),
        }) {
            Ok(r) => Some(r),
            Err(err) => {
                tracing::error!("failed to start VirtualHostRouter for {}: {}", app_id, err);
                return 1;
            }
        }
    } else {
        None
    };

    let app_dir_str = app_dir.to_string_lossy().to_string();
    let data_dir_str = data_dir.to_string_lossy().to_string();
    let url_template = if args.login_mode && !webapp.login_url.trim().is_empty() {
        webapp.login_url.clone()
    } else {
        webapp.url.clone()
    };
    let start_url = resolve_webapp_url(
        &url_template,
        &app_id,
        &settings,
        backend_port,
        &data_dir_str,
        &app_dir_str,
    );

    let initial_locale = std::env::var("LARP_PHONE_LOCALE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| resolve_ui_locale(&s))
        .unwrap_or_else(detect_system_locale);

    // 3. Create Tao window (visible desktop window in login mode; hidden off-monitor ToolWindow in phone mode)
    let mut event_loop = EventLoopBuilder::<WebAppHostEvent>::with_user_event().build();
    let el_proxy = event_loop.create_proxy();

    let window = if args.login_mode {
        let title = if webapp.login_window.title.trim().is_empty() {
            if initial_locale == LOCALE_ZH_CN {
                format!("{} · 登录 / 设置（完成后关闭窗口即可）", manifest.name)
            } else {
                format!("{} · Login / Settings (close window when done)", manifest.name)
            }
        } else {
            webapp.login_window.title.clone()
        };
        let w = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(
                webapp.login_window.width.max(360) as f64,
                webapp.login_window.height.max(480) as f64,
            ))
            .with_resizable(true)
            .with_decorations(true)
            .with_visible(false)
            .build(&event_loop)
            .expect("failed to create login window");
        apply_dark_window_frame(w.hwnd() as isize);
        w
    } else {
        let w = WindowBuilder::new()
            .with_title(format!("Vice Phone App-{app_id}"))
            .with_inner_size(PhysicalSize::new(width, height))
            .with_resizable(false)
            .with_decorations(false)
            .build(&event_loop)
            .expect("failed to create hidden phone window");
        configure_hidden_tool_window(w.hwnd() as isize, width, height);
        w
    };

    let mut web_context = WebContext::new(Some(webview_dir));
    let mut builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_background_color(DARK_BG_RGBA)
        .with_url(&start_url);
    if args.login_mode {
        let load_proxy = el_proxy.clone();
        builder = builder.with_on_page_load_handler(move |ev, _| {
            if matches!(ev, PageLoadEvent::Finished) {
                let _ = load_proxy.send_event(WebAppHostEvent::Reveal);
            }
        });
        let fb_proxy = el_proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1200));
            let _ = fb_proxy.send_event(WebAppHostEvent::Reveal);
        });
    }

    let mut browser_args: Vec<String> = Vec::new();
    if !args.login_mode {
        // Prevent Chromium occlusion throttling while GTA VI covers the monitor
        browser_args.push("--disable-features=CalculateNativeWinOcclusion".into());
        browser_args.push("--disable-backgrounding-occluded-windows".into());
        browser_args.push("--disable-renderer-backgrounding".into());
        if webapp.autoplay {
            browser_args.push("--autoplay-policy=no-user-gesture-required".into());
        }
    }
    if let Some(ref router) = vhost_router {
        browser_args.push(format!("--proxy-pac-url={}", router.pac_url()));
        browser_args.push(format!(
            "--unsafely-treat-insecure-origin-as-secure={}",
            router.origin()
        ));
    } else if !proxy_setting.is_empty() {
        browser_args.push(format!("--proxy-server={proxy_setting}"));
    }
    if !browser_args.is_empty() {
        builder = builder.with_additional_browser_args(browser_args.join(" "));
    }

    if !args.login_mode {
        if let Some(ua) = resolve_user_agent(&webapp.user_agent) {
            builder = builder.with_user_agent(ua);
        }
    }

    // Build combined initialization script: boot config + window.larpPhoneApp SDK + custom styles + custom scripts
    let boot_origin = vhost_router
        .as_ref()
        .map(|r| r.origin())
        .unwrap_or_else(|| app_virtual_origin(&app_id));
    let boot_obj = json!({
        "appId": app_id,
        "origin": boot_origin,
        "width": width,
        "height": height,
        "mode": mode_str,
        "locale": initial_locale,
        "focused": false,
        "profileSet": "default",
        "profile": settings,
        "autoAudioFocus": webapp.auto_audio_focus,
        "autoMuteOnBlur": webapp.auto_mute_on_blur,
        "backgroundAudio": manifest.capabilities.background_audio,
    });
    let mut init_script = format!("window.__LARP_PHONE_APP_BOOT__ = {};\n", boot_obj);
    init_script.push_str(SDK_JS);
    init_script.push('\n');

    if !args.login_mode {
        for style_rel in &webapp.styles {
            let p = app_dir.join(style_rel);
            if let Ok(css) = fs::read_to_string(&p) {
                init_script.push_str(&build_style_injection_js(&css));
            }
        }
        for script_rel in &webapp.scripts {
            let p = app_dir.join(script_rel);
            if let Ok(js) = fs::read_to_string(&p) {
                init_script.push_str(&js);
                init_script.push('\n');
            }
        }
    }

    let (ws_out_tx, ws_out_rx) = mpsc::channel::<String>();
    let ipc_tx = ws_out_tx.clone();
    let ipc_proxy = el_proxy.clone();
    let ipc_app_id = app_id.clone();
    let ipc_data_dir = data_dir_str.clone();
    let ipc_app_dir = app_dir_str.clone();
    let ipc_settings = settings.clone();

    builder = builder
        .with_initialization_script(&init_script)
        .with_ipc_handler(move |req| {
            let body = req.body();
            if let Ok(val) = serde_json::from_str::<Value>(body) {
                match val.get("type").and_then(|v| v.as_str()) {
                    Some("__navigate") => {
                        if let Some(target) = val.get("url").and_then(|v| v.as_str()) {
                            let resolved = resolve_webapp_url(
                                target,
                                &ipc_app_id,
                                &ipc_settings,
                                backend_port,
                                &ipc_data_dir,
                                &ipc_app_dir,
                            );
                            let _ = ipc_proxy.send_event(WebAppHostEvent::Navigate(resolved));
                        }
                    }
                    Some("exit") => {
                        let _ = ipc_proxy.send_event(WebAppHostEvent::SetStreaming(false));
                        let _ = ipc_tx.send(body.to_string());
                    }
                    _ => {
                        let _ = ipc_tx.send(body.to_string());
                    }
                }
            }
        });

    let webview = builder.build(&window).expect("failed to create WebView2");

    let streaming = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));

    if !args.login_mode {
        let hwnd_raw = window.hwnd() as isize;
        let target_fps = webapp.fps.clamp(1, 60);
        let pipe_clone = frame_pipe.clone();
        let app_id_cap = app_id.clone();
        let streaming_bg = Arc::clone(&streaming);
        let shutdown_bg = Arc::clone(&shutdown);
        std::thread::Builder::new()
            .name("larp-webapp-capture".into())
            .spawn(move || {
                run_pipe_capture_loop(
                    &pipe_clone,
                    &app_id_cap,
                    hwnd_raw,
                    width,
                    height,
                    target_fps,
                    streaming_bg,
                    shutdown_bg,
                );
            })
            .ok();

        spawn_ctrl_bridge(
            CtrlBridgeConfig {
                ctrl_pipe,
                manifest,
                app_id,
                width,
                height,
                backend_port,
                data_dir: data_dir_str,
                app_dir: app_dir_str,
                initial_proxy: proxy_setting,
                initial_settings: settings,
                reload_url_on_settings: webapp.reload_url_on_settings,
                url_template: webapp.url,
            },
            el_proxy.clone(),
            ws_out_rx,
            Arc::clone(&shutdown),
        );
    }

    // Monitor backend crash in background
    let backend_box = Arc::new(Mutex::new(backend_supervisor));
    if backend_box.lock().unwrap().is_some() && !args.login_mode {
        let b_watch = Arc::clone(&backend_box);
        let s_watch = Arc::clone(&shutdown);
        let p_watch = el_proxy.clone();
        let tx_watch = ws_out_tx.clone();
        std::thread::Builder::new()
            .name("larp-backend-watchdog".into())
            .spawn(move || {
                while !s_watch.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(400));
                    let crashed = b_watch
                        .lock()
                        .unwrap()
                        .as_mut()
                        .is_some_and(|sup| sup.has_exited());
                    if crashed {
                        let crash_msg = if initial_locale == LOCALE_ZH_CN {
                            "本地后端已意外退出，请检查 data/backend.log"
                        } else {
                            "Local backend exited unexpectedly. Check data/backend.log"
                        };
                        let toast = json!({
                            "type": "toast",
                            "text": crash_msg,
                            "duration_ms": 2200
                        });
                        let _ = tx_watch.send(toast.to_string());
                        let _ = tx_watch.send(json!({ "type": "exit", "reason": "backend_crashed" }).to_string());
                        let _ = p_watch.send_event(WebAppHostEvent::Terminate);
                        break;
                    }
                }
            })
            .ok();
    }

    let streaming_loop = Arc::clone(&streaming);
    let shutdown_loop = Arc::clone(&shutdown);
    let backend_loop = Arc::clone(&backend_box);
    let is_login_mode = args.login_mode;
    let mut login_revealed = false;
    event_loop.run_return(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let _keep_router_alive = &vhost_router;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                streaming_loop.store(false, Ordering::SeqCst);
                shutdown_loop.store(true, Ordering::SeqCst);
                if let Some(mut sup) = backend_loop.lock().unwrap().take() {
                    sup.shutdown();
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(WebAppHostEvent::Reveal) => {
                if is_login_mode && !login_revealed {
                    login_revealed = true;
                    window.set_visible(true);
                    window.set_focus();
                }
            }
            Event::UserEvent(WebAppHostEvent::EvalScript(js)) => {
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(WebAppHostEvent::Navigate(url)) => {
                let _ = webview.load_url(&url);
            }
            Event::UserEvent(WebAppHostEvent::SetStreaming(active)) => {
                streaming_loop.store(active, Ordering::SeqCst);
            }
            Event::UserEvent(WebAppHostEvent::Terminate) => {
                streaming_loop.store(false, Ordering::SeqCst);
                shutdown_loop.store(true, Ordering::SeqCst);
                if let Some(mut sup) = backend_loop.lock().unwrap().take() {
                    sup.shutdown();
                }
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
    0
}

fn run_pipe_capture_loop(
    pipe_name: &str,
    app_id: &str,
    hwnd_raw: isize,
    width: u32,
    height: u32,
    fps: u32,
    streaming: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    let Some(mut capturer) = PrintWindowBackend::new(hwnd_raw, width, height) else {
        tracing::error!("failed to initialize PrintWindowBackend");
        return;
    };

    let mut client = FramePipeClient::new(pipe_name, app_id);
    let frame_interval = Duration::from_millis((1000 / fps.max(1)).max(16) as u64);
    let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
    let w16 = width as u16;
    let h16 = height as u16;

    while !shutdown.load(Ordering::Relaxed) {
        if !streaming.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(40));
            continue;
        }
        let t0 = Instant::now();
        if capturer.capture_bgra(&mut bgra) {
            if let Err(err) = client.send_bgra(w16, h16, &bgra) {
                tracing::debug!("frame pipe send error for {}: {}", app_id, err);
                std::thread::sleep(Duration::from_millis(80));
                continue;
            }
        }
        let elapsed = t0.elapsed();
        if elapsed < frame_interval {
            std::thread::sleep(frame_interval - elapsed);
        }
    }
    client.close();
}

fn send_one_shot_ctrl_toast(ctrl_pipe: &str, app_id: &str, text: &str) {
    let mut client = CtrlPipeClient::new(ctrl_pipe);
    if client.connect().is_ok() {
        let _ = client.send_line(
            &json!({ "type": "hello", "protocol_version": 1, "app_id": app_id }).to_string(),
        );
        let _ = client.send_line(
            &json!({ "type": "toast", "text": text, "duration_ms": 3000 }).to_string(),
        );
        let _ = client.send_line(
            &json!({ "type": "exit", "reason": "backend_failed" }).to_string(),
        );
        client.close();
    }
}

/// Runs the standalone desktop Vice Phone Manager Window (`http://manager.larpphone.local/`).
/// 100% native WebView2 window — never opens external Chrome/Edge, hides backend port via VirtualHost PAC.
pub fn run_manager_window(target_port: u16, webview_data_dir: PathBuf, locale: &str) -> i32 {
    enable_per_monitor_dpi();
    let _ = fs::create_dir_all(&webview_data_dir);

    let router = match VirtualHostRouter::start(VirtualHostConfig {
        virtual_host: MANAGER_VIRTUAL_HOST.to_string(),
        static_dir: None,
        backend_port: Some(target_port),
        api_prefix: String::new(),
        upstream_proxy: String::new(),
    }) {
        Ok(r) => r,
        Err(err) => {
            tracing::error!("failed to start manager VirtualHost router: {}", err);
            return 1;
        }
    };

    #[derive(Debug)]
    enum ManagerEvent {
        Reveal,
    }

    let mut event_loop = EventLoopBuilder::<ManagerEvent>::with_user_event().build();
    let title = if locale == LOCALE_ZH_CN {
        "Vice Phone 应用与设置中心"
    } else {
        "Vice Phone Manager"
    };
    let window = WindowBuilder::new()
        .with_title(title)
        .with_window_icon(tao::window::Icon::from_resource(1, None).ok())
        .with_taskbar_icon(tao::window::Icon::from_resource(1, Some(PhysicalSize::new(32, 32))).ok())
        .with_inner_size(LogicalSize::new(1120.0, 780.0))
        .with_resizable(true)
        .with_decorations(true)
        .with_visible(false)
        .build(&event_loop)
        .expect("failed to create manager window");
    apply_dark_window_frame(window.hwnd() as isize);

    let mut web_context = WebContext::new(Some(webview_data_dir));
    // Direct loopback proxy avoids Chromium V8 PAC evaluation latency (1-2s faster cold start).
    let browser_args = format!(
        "--proxy-server=http://127.0.0.1:{} --unsafely-treat-insecure-origin-as-secure={}",
        router.port(),
        router.origin()
    );
    let url = format!("{}/", router.origin());
    let ipc_proxy = event_loop.create_proxy();
    let load_proxy = event_loop.create_proxy();
    let fb_proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1800));
        let _ = fb_proxy.send_event(ManagerEvent::Reveal);
    });

    let _webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_background_color(DARK_BG_RGBA)
        .with_url(&url)
        .with_additional_browser_args(browser_args)
        .with_on_page_load_handler(move |ev, _| {
            if matches!(ev, PageLoadEvent::Finished) {
                let p = load_proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(120));
                    let _ = p.send_event(ManagerEvent::Reveal);
                });
            }
        })
        .with_ipc_handler(move |req| {
            if req.body().contains("ready_to_show") {
                let _ = ipc_proxy.send_event(ManagerEvent::Reveal);
            }
        })
        .build(&window)
        .expect("failed to create manager WebView2");

    let mut revealed = false;
    event_loop.run_return(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let _keep_router_alive = &router;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(ManagerEvent::Reveal) => {
                if !revealed {
                    revealed = true;
                    window.set_visible(true);
                    window.set_focus();
                }
            }
            _ => {}
        }
    });
    0
}

// ---------------------------------------------------------------------------
// Built-in In-Game OS WebView2 Host (runs on `larp-phone.exe` main thread STA)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum OsWebViewCommand {
    PushStateJson(String),
    Shutdown,
}

/// Shared handle between the background Vice Phone state loop and the main-thread OS WebView2 host.
pub struct OsWebViewHandle {
    proxy: Mutex<Option<EventLoopProxy<OsWebViewCommand>>>,
    capture_active: AtomicBool,
    latest_frame: Mutex<(u64, Vec<u8>)>,
}

impl OsWebViewHandle {
    pub fn new(width: u32, height: u32) -> Arc<Self> {
        Arc::new(Self {
            proxy: Mutex::new(None),
            capture_active: AtomicBool::new(false),
            latest_frame: Mutex::new((0, vec![0u8; (width as usize) * (height as usize) * 4])),
        })
    }

    pub fn set_capture_active(&self, active: bool) {
        self.capture_active.store(active, Ordering::Release);
    }

    pub fn push_state_json(&self, state_json: String) {
        if let Some(ref p) = *self.proxy.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = p.send_event(OsWebViewCommand::PushStateJson(state_json));
        }
    }

    pub fn shutdown(&self) {
        self.capture_active.store(false, Ordering::Release);
        if let Some(ref p) = *self.proxy.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = p.send_event(OsWebViewCommand::Shutdown);
        }
    }

    /// Copies the latest captured `512×1024` BGRA8 frame if its sequence exceeds `last_seq`.
    pub fn copy_latest_frame(&self, dst_bgra: &mut [u8], last_seq: &mut u64) -> bool {
        let guard = self.latest_frame.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 == 0 || guard.0 == *last_seq || guard.1.len() != dst_bgra.len() {
            return false;
        }
        dst_bgra.copy_from_slice(&guard.1);
        *last_seq = guard.0;
        true
    }

    /// Copies the current frame unconditionally (even if sequence hasn't advanced) if at least 1 frame exists.
    pub fn copy_current_frame(&self, dst_bgra: &mut [u8]) -> bool {
        let guard = self.latest_frame.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 == 0 || guard.1.len() != dst_bgra.len() {
            return false;
        }
        dst_bgra.copy_from_slice(&guard.1);
        true
    }
}

/// Runs the built-in Vice Phone OS WebView2 (`http://os.larpphone.local/os`) on the calling STA thread.
/// Blocks until `OsWebViewHandle::shutdown()` is called.
pub fn run_os_webview_host(
    server_port: u16,
    webview_data_dir: PathBuf,
    handle: Arc<OsWebViewHandle>,
) {
    enable_per_monitor_dpi();
    let _ = fs::create_dir_all(&webview_data_dir);

    let router = match VirtualHostRouter::start(VirtualHostConfig {
        virtual_host: OS_VIRTUAL_HOST.to_string(),
        static_dir: None,
        backend_port: Some(server_port),
        api_prefix: String::new(),
        upstream_proxy: String::new(),
    }) {
        Ok(r) => r,
        Err(err) => {
            tracing::error!("failed to start OS UI VirtualHost router: {}", err);
            return;
        }
    };

    let mut event_loop = EventLoopBuilder::<OsWebViewCommand>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    *handle.proxy.lock().unwrap_or_else(|e| e.into_inner()) = Some(proxy);

    let window = WindowBuilder::new()
        .with_title("Vice Phone OS")
        .with_inner_size(PhysicalSize::new(DEFAULT_WIDTH, DEFAULT_HEIGHT))
        .with_resizable(false)
        .with_decorations(false)
        .build(&event_loop)
        .expect("failed to create OS WebView window");
    configure_hidden_tool_window(window.hwnd() as isize, DEFAULT_WIDTH, DEFAULT_HEIGHT);

    let mut web_context = WebContext::new(Some(webview_data_dir));
    // Direct loopback proxy avoids Chromium V8 PAC startup delay for local OS UI.
    let browser_args = format!(
        "--disable-features=CalculateNativeWinOcclusion --disable-backgrounding-occluded-windows --disable-renderer-backgrounding --proxy-server=http://127.0.0.1:{} --unsafely-treat-insecure-origin-as-secure={}",
        router.port(),
        router.origin()
    );
    let url = format!("{}/os", router.origin());
    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_background_color(DARK_BG_RGBA)
        .with_url(&url)
        .with_additional_browser_args(browser_args)
        .build(&window)
        .expect("failed to create OS WebView2");

    let hwnd_raw = window.hwnd() as isize;
    let shutdown_cap = Arc::new(AtomicBool::new(false));
    let shutdown_cap_bg = Arc::clone(&shutdown_cap);
    let handle_bg = Arc::clone(&handle);

    std::thread::Builder::new()
        .name("larp-os-ui-capture".into())
        .spawn(move || {
            let Some(mut capturer) = PrintWindowBackend::new(hwnd_raw, DEFAULT_WIDTH, DEFAULT_HEIGHT) else {
                tracing::error!("failed to create OS UI PrintWindowBackend");
                return;
            };
            let mut scratch = vec![0u8; (DEFAULT_WIDTH as usize) * (DEFAULT_HEIGHT as usize) * 4];
            let mut seq = 0u64;
            while !shutdown_cap_bg.load(Ordering::Relaxed) {
                if !handle_bg.capture_active.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(40));
                    continue;
                }
                let t0 = Instant::now();
                if capturer.capture_bgra(&mut scratch) {
                    seq = seq.wrapping_add(1).max(1);
                    let mut guard = handle_bg.latest_frame.lock().unwrap_or_else(|e| e.into_inner());
                    guard.1.copy_from_slice(&scratch);
                    guard.0 = seq;
                }
                let elapsed = t0.elapsed();
                let target = Duration::from_millis(33);
                if elapsed < target {
                    std::thread::sleep(target - elapsed);
                }
            }
        })
        .ok();

    let shutdown_loop = Arc::clone(&shutdown_cap);
    event_loop.run_return(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let _keep_router_alive = &router;
        match event {
            Event::UserEvent(OsWebViewCommand::PushStateJson(json_str)) => {
                let js = format!(
                    "window.__larpOsUpdate && window.__larpOsUpdate({});",
                    json_str
                );
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(OsWebViewCommand::Shutdown)
            | Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                shutdown_loop.store(true, Ordering::Release);
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

/// Opens the native Windows folder picker dialog (zero console window).
pub fn pick_folder_dialog(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
        IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    use windows::core::{HSTRING, PWSTR};

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr.is_ok();
    let res = unsafe {
        let dialog: Option<IFileOpenDialog> =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok();
        if let Some(dialog) = dialog {
            if let Ok(mut opts) = dialog.GetOptions() {
                opts |= FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
                let _ = dialog.SetOptions(opts);
            }
            let title_h = HSTRING::from(title);
            let _ = dialog.SetTitle(&title_h);
            if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
                let dir_h = HSTRING::from(dir.as_os_str());
                if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&dir_h, None) {
                    let _ = dialog.SetFolder(&item);
                }
            }
            let owner = GetForegroundWindow();
            if dialog.Show(Some(owner)).is_ok() {
                if let Ok(item) = dialog.GetResult() {
                    if let Ok(pwstr) = item.GetDisplayName(SIGDN_FILESYSPATH) {
                        let pwstr: PWSTR = pwstr;
                        let out = pwstr.to_string().ok().map(PathBuf::from);
                        CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
                        out
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };
    if should_uninit {
        unsafe { CoUninitialize() };
    }
    res
}
