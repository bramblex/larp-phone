use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use larp_phone_protocol::{
    AppCapabilities, AppManifest, PHONE_PROTOCOL_VERSION, resolve_webapp_url,
};
use serde_json::{Value, json};
use tao::event_loop::EventLoopProxy;
use tungstenite::Message;

#[derive(Debug)]
pub enum WebAppHostEvent {
    EvalScript(String),
    Navigate(String),
    SetStreaming(bool),
    Terminate,
}

pub struct WsBridgeConfig {
    pub ws_url: String,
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

pub fn spawn_ws_bridge(
    cfg: WsBridgeConfig,
    proxy: EventLoopProxy<WebAppHostEvent>,
    out_rx: mpsc::Receiver<String>,
    shutdown: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name("larp-webapp-ws-bridge".into())
        .spawn(move || {
            let mut active_proxy = cfg.initial_proxy.clone();
            let mut last_settings = cfg.initial_settings.clone();

            while !shutdown.load(Ordering::Relaxed) {
                match tungstenite::connect(&cfg.ws_url) {
                    Ok((mut sock, _)) => {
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
                        if sock.send(Message::Text(hello.to_string().into())).is_err() {
                            std::thread::sleep(Duration::from_millis(1200));
                            continue;
                        }
                        if let tungstenite::stream::MaybeTlsStream::Plain(ref tcp) = *sock.get_ref() {
                            let _ = tcp.set_nonblocking(true);
                        }

                        while !shutdown.load(Ordering::Relaxed) {
                            while let Ok(msg) = out_rx.try_recv() {
                                if sock.send(Message::Text(msg.into())).is_err() {
                                    break;
                                }
                            }
                            match sock.read() {
                                Ok(Message::Text(txt)) => {
                                    if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                        handle_incoming(
                                            &val,
                                            &cfg,
                                            &mut active_proxy,
                                            &mut last_settings,
                                            &mut sock,
                                            &proxy,
                                        );
                                        if val.get("type").and_then(|v| v.as_str()) == Some("lifecycle")
                                            && val.get("state").and_then(|v| v.as_str()) == Some("terminate")
                                        {
                                            return;
                                        }
                                    }
                                }
                                Ok(Message::Close(_)) => break,
                                Ok(_) => {}
                                Err(tungstenite::Error::Io(ref e))
                                    if e.kind() == std::io::ErrorKind::WouldBlock =>
                                {
                                    std::thread::sleep(Duration::from_millis(8));
                                }
                                Err(_) => break,
                            }
                        }
                        let _ = proxy.send_event(WebAppHostEvent::SetStreaming(false));
                    }
                    Err(_) => {}
                }
                std::thread::sleep(Duration::from_millis(1200));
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

fn handle_incoming<S: std::io::Read + std::io::Write>(
    val: &Value,
    cfg: &WsBridgeConfig,
    active_proxy: &mut String,
    last_settings: &mut Value,
    sock: &mut tungstenite::WebSocket<S>,
    proxy: &EventLoopProxy<WebAppHostEvent>,
) {
    match val.get("type").and_then(|v| v.as_str()) {
        Some("welcome") => {
            let profile_set = val
                .get("profile_set")
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            if let Some(prof) = val.get("profile") {
                maybe_reload_url(prof, cfg, last_settings, sock, proxy, false);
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
                maybe_reload_url(settings, cfg, last_settings, sock, proxy, true);
                if let Some(next_proxy) = settings.get("proxy").and_then(|v| v.as_str()) {
                    if next_proxy.trim() != active_proxy.as_str() {
                        *active_proxy = next_proxy.trim().to_string();
                        let toast = json!({
                            "type": "toast",
                            "text": "代理已保存，重新打开本应用后生效",
                            "duration_ms": 2200
                        });
                        let _ = sock.send(Message::Text(toast.to_string().into()));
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
        Some("ping") => {
            let ts = val.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
            let pong = json!({ "type": "pong", "ts": ts });
            let _ = sock.send(Message::Text(pong.to_string().into()));
        }
        _ => {}
    }
}

fn maybe_reload_url<S: std::io::Read + std::io::Write>(
    next_settings: &Value,
    cfg: &WsBridgeConfig,
    prev_settings: &Value,
    sock: &mut tungstenite::WebSocket<S>,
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
            "text": "设置已更新，正在刷新页面",
            "duration_ms": 1400
        });
        let _ = sock.send(Message::Text(toast.to_string().into()));
    }
}
