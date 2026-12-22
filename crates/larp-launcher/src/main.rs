#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod launch;
mod layout;
mod win_shell;

use std::path::PathBuf;

use serde_json::{Value, json};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;
use wry::{WebContext, WebViewBuilder};

use crate::launch::{launch_game, open_phone_manager};
use crate::layout::{LauncherState, RuntimeLayout};
use crate::win_shell::{
    ShortcutStatus, check_desktop_shortcut, create_desktop_shortcut, enable_dpi_awareness,
    is_process_running, pick_folder_dialog,
};

const LAUNCHER_HTML: &str = include_str!("launcher_ui.html");

#[derive(Debug)]
enum AppEvent {
    Ipc(String),
}

fn build_state_payload(layout: &RuntimeLayout) -> Value {
    let game_dir = layout.read_game_dir();
    let game_dir_valid = RuntimeLayout::is_valid_game_dir(&game_dir);
    let st = layout.load_state();
    let shortcut_status = match check_desktop_shortcut(&layout.self_exe) {
        ShortcutStatus::Missing => "missing",
        ShortcutStatus::Matches => "matches",
        ShortcutStatus::PointsElsewhere(_) => "elsewhere",
    };
    json!({
        "type": "state",
        "data": {
            "build_label": layout.read_build_label(),
            "mode_label": layout.mode_label,
            "game_dir": game_dir,
            "game_dir_valid": game_dir_valid,
            "last_preset": st.normalized_preset(),
            "skip_intro": st.skip_intro,
            "enable_phone": st.enable_phone,
            "shortcut_status": shortcut_status,
            "larp_running": is_process_running("larp.exe"),
            "has_phone_exe": layout.phone_exe.is_file(),
        }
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

    let window = WindowBuilder::new()
        .with_title("Grand Theft Auto VI · LarpPhone Launcher")
        .with_inner_size(LogicalSize::new(720.0, 568.0))
        .with_resizable(false)
        .with_decorations(true)
        .build(&event_loop)
        .expect("failed to create launcher window");

    let hwnd_raw = window.hwnd();
    win_shell::apply_embedded_window_icon(hwnd_raw);
    let webview_dir = layout.phone_data_dir.join(".webview").join("launcher");
    let _ = std::fs::create_dir_all(&webview_dir);
    let mut web_context = WebContext::new(Some(webview_dir));

    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_html(LAUNCHER_HTML)
        .with_ipc_handler(move |req| {
            let _ = proxy.send_event(AppEvent::Ipc(req.body().to_string()));
        })
        .build(&window)
        .expect("failed to create launcher WebView2");

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(AppEvent::Ipc(raw)) => {
                let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
                    return;
                };
                let msg_type = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match msg_type {
                    "ready" => {
                        let _ = webview.evaluate_script(&dispatch_js(&build_state_payload(&layout)));
                    }
                    "save_prefs" => {
                        let st = LauncherState {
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
                        };
                        layout.save_state(&st);
                    }
                    "pick_game_dir" => {
                        let cur = layout.read_game_dir();
                        let init = if !cur.is_empty() {
                            Some(PathBuf::from(&cur))
                        } else {
                            None
                        };
                        if let Some(picked) = pick_folder_dialog(
                            hwnd_raw,
                            "选择包含 game_scarlett_master.exe 的 GTA VI 游戏目录",
                            init.as_deref(),
                        ) {
                            match layout.write_game_dir(&picked) {
                                Ok(_) => {
                                    let _ = webview.evaluate_script(&dispatch_js(
                                        &build_state_payload(&layout),
                                    ));
                                    let _ = webview.evaluate_script(&dispatch_js(&json!({
                                        "type": "toast",
                                        "text": "✓ 游戏目录已保存"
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
                        match create_desktop_shortcut(
                            &layout.self_exe,
                            &layout.self_dir,
                            &layout.icon_path,
                            "Grand Theft Auto VI (Larp + LarpPhone)",
                        ) {
                            Ok(lnk) => {
                                let _ = webview.evaluate_script(&dispatch_js(
                                    &build_state_payload(&layout),
                                ));
                                let _ = webview.evaluate_script(&dispatch_js(&json!({
                                    "type": "toast",
                                    "text": format!("✓ 已创建桌面快捷方式: {}", lnk.file_name().unwrap_or_default().to_string_lossy())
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
                    "open_manager" => match open_phone_manager(&layout) {
                        Ok(()) => {
                            let _ = webview.evaluate_script(&dispatch_js(&json!({
                                "type": "toast",
                                "text": "已打开 LarpPhone 管理窗口"
                            })));
                        }
                        Err(err) => {
                            let _ = webview.evaluate_script(&dispatch_js(&json!({
                                "type": "toast",
                                "text": err,
                                "error": true
                            })));
                        }
                    },
                    "launch" => {
                        let st = LauncherState {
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
                        };
                        match launch_game(&layout, &st) {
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
