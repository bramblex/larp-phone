#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod launch;
mod layout;
mod win_shell;

use std::path::PathBuf;
use std::time::Duration;

use larp_phone_protocol::{LOCALE_ZH_CN, normalize_locale_pref};
use serde_json::{Value, json};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;
use wry::{PageLoadEvent, WebContext, WebViewBuilder};

use crate::launch::{is_any_game_running, launch_game, open_phone_manager};
use crate::layout::{LauncherState, RuntimeLayout};
use crate::win_shell::{
    ShortcutStatus, check_desktop_shortcut, create_desktop_shortcut, enable_dpi_awareness,
    pick_folder_dialog,
};

const LAUNCHER_HTML: &str = include_str!("launcher_ui.html");

#[derive(Debug)]
enum AppEvent {
    Ipc(String),
    Reveal,
}

fn build_state_data(layout: &RuntimeLayout) -> Value {
    let st = layout.load_state();
    let active = layout.active_backend(&st.backend);
    let game_dir = layout.read_game_dir(active);
    let game_dir_valid = RuntimeLayout::is_valid_game_dir(&game_dir);
    let locale = layout.resolve_locale(&st);
    let shortcut_status = match check_desktop_shortcut(&layout.self_exe) {
        ShortcutStatus::Missing => "missing",
        ShortcutStatus::Matches => "matches",
        ShortcutStatus::PointsElsewhere(_) => "elsewhere",
    };
    let available_backends: Vec<Value> = layout
        .backends
        .iter()
        .map(|b| {
            json!({
                "id": b.backend.id(),
                "name": b.backend.display_name(),
                "build_label": layout.read_build_label(b),
            })
        })
        .collect();
    json!({
        "backend": active.backend.id(),
        "backend_name": active.backend.display_name(),
        "available_backends": available_backends,
        "build_label": layout.read_build_label(active),
        "mode_label": layout.mode_label,
        "game_dir": game_dir,
        "game_dir_valid": game_dir_valid,
        "last_preset": st.normalized_preset(),
        "skip_intro": st.skip_intro,
        "enable_phone": st.enable_phone,
        "locale": locale,
        "locale_pref": st.normalized_locale_pref(),
        "shortcut_status": shortcut_status,
        "larp_running": is_any_game_running().is_some(),
        "running_exe": is_any_game_running().unwrap_or(""),
        "has_phone_exe": layout.phone_exe.is_file(),
    })
}

fn build_state_payload(layout: &RuntimeLayout) -> Value {
    json!({
        "type": "state",
        "data": build_state_data(layout)
    })
}

fn dispatch_js(payload: &Value) -> String {
    format!(
        "window.__launcherDispatch && window.__launcherDispatch({});",
        payload
    )
}

fn main() {
    enable_dpi_awareness();

    let self_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("Launcher.exe"));
    let layout = RuntimeLayout::discover(self_exe);

    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let has_multi_backend = layout.backends.len() > 1;
    let window_height = if has_multi_backend { 616.0 } else { 568.0 };

    let window = WindowBuilder::new()
        .with_title("Grand Theft Auto VI · Vice Phone Launcher")
        .with_inner_size(LogicalSize::new(720.0, window_height))
        .with_resizable(false)
        .with_decorations(true)
        .with_visible(false)
        .build(&event_loop)
        .expect("failed to create launcher window");

    let hwnd_raw = window.hwnd();
    win_shell::apply_embedded_window_icon(hwnd_raw);
    win_shell::apply_dark_window_frame(hwnd_raw);
    let webview_dir = layout.phone_data_dir.join(".webview").join("launcher");
    let _ = std::fs::create_dir_all(&webview_dir);
    let mut web_context = WebContext::new(Some(webview_dir));

    // Pre-inject initial state synchronously so first paint has real UI (zero "Loading..." / zero white flash).
    let init_script = format!("window.__LAUNCHER_INIT_STATE__ = {};", build_state_data(&layout));
    let load_proxy = event_loop.create_proxy();
    let fallback_proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        let _ = fallback_proxy.send_event(AppEvent::Reveal);
    });

    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_background_color((12, 10, 20, 255))
        .with_initialization_script(&init_script)
        .with_html(LAUNCHER_HTML)
        .with_on_page_load_handler(move |ev, _| {
            if matches!(ev, PageLoadEvent::Finished) {
                let _ = load_proxy.send_event(AppEvent::Reveal);
            }
        })
        .with_ipc_handler(move |req| {
            let _ = proxy.send_event(AppEvent::Ipc(req.body().to_string()));
        })
        .build(&window)
        .expect("failed to create launcher WebView2");

    let mut revealed = false;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(AppEvent::Reveal) => {
                if !revealed {
                    revealed = true;
                    window.set_visible(true);
                    window.set_focus();
                    let _ = webview.evaluate_script(&dispatch_js(&json!({ "type": "shown" })));
                }
            }
            Event::UserEvent(AppEvent::Ipc(raw)) => {
                let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
                    return;
                };
                let msg_type = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match msg_type {
                    "ready_to_show" => {
                        if !revealed {
                            revealed = true;
                            window.set_visible(true);
                            window.set_focus();
                            let _ = webview.evaluate_script(&dispatch_js(&json!({ "type": "shown" })));
                        }
                    }
                    "ready" => {
                        let _ = webview.evaluate_script(&dispatch_js(&build_state_payload(&layout)));
                    }
                    "save_prefs" => {
                        let prev = layout.load_state();
                        let locale_pref = msg
                            .get("locale_pref")
                            .and_then(|v| v.as_str())
                            .map(normalize_locale_pref)
                            .unwrap_or_else(|| prev.normalized_locale_pref());
                        let req_backend = msg
                            .get("backend")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&prev.backend);
                        let active_backend = layout.active_backend(req_backend).backend.id().to_string();
                        let st = LauncherState {
                            backend: active_backend.clone(),
                            last_preset: msg
                                .get("last_preset")
                                .and_then(|v| v.as_str())
                                .unwrap_or("series-s")
                                .to_string(),
                            skip_intro: msg
                                .get("skip_intro")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true),
                            enable_phone: msg
                                .get("enable_phone")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true),
                            locale: locale_pref.to_string(),
                        };
                        let locale_changed = prev.normalized_locale_pref() != locale_pref;
                        let backend_changed = prev.backend != active_backend;
                        layout.save_state(&st);
                        if locale_changed {
                            layout.sync_locale_to_phone_config(locale_pref);
                        }
                        if locale_changed || backend_changed {
                            let _ = webview.evaluate_script(&dispatch_js(
                                &build_state_payload(&layout),
                            ));
                        }
                    }
                    "pick_game_dir" => {
                        let st = layout.load_state();
                        let active = layout.active_backend(&st.backend);
                        let locale = layout.resolve_locale(&st);
                        let is_zh = locale == LOCALE_ZH_CN;
                        let cur = layout.read_game_dir(active);
                        let init = if !cur.is_empty() {
                            Some(PathBuf::from(&cur))
                        } else {
                            None
                        };
                        let dlg_title = if is_zh {
                            "选择包含 game_scarlett_master.exe 的 GTA VI 游戏目录"
                        } else {
                            "Select GTA VI game folder containing game_scarlett_master.exe"
                        };
                        if let Some(picked) = pick_folder_dialog(
                            hwnd_raw,
                            dlg_title,
                            init.as_deref(),
                        ) {
                            match layout.write_game_dir(&picked, locale) {
                                Ok(_) => {
                                    let _ = webview.evaluate_script(&dispatch_js(
                                        &build_state_payload(&layout),
                                    ));
                                    let _ = webview.evaluate_script(&dispatch_js(&json!({
                                        "type": "toast",
                                        "text": if is_zh { "✓ 游戏目录已保存" } else { "✓ Game folder saved" }
                                    })));
                                }
                                Err(err) => {
                                    let _ = webview.evaluate_script(&dispatch_js(&json!({
                                        "type": "toast",
                                        "text": err,
                                        "error": true
                                    })));
                                }
                            }
                        }
                    }
                    "create_shortcut" => {
                        let st = layout.load_state();
                        let active = layout.active_backend(&st.backend);
                        let is_zh = layout.resolve_locale(&st) == LOCALE_ZH_CN;
                        let desc = format!("Grand Theft Auto VI ({} + Vice Phone)", active.backend.display_name());
                        match create_desktop_shortcut(
                            &layout.self_exe,
                            &layout.self_dir,
                            &layout.icon_path,
                            &desc,
                            is_zh,
                        ) {
                            Ok(lnk) => {
                                let _ = webview.evaluate_script(&dispatch_js(
                                    &build_state_payload(&layout),
                                ));
                                let name = lnk.file_name().unwrap_or_default().to_string_lossy();
                                let _ = webview.evaluate_script(&dispatch_js(&json!({
                                    "type": "toast",
                                    "text": if is_zh {
                                        format!("✓ 已创建桌面快捷方式: {name}")
                                    } else {
                                        format!("✓ Desktop shortcut created: {name}")
                                    }
                                })));
                            }
                            Err(err) => {
                                let _ = webview.evaluate_script(&dispatch_js(&json!({
                                    "type": "toast",
                                    "text": err,
                                    "error": true
                                })));
                            }
                        }
                    }
                    "open_manager" => {
                        let st = layout.load_state();
                        let locale = layout.resolve_locale(&st);
                        let is_zh = locale == LOCALE_ZH_CN;
                        match open_phone_manager(&layout, locale) {
                            Ok(()) => {
                                let _ = webview.evaluate_script(&dispatch_js(&json!({
                                    "type": "toast",
                                    "text": if is_zh { "已打开 Vice Phone 管理窗口" } else { "Opened Vice Phone Manager" }
                                })));
                            }
                            Err(err) => {
                                let _ = webview.evaluate_script(&dispatch_js(&json!({
                                    "type": "toast",
                                    "text": err,
                                    "error": true
                                })));
                            }
                        }
                    }
                    "launch" => {
                        let prev = layout.load_state();
                        let locale_pref = msg
                            .get("locale_pref")
                            .and_then(|v| v.as_str())
                            .map(normalize_locale_pref)
                            .unwrap_or_else(|| prev.normalized_locale_pref());
                        let req_backend = msg
                            .get("backend")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&prev.backend);
                        let active_backend = layout.active_backend(req_backend).backend.id().to_string();
                        let st = LauncherState {
                            backend: active_backend,
                            last_preset: msg
                                .get("last_preset")
                                .and_then(|v| v.as_str())
                                .unwrap_or("series-s")
                                .to_string(),
                            skip_intro: msg
                                .get("skip_intro")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true),
                            enable_phone: msg
                                .get("enable_phone")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true),
                            locale: locale_pref.to_string(),
                        };
                        let locale = layout.resolve_locale(&st);
                        match launch_game(&layout, &st, locale) {
                            Ok(_pid) => {
                                *control_flow = ControlFlow::Exit;
                            }
                            Err(err) => {
                                let _ = webview.evaluate_script(&dispatch_js(
                                    &build_state_payload(&layout),
                                ));
                                let _ = webview.evaluate_script(&dispatch_js(&json!({
                                    "type": "toast",
                                    "text": err,
                                    "error": true
                                })));
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    });
}
