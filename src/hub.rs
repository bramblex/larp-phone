use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{HubConfig, PluginEntry};
use crate::input::{InputAction, InputMode, InputPoller};
use crate::music::{MusicEngine, MusicSnapshot};
use crate::protocol::{
    AudioFocusAction, DEFAULT_HEIGHT, DEFAULT_STATUS_SHM, DEFAULT_STREAM_SHM, DEFAULT_WIDTH,
    FLAG_HIJACK_INPUT, FLAG_HUB_READY, HubToPluginMessage, LifecycleState, LogicalKey, PluginToHubMessage,
};
use crate::render::{HomeAppTile, OverlayHints, PhoneRenderer, parse_hex_color};
use crate::shm::{PluginShmReader, ShmWriter, StatusReader};

const PHONE_CLOSE_TIMEOUT: Duration = Duration::from_millis(350);
const EXIT_GRACE_DURATION: Duration = Duration::from_millis(220);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhoneState {
    Closed,
    Native,
    HubHome,
    AppActive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HubView {
    Desktop,
    Music,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Serialize)]
pub struct ConnectedPluginInfo {
    pub app_id: String,
    pub name: String,
    pub shm_name: String,
    pub connected: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct HubStatusSnapshot {
    pub state: PhoneState,
    pub view: HubView,
    pub active_plugin_id: Option<String>,
    pub server_port: u16,
    pub connected_plugins: Vec<String>,
    pub music: MusicSnapshot,
}

pub enum HubCommand {
    PluginConnected {
        app_id: String,
        name: Option<String>,
        shm_name: Option<String>,
        tx: UnboundedSender<HubToPluginMessage>,
    },
    PluginMessage {
        app_id: String,
        msg: PluginToHubMessage,
    },
    PluginDisconnected {
        app_id: String,
    },
    UpdateConfig(HubConfig),
    WebForceEnterHub,
    WebForceExitToNative,
    WebForceExitApp,
    WebLaunchApp(String),
    Shutdown,
}

struct LivePlugin {
    tx: UnboundedSender<HubToPluginMessage>,
    shm_name: Option<String>,
    display_name: Option<String>,
}

pub struct HubShared {
    pub config_path: PathBuf,
    pub config: Mutex<HubConfig>,
    pub status: Mutex<HubStatusSnapshot>,
    pub music: MusicEngine,
    pub cmd_tx: UnboundedSender<HubCommand>,
}

impl HubShared {
    pub fn snapshot_config(&self) -> HubConfig {
        self.config.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn snapshot_status(&self) -> HubStatusSnapshot {
        let mut snap = self.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
        snap.music = self.music.snapshot();
        snap
    }
}

pub struct HubRuntimeOptions {
    pub stream_shm: String,
    pub status_shm: String,
    pub always_open: bool,
    pub watch_pid: Option<u32>,
}

impl Default for HubRuntimeOptions {
    fn default() -> Self {
        Self {
            stream_shm: DEFAULT_STREAM_SHM.into(),
            status_shm: DEFAULT_STATUS_SHM.into(),
            always_open: false,
            watch_pid: None,
        }
    }
}

pub fn run_hub_loop(
    shared: Arc<HubShared>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HubCommand>,
    opts: HubRuntimeOptions,
) {
    let width = DEFAULT_WIDTH as usize;
    let height = DEFAULT_HEIGHT as usize;
    let frame_bytes = width * height * 4;

    let mut writer = match ShmWriter::create(&opts.stream_shm, DEFAULT_WIDTH, DEFAULT_HEIGHT) {
        Ok(w) => w,
        Err(err) => {
            tracing::error!("failed to create master SHM {}: {}", opts.stream_shm, err);
            return;
        }
    };

    let mut status_reader = StatusReader::new(opts.status_shm.clone());
    let mut plugin_shm = PluginShmReader::new();
    let mut poller = InputPoller::new(opts.always_open, opts.watch_pid);
    let mut renderer = PhoneRenderer::new(width, height);

    let start_instant = Instant::now();
    let mut state = if opts.always_open {
        PhoneState::HubHome
    } else {
        PhoneState::Closed
    };
    let mut view = HubView::Desktop;
    let mut home_focus: usize = 0;
    let mut active_plugin_id: Option<String> = None;
    let mut grace_until: Option<Instant> = None;

    let mut last_rt_seq: Option<u64> = None;
    let mut last_rt_change = Instant::now();
    let mut last_status_reopen = Instant::now();

    let mut plugins: HashMap<String, LivePlugin> = HashMap::new();
    let mut spawned: HashMap<String, Child> = HashMap::new();
    let mut toast: Option<(String, Instant)> = None;

    let mut frame_buf = vec![0u8; frame_bytes];
    let mut plugin_frame_buf = vec![0u8; frame_bytes];
    let mut has_plugin_frame = false;
    let mut last_render = Instant::now() - Duration::from_secs(1);
    let mut last_heartbeat = Instant::now() - Duration::from_secs(1);
    let mut last_status_sync = Instant::now() - Duration::from_secs(1);

    let show_toast = |toast_slot: &mut Option<(String, Instant)>, text: String, ms: u64| {
        *toast_slot = Some((text, Instant::now() + Duration::from_millis(ms.max(400))));
    };

    'main_loop: loop {
        let now = Instant::now();
        let now_ms = start_instant.elapsed().as_millis() as u64;

        // Clear expired toast
        if let Some((_, until)) = &toast {
            if now >= *until {
                toast = None;
            }
        }

        // 1. Drain async commands from WebSocket & HTTP server
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HubCommand::Shutdown => {
                    for (_, p) in plugins.iter() {
                        let _ = p.tx.send(HubToPluginMessage::Lifecycle {
                            state: LifecycleState::Terminate,
                        });
                    }
                    break 'main_loop;
                }
                HubCommand::UpdateConfig(new_cfg) => {
                    shared.music.reload_config(&new_cfg.music);
                    let _ = new_cfg.save(&shared.config_path);
                    *shared.config.lock().unwrap_or_else(|e| e.into_inner()) = new_cfg;
                    show_toast(&mut toast, "配置已保存并热加载".into(), 1400);
                }
                HubCommand::PluginConnected {
                    app_id,
                    name,
                    shm_name,
                    tx,
                } => {
                    let is_active = active_plugin_id.as_deref() == Some(app_id.as_str())
                        && state == PhoneState::AppActive;
                    let _ = tx.send(HubToPluginMessage::Welcome {
                        protocol_version: 1,
                        app_id: app_id.clone(),
                        active: is_active,
                    });
                    if is_active {
                        let _ = tx.send(HubToPluginMessage::Lifecycle {
                            state: LifecycleState::Focus,
                        });
                        if let Some(ref s) = shm_name {
                            plugin_shm.set_target(s);
                        }
                    }
                    plugins.insert(
                        app_id.clone(),
                        LivePlugin {
                            tx,
                            shm_name,
                            display_name: name,
                        },
                    );
                    tracing::info!("plugin connected: {}", app_id);
                }
                HubCommand::PluginMessage { app_id, msg } => match msg {
                    PluginToHubMessage::Exit { reason } => {
                        tracing::info!("plugin {} requested exit: {:?}", app_id, reason);
                        shared.music.release_audio_focus(&app_id);
                        if active_plugin_id.as_deref() == Some(app_id.as_str()) {
                            if let Some(p) = plugins.get(&app_id) {
                                let _ = p.tx.send(HubToPluginMessage::Lifecycle {
                                    state: LifecycleState::Blur,
                                });
                            }
                            active_plugin_id = None;
                            plugin_shm.close();
                            has_plugin_frame = false;
                            poller.reset_hold();
                            if state == PhoneState::AppActive {
                                state = PhoneState::HubHome;
                                view = HubView::Desktop;
                            }
                        }
                    }
                    PluginToHubMessage::AudioFocus { action } => match action {
                        AudioFocusAction::Acquire => shared.music.acquire_audio_focus(&app_id),
                        AudioFocusAction::Release => shared.music.release_audio_focus(&app_id),
                    },
                    PluginToHubMessage::Toast { text, duration_ms } => {
                        show_toast(&mut toast, text, duration_ms.unwrap_or(1400));
                    }
                    PluginToHubMessage::Hello { .. } | PluginToHubMessage::Pong { .. } => {}
                },
                HubCommand::PluginDisconnected { app_id } => {
                    plugins.remove(&app_id);
                    shared.music.release_audio_focus(&app_id);
                    tracing::info!("plugin disconnected: {}", app_id);
                    if active_plugin_id.as_deref() == Some(app_id.as_str()) && state == PhoneState::AppActive {
                        active_plugin_id = None;
                        plugin_shm.close();
                        has_plugin_frame = false;
                        poller.reset_hold();
                        state = PhoneState::HubHome;
                        view = HubView::Desktop;
                        show_toast(&mut toast, format!("插件 {} 已断开，已返回主界面", app_id), 1800);
                    }
                }
                HubCommand::WebForceEnterHub => {
                    if state != PhoneState::HubHome && state != PhoneState::AppActive {
                        state = PhoneState::HubHome;
                        view = HubView::Desktop;
                        grace_until = None;
                    }
                }
                HubCommand::WebForceExitToNative => {
                    exit_to_native(
                        &mut state,
                        &mut active_plugin_id,
                        &mut grace_until,
                        &mut plugin_shm,
                        &mut has_plugin_frame,
                        &plugins,
                        &shared.music,
                        &mut poller,
                        false,
                    );
                }
                HubCommand::WebForceExitApp => {
                    exit_active_app_to_home(
                        &mut state,
                        &mut view,
                        &mut active_plugin_id,
                        &mut plugin_shm,
                        &mut has_plugin_frame,
                        &plugins,
                        &shared.music,
                        &mut poller,
                    );
                }
                HubCommand::WebLaunchApp(app_id) => {
                    if app_id == "music" {
                        state = PhoneState::HubHome;
                        view = HubView::Music;
                    } else {
                        let cfg = shared.snapshot_config();
                        if let Some(entry) = cfg.plugins.iter().find(|p| p.id == app_id && p.enabled) {
                            launch_plugin(
                                entry,
                                cfg.server.port,
                                &mut state,
                                &mut active_plugin_id,
                                &mut plugin_shm,
                                &mut has_plugin_frame,
                                &plugins,
                                &mut spawned,
                                &mut poller,
                            );
                        }
                    }
                }
            }
        }

        // 2. Check spawned plugin process health (watchdog)
        let mut dead_ids = Vec::new();
        for (id, child) in spawned.iter_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                dead_ids.push(id.clone());
            }
        }
        for id in dead_ids {
            spawned.remove(&id);
            if active_plugin_id.as_deref() == Some(id.as_str()) && !plugins.contains_key(&id) {
                shared.music.release_audio_focus(&id);
                active_plugin_id = None;
                plugin_shm.close();
                has_plugin_frame = false;
                poller.reset_hold();
                if state == PhoneState::AppActive {
                    state = PhoneState::HubHome;
                    view = HubView::Desktop;
                    show_toast(&mut toast, format!("插件 {} 已退出", id), 1600);
                }
            }
        }

        // 3. Poll in-game phone RT status (`Local\LarpPhoneStatus`)
        if !opts.always_open {
            match status_reader.read() {
                Some(st) if st.rt_hit_seq > 0 => {
                    if last_rt_seq != Some(st.rt_hit_seq) {
                        last_rt_seq = Some(st.rt_hit_seq);
                        last_rt_change = now;
                        if state == PhoneState::Closed {
                            state = PhoneState::Native;
                            grace_until = None;
                            tracing::debug!("in-game phone opened -> NATIVE");
                        }
                    } else if state != PhoneState::Closed
                        && now.saturating_duration_since(last_rt_change) >= PHONE_CLOSE_TIMEOUT
                    {
                        handle_phone_closed(
                            &mut state,
                            &mut active_plugin_id,
                            &mut grace_until,
                            &mut plugin_shm,
                            &mut has_plugin_frame,
                            &plugins,
                            &shared.music,
                            &mut poller,
                            &mut writer,
                            now_ms,
                        );
                    }
                }
                _ => {
                    if state != PhoneState::Closed {
                        handle_phone_closed(
                            &mut state,
                            &mut active_plugin_id,
                            &mut grace_until,
                            &mut plugin_shm,
                            &mut has_plugin_frame,
                            &plugins,
                            &shared.music,
                            &mut poller,
                            &mut writer,
                            now_ms,
                        );
                    }
                    if now.saturating_duration_since(last_status_reopen) >= Duration::from_secs(2) {
                        status_reader.close();
                        last_rt_seq = None;
                        last_status_reopen = now;
                    }
                }
            }
        }

        // 4. Poll hardware input (gamepad + 10 bare keyboard keys)
        let input_mode = match state {
            PhoneState::Closed => InputMode::Closed,
            PhoneState::Native => InputMode::Native,
            PhoneState::HubHome => InputMode::HubHome,
            PhoneState::AppActive => InputMode::AppActive,
        };
        let actions = poller.poll(input_mode, now);
        for action in actions {
            match action {
                InputAction::EnterHub => {
                    if state == PhoneState::Native {
                        state = PhoneState::HubHome;
                        view = HubView::Desktop;
                        grace_until = None;
                        last_render = now - Duration::from_secs(1);
                    }
                }
                InputAction::ExitToNative => {
                    exit_to_native(
                        &mut state,
                        &mut active_plugin_id,
                        &mut grace_until,
                        &mut plugin_shm,
                        &mut has_plugin_frame,
                        &plugins,
                        &shared.music,
                        &mut poller,
                        true,
                    );
                    writer.publish_idle(now_ms, FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                }
                InputAction::ForceExitApp => {
                    exit_active_app_to_home(
                        &mut state,
                        &mut view,
                        &mut active_plugin_id,
                        &mut plugin_shm,
                        &mut has_plugin_frame,
                        &plugins,
                        &shared.music,
                        &mut poller,
                    );
                    show_toast(&mut toast, "已强制返回 Phone Hub 主界面".into(), 1500);
                    last_render = now - Duration::from_secs(1);
                }
                InputAction::Key { key, repeat } => match state {
                    PhoneState::AppActive => {
                        if let Some(ref app_id) = active_plugin_id {
                            if let Some(p) = plugins.get(app_id) {
                                let _ = p.tx.send(HubToPluginMessage::Input {
                                    key,
                                    phase: if repeat { "repeat".into() } else { "press".into() },
                                    repeat,
                                });
                            }
                        }
                    }
                    PhoneState::HubHome => {
                        let cfg = shared.snapshot_config();
                        let tiles = build_home_tiles(&cfg, &plugins);
                        match view {
                            HubView::Desktop => {
                                handle_desktop_key(
                                    key,
                                    &cfg,
                                    &tiles,
                                    &mut home_focus,
                                    &mut state,
                                    &mut view,
                                    &mut active_plugin_id,
                                    &mut grace_until,
                                    &mut plugin_shm,
                                    &mut has_plugin_frame,
                                    &plugins,
                                    &mut spawned,
                                    &shared.music,
                                    &mut poller,
                                    &mut writer,
                                    now_ms,
                                );
                            }
                            HubView::Music => {
                                handle_music_key(key, &mut view, &shared.music);
                            }
                        }
                        last_render = now - Duration::from_secs(1);
                    }
                    _ => {}
                },
            }
        }

        // 5. Render & publish frames to master SHM (`Local\LarpPhoneStreamFB`)
        let hold_prog = if state == PhoneState::AppActive {
            poller.hold_back_progress(now)
        } else {
            None
        };
        let hints = OverlayHints {
            toast: toast.as_ref().map(|(t, _)| t.clone()),
            hold_back_progress: hold_prog,
        };

        match state {
            PhoneState::Closed | PhoneState::Native => {
                let in_grace = grace_until.is_some_and(|u| now < u);
                if !in_grace {
                    grace_until = None;
                }
                if now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(50) {
                    let flags = if in_grace {
                        FLAG_HUB_READY | FLAG_HIJACK_INPUT
                    } else {
                        FLAG_HUB_READY
                    };
                    writer.publish_idle(now_ms, flags);
                    last_heartbeat = now;
                }
            }
            PhoneState::HubHome => {
                if now.saturating_duration_since(last_render) >= Duration::from_millis(50) {
                    let cfg = shared.snapshot_config();
                    let tiles = build_home_tiles(&cfg, &plugins);
                    if !tiles.is_empty() && home_focus >= tiles.len() {
                        home_focus = tiles.len() - 1;
                    }
                    let music_snap = shared.music.snapshot();
                    let clock_str = current_clock_hhmm();
                    match view {
                        HubView::Desktop => {
                            renderer.render_home(&mut frame_buf, &tiles, home_focus, &music_snap, &clock_str, &hints);
                        }
                        HubView::Music => {
                            renderer.render_music(&mut frame_buf, &music_snap, &clock_str, &hints);
                        }
                    }
                    writer.publish_bgra(&frame_buf, now_ms, FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                    last_render = now;
                    last_heartbeat = now;
                }
            }
            PhoneState::AppActive => {
                let got_new = matches!(
                    plugin_shm.read_frame(&mut plugin_frame_buf, DEFAULT_WIDTH, DEFAULT_HEIGHT),
                    Ok(true)
                );
                if got_new {
                    has_plugin_frame = true;
                }
                let has_overlay = hints.toast.is_some() || hints.hold_back_progress.is_some();

                if has_plugin_frame {
                    if got_new || (has_overlay && now.saturating_duration_since(last_render) >= Duration::from_millis(50)) {
                        frame_buf.copy_from_slice(&plugin_frame_buf);
                        if has_overlay {
                            renderer.draw_overlays(&mut frame_buf, &hints);
                        }
                        writer.publish_bgra(&frame_buf, now_ms, FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                        last_render = now;
                        last_heartbeat = now;
                    } else if now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(50) {
                        writer.refresh_heartbeat(now_ms, FLAG_HUB_READY | FLAG_HIJACK_INPUT, true);
                        last_heartbeat = now;
                    }
                } else if now.saturating_duration_since(last_render) >= Duration::from_millis(100) {
                    let cfg = shared.snapshot_config();
                    let app_id = active_plugin_id.as_deref().unwrap_or("");
                    let entry = cfg.plugins.iter().find(|p| p.id == app_id);
                    let app_name = entry
                        .map(|e| e.name.as_str())
                        .or_else(|| plugins.get(app_id).and_then(|p| p.display_name.as_deref()))
                        .unwrap_or(app_id);
                    let accent = entry
                        .map(|e| parse_hex_color(&e.accent, [59, 130, 246]))
                        .unwrap_or([59, 130, 246]);
                    let status_line = if plugins.contains_key(app_id) {
                        "插件已连接，等待画面推流..."
                    } else {
                        "正在启动插件并建立 WebSocket 连接..."
                    };
                    let clock_str = current_clock_hhmm();
                    renderer.render_plugin_loading(&mut frame_buf, app_name, status_line, accent, &clock_str, &hints);
                    writer.publish_bgra(&frame_buf, now_ms, FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                    last_render = now;
                    last_heartbeat = now;
                }
            }
        }

        // 6. Periodically persist music config changes & refresh HTTP status snapshot
        if now.saturating_duration_since(last_status_sync) >= Duration::from_millis(250) {
            if let Some(mcfg) = shared.music.take_persistable_config() {
                let mut cfg = shared.config.lock().unwrap_or_else(|e| e.into_inner());
                cfg.music = mcfg;
                let _ = cfg.save(&shared.config_path);
            }
            {
                let mut st = shared.status.lock().unwrap_or_else(|e| e.into_inner());
                st.state = state;
                st.view = view;
                st.active_plugin_id = active_plugin_id.clone();
                st.connected_plugins = plugins.keys().cloned().collect();
                st.connected_plugins.sort();
            }
            last_status_sync = now;
        }

        std::thread::sleep(Duration::from_millis(12));
    }

    // Cleanup spawned plugin processes on shutdown
    for (_, mut child) in spawned {
        let _ = child.kill();
    }
    writer.publish_idle(0, 0);
}

#[allow(clippy::too_many_arguments)]
fn handle_phone_closed(
    state: &mut PhoneState,
    active_plugin_id: &mut Option<String>,
    grace_until: &mut Option<Instant>,
    plugin_shm: &mut PluginShmReader,
    has_plugin_frame: &mut bool,
    plugins: &HashMap<String, LivePlugin>,
    music: &MusicEngine,
    poller: &mut InputPoller,
    writer: &mut ShmWriter,
    now_ms: u64,
) {
    if let Some(app_id) = active_plugin_id.take() {
        music.release_audio_focus(&app_id);
        if let Some(p) = plugins.get(&app_id) {
            let _ = p.tx.send(HubToPluginMessage::Lifecycle {
                state: LifecycleState::Suspend,
            });
        }
    }
    *state = PhoneState::Closed;
    *grace_until = None;
    *has_plugin_frame = false;
    plugin_shm.close();
    poller.reset_hold();
    writer.publish_idle(now_ms, FLAG_HUB_READY);
}

#[allow(clippy::too_many_arguments)]
fn exit_to_native(
    state: &mut PhoneState,
    active_plugin_id: &mut Option<String>,
    grace_until: &mut Option<Instant>,
    plugin_shm: &mut PluginShmReader,
    has_plugin_frame: &mut bool,
    plugins: &HashMap<String, LivePlugin>,
    music: &MusicEngine,
    poller: &mut InputPoller,
    with_grace: bool,
) {
    if let Some(app_id) = active_plugin_id.take() {
        music.release_audio_focus(&app_id);
        if let Some(p) = plugins.get(&app_id) {
            let _ = p.tx.send(HubToPluginMessage::Lifecycle {
                state: LifecycleState::Suspend,
            });
        }
    }
    *state = PhoneState::Native;
    *has_plugin_frame = false;
    plugin_shm.close();
    poller.reset_hold();
    *grace_until = if with_grace {
        Some(Instant::now() + EXIT_GRACE_DURATION)
    } else {
        None
    };
}

#[allow(clippy::too_many_arguments)]
fn exit_active_app_to_home(
    state: &mut PhoneState,
    view: &mut HubView,
    active_plugin_id: &mut Option<String>,
    plugin_shm: &mut PluginShmReader,
    has_plugin_frame: &mut bool,
    plugins: &HashMap<String, LivePlugin>,
    music: &MusicEngine,
    poller: &mut InputPoller,
) {
    if let Some(app_id) = active_plugin_id.take() {
        music.release_audio_focus(&app_id);
        if let Some(p) = plugins.get(&app_id) {
            let _ = p.tx.send(HubToPluginMessage::Lifecycle {
                state: LifecycleState::Blur,
            });
        }
    }
    *has_plugin_frame = false;
    plugin_shm.close();
    poller.reset_hold();
    *state = PhoneState::HubHome;
    *view = HubView::Desktop;
}

#[allow(clippy::too_many_arguments)]
fn launch_plugin(
    entry: &PluginEntry,
    server_port: u16,
    state: &mut PhoneState,
    active_plugin_id: &mut Option<String>,
    plugin_shm: &mut PluginShmReader,
    has_plugin_frame: &mut bool,
    plugins: &HashMap<String, LivePlugin>,
    spawned: &mut HashMap<String, Child>,
    poller: &mut InputPoller,
) {
    let target_shm = plugins
        .get(&entry.id)
        .and_then(|p| p.shm_name.clone())
        .unwrap_or_else(|| entry.effective_shm_name());

    *active_plugin_id = Some(entry.id.clone());
    *state = PhoneState::AppActive;
    *has_plugin_frame = false;
    poller.reset_hold();
    plugin_shm.set_target(&target_shm);

    if let Some(p) = plugins.get(&entry.id) {
        let _ = p.tx.send(HubToPluginMessage::Lifecycle {
            state: LifecycleState::Focus,
        });
        return;
    }

    if !entry.launch_cmd.trim().is_empty() && !spawned.contains_key(&entry.id) {
        let ws_url = format!("ws://127.0.0.1:{}/ws", server_port);
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", entry.launch_cmd.trim()])
            .env("LARP_PHONE_HUB_WS", ws_url)
            .env("LARP_PHONE_APP_ID", &entry.id)
            .env("LARP_PHONE_APP_SHM", &target_shm)
            .env("LARP_PHONE_WIDTH", DEFAULT_WIDTH.to_string())
            .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(child) = cmd.spawn() {
            spawned.insert(entry.id.clone(), child);
            tracing::info!("spawned plugin process for {}", entry.id);
        } else {
            tracing::warn!("failed to spawn launch_cmd for plugin {}", entry.id);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_desktop_key(
    key: LogicalKey,
    cfg: &HubConfig,
    tiles: &[HomeAppTile],
    focus: &mut usize,
    state: &mut PhoneState,
    view: &mut HubView,
    active_plugin_id: &mut Option<String>,
    grace_until: &mut Option<Instant>,
    plugin_shm: &mut PluginShmReader,
    has_plugin_frame: &mut bool,
    plugins: &HashMap<String, LivePlugin>,
    spawned: &mut HashMap<String, Child>,
    music: &MusicEngine,
    poller: &mut InputPoller,
    writer: &mut ShmWriter,
    now_ms: u64,
) {
    let n = tiles.len();
    match key {
        LogicalKey::Left => {
            if n > 0 {
                *focus = (*focus + n - 1) % n;
            }
        }
        LogicalKey::Right => {
            if n > 0 {
                *focus = (*focus + 1) % n;
            }
        }
        LogicalKey::Up => {
            if n > 2 {
                *focus = (*focus + n - 2) % n;
            } else if n > 0 {
                *focus = (*focus + n - 1) % n;
            }
        }
        LogicalKey::Down => {
            if n > 2 {
                *focus = (*focus + 2) % n;
            } else if n > 0 {
                *focus = (*focus + 1) % n;
            }
        }
        LogicalKey::Confirm => {
            if let Some(tile) = tiles.get(*focus) {
                if tile.is_music {
                    *view = HubView::Music;
                } else if let Some(entry) = cfg.plugins.iter().find(|p| p.id == tile.id && p.enabled) {
                    launch_plugin(
                        entry,
                        cfg.server.port,
                        state,
                        active_plugin_id,
                        plugin_shm,
                        has_plugin_frame,
                        plugins,
                        spawned,
                        poller,
                    );
                }
            }
        }
        LogicalKey::Back => {
            exit_to_native(
                state,
                active_plugin_id,
                grace_until,
                plugin_shm,
                has_plugin_frame,
                plugins,
                music,
                poller,
                true,
            );
            writer.publish_idle(now_ms, FLAG_HUB_READY | FLAG_HIJACK_INPUT);
        }
        LogicalKey::Fn1 => {
            music.toggle();
        }
        LogicalKey::Fn2 => {
            music.next();
        }
    }
}

fn handle_music_key(key: LogicalKey, view: &mut HubView, music: &MusicEngine) {
    match key {
        LogicalKey::Up => music.move_focus(-1),
        LogicalKey::Down => music.move_focus(1),
        LogicalKey::Left => music.prev(),
        LogicalKey::Right => music.next(),
        LogicalKey::Confirm => music.play_focused(),
        LogicalKey::Back => *view = HubView::Desktop,
        LogicalKey::Fn1 => music.cycle_mode(),
        LogicalKey::Fn2 => music.step_volume(),
    }
}

fn build_home_tiles(cfg: &HubConfig, live: &HashMap<String, LivePlugin>) -> Vec<HomeAppTile> {
    let mut tiles = vec![HomeAppTile {
        id: "music".into(),
        name: "音乐".into(),
        subtitle: "本地后台播放".into(),
        accent: [30, 215, 96],
        icon_path: String::new(),
        connected: true,
        is_music: true,
    }];
    for p in &cfg.plugins {
        if !p.enabled {
            continue;
        }
        tiles.push(HomeAppTile {
            id: p.id.clone(),
            name: p.name.clone(),
            subtitle: p.subtitle.clone(),
            accent: parse_hex_color(&p.accent, [59, 130, 246]),
            icon_path: p.icon_path.clone(),
            connected: live.contains_key(&p.id),
            is_music: false,
        });
    }
    tiles
}

fn current_clock_hhmm() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Local UTC+8 fallback-free Windows local time via GetLocalTime
    #[repr(C)]
    #[derive(Default)]
    struct SystemTimeWin {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }
    let mut st = SystemTimeWin::default();
    unsafe { GetLocalTime(&mut st) };
    if st.w_year > 0 {
        format!("{:02}:{:02}", st.w_hour, st.w_minute)
    } else {
        let mins = (secs / 60) % 1440;
        format!("{:02}:{:02}", mins / 60, mins % 60)
    }
}
