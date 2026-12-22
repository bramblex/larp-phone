use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use larp_phone_protocol::{
    AppCapabilities, AppManifest, CtrlPipeClient, LOCALE_ZH_CN, PHONE_PROTOCOL_VERSION,
    detect_system_locale, resolve_ui_locale, resolve_webapp_url,
};
use serde_json::{Value, json};
use tao::event_loop::EventLoopProxy;

#[derive(Debug)]
pub enum WebAppHostEvent {
    EvalScript(String),
    Navigate(String),
    SetStreaming(bool),
    Reveal,
    Terminate,
}

pub struct CtrlBridgeConfig {
    pub ctrl_pipe: String,
    pub manifest: AppManifest,
    pub app_id: String,
    pub width: u32,
    pub height: u32,
    pub backend_port: Option<u16>,
    pub data_dir: String,
    pub app_dir: String,
    pub initial_proxy: String,
    pub initial_settings: Value,
    pub reload_url_on_settings: Vec<String>,
    pub url_template: String,
}

/// Duplex NDJSON control bridge over `LARP_PHONE_CTRL_PIPE` (`\\.\pipe\LarpPhoneCtrl`).
/// Zero TCP sockets, zero WebSocket stack, 100% immune to site CSP.
pub fn spawn_ctrl_bridge(
    cfg: CtrlBridgeConfig,
    proxy: EventLoopProxy<WebAppHostEvent>,
    out_rx: mpsc::Receiver<String>,
    shutdown: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name("larp-webapp-ctrl-bridge".into())
        .spawn(move || {
            let mut active_proxy = cfg.initial_proxy.clone();
            let mut last_settings = cfg.initial_settings.clone();
            let mut active_locale: &'static str = std::env::var("LARP_PHONE_LOCALE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(|s| resolve_ui_locale(&s))
                .unwrap_or_else(detect_system_locale);
            let mut client = CtrlPipeClient::new(&cfg.ctrl_pipe);

            while !shutdown.load(Ordering::Relaxed) {
                if client.connect().is_err() {
                    std::thread::sleep(Duration::from_millis(600));
                    continue;
                }

                let caps: AppCapabilities = cfg.manifest.capabilities;
                let hello = json!({
                    "type": "hello",
                    "protocol_version": PHONE_PROTOCOL_VERSION,
                    "app_id": cfg.app_id,
                    "name": cfg.manifest.name,
                    "subtitle": cfg.manifest.subtitle,
                    "accent": cfg.manifest.accent,
                    "width": cfg.width,
                    "height": cfg.height,
                    "capabilities": caps
                });
                if client.send_line(&hello.to_string()).is_err() {
                    std::thread::sleep(Duration::from_millis(600));
                    continue;
                }

                while !shutdown.load(Ordering::Relaxed) {
                    let mut had_activity = false;

                    while let Ok(msg) = out_rx.try_recv() {
                        had_activity = true;
                        if client.send_line(&msg).is_err() {
                            break;
                        }
                    }
                    if !client.is_connected() {
                        break;
                    }

                    match client.poll_lines() {
                        Ok(lines) => {
                            for line in lines {
                                had_activity = true;
                                if let Ok(val) = serde_json::from_str::<Value>(&line) {
                                    handle_incoming(
                                        &val,
                                        &cfg,
                                        &mut active_proxy,
                                        &mut last_settings,
                                        &mut active_locale,
                                        &mut client,
                                        &proxy,
                                    );
                                    if val.get("type").and_then(|v| v.as_str()) == Some("lifecycle")
                                        && val.get("state").and_then(|v| v.as_str()) == Some("terminate")
                                    {
                                        return;
                                    }
                                }
                            }
                        }
                        Err(_) => break,
                    }

                    if !had_activity {
                        std::thread::sleep(Duration::from_millis(6));
                    }
                }

                client.close();
                let _ = proxy.send_event(WebAppHostEvent::SetStreaming(false));
                std::thread::sleep(Duration::from_millis(600));
            }
        })
        .ok();
}

fn dispatch_js(payload: &Value) -> String {
    format!(
        "window.__larpPhoneAppDispatch && window.__larpPhoneAppDispatch({});",
        payload
    )
}

fn handle_incoming(
    val: &Value,
    cfg: &CtrlBridgeConfig,
    active_proxy: &mut String,
    last_settings: &mut Value,
    active_locale: &mut &'static str,
    client: &mut CtrlPipeClient,
    proxy: &EventLoopProxy<WebAppHostEvent>,
) {
    match val.get("type").and_then(|v| v.as_str()) {
        Some("welcome") => {
            let host_version = val
                .get("host_version")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let features = val
                .get("features")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let input_mode = val
                .get("input_mode")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let locale = val
                .get("locale")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !locale.is_empty() {
                *active_locale = resolve_ui_locale(locale);
            }
            if !host_version.is_empty()
                || !features.is_empty()
                || !input_mode.is_empty()
                || !locale.is_empty()
            {
                let meta_payload = json!({
                    "type": "welcome",
                    "host_version": host_version,
                    "features": features,
                    "input_mode": input_mode,
                    "locale": locale,
                });
                let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&meta_payload)));
            }
            let profile_set = val
                .get("profile_set")
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            if let Some(prof) = val.get("settings").or_else(|| val.get("profile")) {
                maybe_reload_url(prof, cfg, last_settings, *active_locale, client, proxy, false);
                *last_settings = prof.clone();
                let payload = json!({
                    "type": "profile",
                    "profile_set": profile_set,
                    "settings": prof,
                });
                let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
            }
            let active = val.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
            if active {
                let _ = proxy.send_event(WebAppHostEvent::SetStreaming(true));
                let payload = json!({ "type": "lifecycle", "state": "focus" });
                let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
            }
        }
        Some("config_update") => {
            let profile_set = val
                .get("profile_set")
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            if let Some(settings) = val.get("settings") {
                maybe_reload_url(settings, cfg, last_settings, *active_locale, client, proxy, true);
                if let Some(next_proxy) = settings.get("proxy").and_then(|v| v.as_str()) {
                    if next_proxy.trim() != active_proxy.as_str() {
                        *active_proxy = next_proxy.trim().to_string();
                        let toast = json!({
                            "type": "toast",
                            "text": if *active_locale == LOCALE_ZH_CN {
                                "代理已保存，重新打开本应用后生效"
                            } else {
                                "Proxy saved. Reopen app to apply"
                            },
                            "duration_ms": 2200
                        });
                        let _ = client.send_line(&toast.to_string());
                    }
                }
                *last_settings = settings.clone();
                let payload = json!({
                    "type": "profile",
                    "profile_set": profile_set,
                    "settings": settings,
                });
                let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
            }
        }
        Some("lifecycle") => {
            if let Some(st) = val.get("state").and_then(|v| v.as_str()) {
                match st {
                    "focus" => {
                        let _ = proxy.send_event(WebAppHostEvent::SetStreaming(true));
                        let payload = json!({ "type": "lifecycle", "state": "focus" });
                        let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
                    }
                    "blur" | "suspend" => {
                        let _ = proxy.send_event(WebAppHostEvent::SetStreaming(false));
                        let payload = json!({ "type": "lifecycle", "state": st });
                        let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
                    }
                    "terminate" => {
                        let _ = proxy.send_event(WebAppHostEvent::SetStreaming(false));
                        let payload = json!({ "type": "lifecycle", "state": "terminate" });
                        let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
                        let _ = proxy.send_event(WebAppHostEvent::Terminate);
                    }
                    _ => {}
                }
            }
        }
        Some("input") => {
            let key = val.get("key").and_then(|v| v.as_str()).unwrap_or("");
            let phase = val.get("phase").and_then(|v| v.as_str()).unwrap_or("press");
            let repeat = val.get("repeat").and_then(|v| v.as_bool()).unwrap_or(false);
            if !key.is_empty() {
                let payload = json!({
                    "type": "input",
                    "key": key,
                    "phase": phase,
                    "repeat": repeat,
                });
                let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
            }
        }
        Some("input_mode") => {
            if let Some(mode) = val.get("mode").and_then(|v| v.as_str()) {
                let payload = json!({
                    "type": "input_mode",
                    "mode": mode,
                });
                let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
            }
        }
        Some("locale") => {
            if let Some(loc) = val.get("locale").and_then(|v| v.as_str()) {
                *active_locale = resolve_ui_locale(loc);
                let payload = json!({
                    "type": "locale",
                    "locale": *active_locale,
                });
                let _ = proxy.send_event(WebAppHostEvent::EvalScript(dispatch_js(&payload)));
            }
        }
        Some("ping") => {
            let ts = val.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
            let pong = json!({ "type": "pong", "ts": ts });
            let _ = client.send_line(&pong.to_string());
        }
        _ => {}
    }
}

fn maybe_reload_url(
    next_settings: &Value,
    cfg: &CtrlBridgeConfig,
    prev_settings: &Value,
    active_locale: &str,
    client: &mut CtrlPipeClient,
    proxy: &EventLoopProxy<WebAppHostEvent>,
    notify_toast: bool,
) {
    if cfg.reload_url_on_settings.is_empty() {
        return;
    }
    let changed = cfg
        .reload_url_on_settings
        .iter()
        .any(|k| next_settings.get(k) != prev_settings.get(k));
    if !changed {
        return;
    }
    let next_url = resolve_webapp_url(
        &cfg.url_template,
        &cfg.app_id,
        next_settings,
        cfg.backend_port,
        &cfg.data_dir,
        &cfg.app_dir,
    );
    let _ = proxy.send_event(WebAppHostEvent::Navigate(next_url));
    if notify_toast {
        let toast = json!({
            "type": "toast",
            "text": if active_locale == LOCALE_ZH_CN {
                "设置已更新，正在刷新页面"
            } else {
                "Settings updated, reloading page"
            },
            "duration_ms": 1400
        });
        let _ = client.send_line(&toast.to_string());
    }
}
