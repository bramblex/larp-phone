use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{HubConfig, PluginProfile, ResolvedPlugin};
use crate::input::{InputAction, InputMode, InputPoller, KeyPhase};
use crate::music::{MusicEngine, MusicSnapshot};
use crate::plugins::{
    EphemeralPluginMeta, compute_workspace_fingerprint, list_profile_sets, resolve_all_plugins,
    save_plugin_profile, validate_profile_set,
};
use crate::protocol::{
    AudioFocusAction, DEFAULT_HEIGHT, DEFAULT_STATUS_SHM, DEFAULT_STREAM_SHM, DEFAULT_WIDTH,
    FLAG_HIJACK_INPUT, FLAG_HUB_READY, HUB_PROTOCOL_VERSION, HubToPluginMessage, LifecycleState,
    LogicalKey, PluginCapabilities, PluginToHubMessage,
};
use crate::render::{HOME_GRID_COLS, HomeAppTile, OverlayHints, PhoneRenderer, parse_hex_color};
use crate::shm::{PluginShmReader, ShmWriter, StatusReader};

const PHONE_CLOSE_TIMEOUT: Duration = Duration::from_millis(800);
const EXIT_GRACE_DURATION: Duration = Duration::from_millis(220);
const WORKSPACE_SCAN_INTERVAL: Duration = Duration::from_millis(1500);
const SHUTDOWN_GRACE_TIMEOUT: Duration = Duration::from_millis(800);

/// Kernel-enforced Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
/// Every spawned plugin (and all of its Electron / WebView2 / helper descendants) is assigned to
/// this Job so that when Phone Hub exits — normally, via `--watch-pid`, or even on crash/hard kill —
/// Windows terminates the entire plugin process tree with zero orphan processes left behind.
struct PluginJobGroup {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for PluginJobGroup {}

impl PluginJobGroup {
    fn new() -> Option<Self> {
        #[cfg(windows)]
        {
            use std::mem::{size_of, zeroed};
            use std::ptr;
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            };

            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                tracing::warn!("CreateJobObjectW failed: {}", std::io::Error::last_os_error());
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                tracing::warn!("SetInformationJobObject failed: {}", std::io::Error::last_os_error());
                unsafe { CloseHandle(handle) };
                return None;
            }
            Some(Self { handle })
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    fn assign_child(&self, child: &Child) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

            let proc_handle = child.as_raw_handle() as HANDLE;
            let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
            if ok == 0 {
                tracing::warn!(
                    "AssignProcessToJobObject(pid={}) failed: {}",
                    child.id(),
                    std::io::Error::last_os_error()
                );
                false
            } else {
                true
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            false
        }
    }

    fn terminate_all(&self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            unsafe {
                let _ = TerminateJobObject(self.handle, 0);
            }
        }
    }
}

impl Drop for PluginJobGroup {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

struct PluginProcessManager {
    children: HashMap<String, (Child, bool)>,
    job: Option<PluginJobGroup>,
}

impl PluginProcessManager {
    fn new() -> Self {
        Self {
            children: HashMap::new(),
            job: PluginJobGroup::new(),
        }
    }

    fn contains_key(&self, id: &str) -> bool {
        self.children.contains_key(id)
    }

    fn insert(&mut self, id: String, child: Child) {
        let assigned = self.job.as_ref().is_some_and(|j| j.assign_child(&child));
        self.children.insert(id, (child, assigned));
    }

    fn track_auxiliary(&self, child: &Child) {
        if let Some(j) = self.job.as_ref() {
            let _ = j.assign_child(child);
        }
    }

    fn poll_dead(&mut self) -> Vec<String> {
        let mut dead = Vec::new();
        for (id, (child, _)) in self.children.iter_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                dead.push(id.clone());
            }
        }
        for id in &dead {
            self.children.remove(id);
        }
        dead
    }

    /// Gracefully waits briefly after `LifecycleState::Terminate` so plugins can flush saves,
    /// then force-terminates the entire Job Object process tree (plus fallback `taskkill /T /F`
    /// for any process that could not be assigned to the Job).
    fn shutdown_all(&mut self) {
        if !self.children.is_empty() {
            let deadline = Instant::now() + SHUTDOWN_GRACE_TIMEOUT;
            while Instant::now() < deadline {
                let mut all_exited = true;
                for (_, (child, _)) in self.children.iter_mut() {
                    if !matches!(child.try_wait(), Ok(Some(_))) {
                        all_exited = false;
                    }
                }
                if all_exited {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        }

        // Terminate the entire Windows Job Object process tree (Electron / WebView2 / helper processes).
        if let Some(job) = self.job.as_ref() {
            job.terminate_all();
        }

        // Fallback cleanup for any remaining children (or processes not assigned to the Job).
        for (_, (mut child, assigned)) in self.children.drain() {
            if !assigned {
                kill_process_tree_fallback(child.id());
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn kill_process_tree_fallback(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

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

#[derive(Clone, Debug, Serialize)]
pub struct HubStatusSnapshot {
    pub state: PhoneState,
    pub view: HubView,
    pub active_plugin_id: Option<String>,
    pub active_profile: String,
    pub profile_sets: Vec<String>,
    pub server_port: u16,
    pub connected_plugins: Vec<String>,
    pub music: MusicSnapshot,
}

pub enum HubCommand {
    PluginConnected {
        app_id: String,
        conn_id: u64,
        name: Option<String>,
        subtitle: Option<String>,
        accent: Option<String>,
        shm_name: Option<String>,
        capabilities: PluginCapabilities,
        tx: UnboundedSender<HubToPluginMessage>,
    },
    PluginMessage {
        app_id: String,
        msg: PluginToHubMessage,
    },
    PluginDisconnected {
        app_id: String,
        conn_id: u64,
    },
    UpdateConfig(HubConfig),
    UpdatePluginProfile {
        app_id: String,
        profile: PluginProfile,
    },
    SwitchProfileSet(String),
    RescanPlugins,
    WebForceEnterHub,
    WebForceExitToNative,
    WebForceExitApp,
    WebLaunchApp(String),
    WebOpenLogin(String),
    Shutdown,
}

struct LivePlugin {
    conn_id: u64,
    tx: UnboundedSender<HubToPluginMessage>,
    meta: EphemeralPluginMeta,
}

pub struct HubShared {
    pub config_path: PathBuf,
    pub config: Mutex<HubConfig>,
    pub resolved_plugins: Mutex<Vec<ResolvedPlugin>>,
    pub status: Mutex<HubStatusSnapshot>,
    pub music: MusicEngine,
    pub cmd_tx: UnboundedSender<HubCommand>,
}

impl HubShared {
    pub fn snapshot_config(&self) -> HubConfig {
        self.config.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn snapshot_resolved_plugins(&self) -> Vec<ResolvedPlugin> {
        self.resolved_plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
    let mut prefer_hub_on_open = shared.snapshot_config().prefer_hub_on_open;
    let mut view = HubView::Desktop;
    let mut home_focus: usize = 0;
    let mut active_plugin_id: Option<String> = None;
    let mut grace_until: Option<Instant> = None;

    let mut last_rt_seq: Option<u64> = None;
    let mut last_rt_change = Instant::now();
    let mut last_status_reopen = Instant::now();

    let mut plugins: HashMap<String, LivePlugin> = HashMap::new();
    let mut spawned = PluginProcessManager::new();
    let mut unread_badges: HashMap<String, u32> = HashMap::new();
    let mut last_pushed_settings: HashMap<String, (String, serde_json::Value)> = HashMap::new();
    let mut toast: Option<(String, Instant)> = None;

    let mut frame_buf = vec![0u8; frame_bytes];
    let mut plugin_frame_buf = vec![0u8; frame_bytes];
    let mut has_plugin_frame = false;
    let mut last_render = Instant::now() - Duration::from_secs(1);
    let mut last_heartbeat = Instant::now() - Duration::from_secs(1);
    let mut last_status_sync = Instant::now() - Duration::from_secs(1);
    let mut last_workspace_scan = Instant::now() - Duration::from_secs(5);

    let show_toast = |toast_slot: &mut Option<(String, Instant)>, text: String, ms: u64| {
        *toast_slot = Some((text, Instant::now() + Duration::from_millis(ms.max(400))));
    };

    // Initial scan & autostart
    let mut resolved_cache = refresh_resolved_and_sync(
        &shared,
        &plugins,
        &unread_badges,
        &mut spawned,
        &mut last_pushed_settings,
        true,
    );
    let mut last_workspace_fp = {
        let cfg = shared.snapshot_config();
        compute_workspace_fingerprint(
            &cfg.resolve_plugins_dir(&shared.config_path),
            &cfg.resolve_profiles_dir(&shared.config_path),
            &cfg.effective_active_profile(),
        )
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

        // 0. Periodic dynamic workspace scan (hot-detect drop-in `plugins/` & `profiles/` edits)
        if now.saturating_duration_since(last_workspace_scan) >= WORKSPACE_SCAN_INTERVAL {
            last_workspace_scan = now;
            let cfg = shared.snapshot_config();
            let fp = compute_workspace_fingerprint(
                &cfg.resolve_plugins_dir(&shared.config_path),
                &cfg.resolve_profiles_dir(&shared.config_path),
                &cfg.effective_active_profile(),
            );
            if fp != last_workspace_fp {
                last_workspace_fp = fp;
                resolved_cache = refresh_resolved_and_sync(
                    &shared,
                    &plugins,
                    &unread_badges,
                    &mut spawned,
                    &mut last_pushed_settings,
                    true,
                );
                sync_active_input_caps(&active_plugin_id, &resolved_cache, &mut poller);
                last_render = now - Duration::from_secs(1);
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
                HubCommand::UpdateConfig(mut new_cfg) => {
                    if new_cfg.active_profile.trim().is_empty() {
                        new_cfg.active_profile = "default".into();
                    }
                    prefer_hub_on_open = new_cfg.prefer_hub_on_open;
                    shared.music.reload_config(&new_cfg.music);
                    let _ = new_cfg.save(&shared.config_path);
                    *shared.config.lock().unwrap_or_else(|e| e.into_inner()) = new_cfg;
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &plugins,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        true,
                    );
                    sync_active_input_caps(&active_plugin_id, &resolved_cache, &mut poller);
                    show_toast(&mut toast, "配置已保存并热加载".into(), 1400);
                    last_render = now - Duration::from_secs(1);
                }
                HubCommand::UpdatePluginProfile { app_id, profile } => {
                    let cfg = shared.snapshot_config();
                    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
                    let active_set = cfg.effective_active_profile();
                    if let Err(err) = save_plugin_profile(&profiles_dir, &active_set, &app_id, &profile) {
                        tracing::warn!("failed to save profile for {}: {}", app_id, err);
                    } else {
                        resolved_cache = refresh_resolved_and_sync(
                            &shared,
                            &plugins,
                            &unread_badges,
                            &mut spawned,
                            &mut last_pushed_settings,
                            true,
                        );
                        sync_active_input_caps(&active_plugin_id, &resolved_cache, &mut poller);
                        show_toast(&mut toast, format!("插件 {} Profile 已热更新", app_id), 1400);
                        last_render = now - Duration::from_secs(1);
                    }
                }
                HubCommand::SwitchProfileSet(new_set) => {
                    if let Ok(clean_set) = validate_profile_set(&new_set) {
                        let mut cfg = shared.snapshot_config();
                        let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
                        let _ = std::fs::create_dir_all(profiles_dir.join(&clean_set));
                        cfg.active_profile = clean_set.clone();
                        let _ = cfg.save(&shared.config_path);
                        *shared.config.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
                        resolved_cache = refresh_resolved_and_sync(
                            &shared,
                            &plugins,
                            &unread_badges,
                            &mut spawned,
                            &mut last_pushed_settings,
                            true,
                        );
                        sync_active_input_caps(&active_plugin_id, &resolved_cache, &mut poller);
                        show_toast(&mut toast, format!("已切换场景 Profile: {}", clean_set), 1500);
                        last_render = now - Duration::from_secs(1);
                    }
                }
                HubCommand::RescanPlugins => {
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &plugins,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        true,
                    );
                    let cfg = shared.snapshot_config();
                    last_workspace_fp = compute_workspace_fingerprint(
                        &cfg.resolve_plugins_dir(&shared.config_path),
                        &cfg.resolve_profiles_dir(&shared.config_path),
                        &cfg.effective_active_profile(),
                    );
                    sync_active_input_caps(&active_plugin_id, &resolved_cache, &mut poller);
                    show_toast(&mut toast, format!("已刷新插件列表 ({} 个)", resolved_cache.len()), 1300);
                    last_render = now - Duration::from_secs(1);
                }
                HubCommand::PluginConnected {
                    app_id,
                    conn_id,
                    name,
                    subtitle,
                    accent,
                    shm_name,
                    capabilities,
                    tx,
                } => {
                    plugins.insert(
                        app_id.clone(),
                        LivePlugin {
                            conn_id,
                            tx: tx.clone(),
                            meta: EphemeralPluginMeta {
                                display_name: name,
                                subtitle,
                                accent,
                                shm_name: shm_name.clone(),
                                capabilities,
                            },
                        },
                    );
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &plugins,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        false,
                    );

                    let cfg = shared.snapshot_config();
                    let active_set = cfg.effective_active_profile();
                    let effective_settings = resolved_cache
                        .iter()
                        .find(|p| p.id == app_id)
                        .map(|p| p.effective_settings.clone())
                        .unwrap_or_else(|| serde_json::json!({}));
                    last_pushed_settings.insert(app_id.clone(), (active_set.clone(), effective_settings.clone()));

                    let is_active = active_plugin_id.as_deref() == Some(app_id.as_str())
                        && state == PhoneState::AppActive;
                    let _ = tx.send(HubToPluginMessage::Welcome {
                        protocol_version: HUB_PROTOCOL_VERSION,
                        app_id: app_id.clone(),
                        active: is_active,
                        profile_set: Some(active_set),
                        profile: Some(effective_settings),
                    });
                    if is_active {
                        sync_active_input_caps(&active_plugin_id, &resolved_cache, &mut poller);
                        let _ = tx.send(HubToPluginMessage::Lifecycle {
                            state: LifecycleState::Focus,
                        });
                        if let Some(ref s) = shm_name {
                            plugin_shm.set_target(s);
                        }
                    }
                    last_render = now - Duration::from_secs(1);
                    tracing::info!("plugin connected: {}", app_id);
                }
                HubCommand::PluginMessage { app_id, msg } => match msg {
                    PluginToHubMessage::Exit { reason } => {
                        tracing::info!("plugin {} requested exit: {:?}", app_id, reason);
                        let keep_bg_audio = plugin_has_background_audio(&app_id, &plugins, &resolved_cache);
                        if !keep_bg_audio {
                            shared.music.release_audio_focus(&app_id);
                        }
                        if active_plugin_id.as_deref() == Some(app_id.as_str()) {
                            if let Some(p) = plugins.get(&app_id) {
                                let _ = p.tx.send(HubToPluginMessage::Lifecycle {
                                    state: LifecycleState::Blur,
                                });
                            }
                            active_plugin_id = None;
                            plugin_shm.close();
                            has_plugin_frame = false;
                            poller.set_disable_hold_exit(false);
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
                    PluginToHubMessage::Notification {
                        title,
                        body,
                        badge_count,
                        duration_ms,
                        ..
                    } => {
                        let is_fg = active_plugin_id.as_deref() == Some(app_id.as_str())
                            && state == PhoneState::AppActive;
                        if let Some(n) = badge_count {
                            if n == 0 {
                                unread_badges.remove(&app_id);
                            } else {
                                unread_badges.insert(app_id.clone(), n);
                            }
                        } else if !is_fg {
                            *unread_badges.entry(app_id.clone()).or_insert(0) += 1;
                        }
                        let banner = if body.trim().is_empty() {
                            title
                        } else {
                            format!("{}: {}", title, body)
                        };
                        show_toast(&mut toast, banner, duration_ms.unwrap_or(2400));
                        resolved_cache = refresh_resolved_and_sync(
                            &shared,
                            &plugins,
                            &unread_badges,
                            &mut spawned,
                            &mut last_pushed_settings,
                            false,
                        );
                        last_render = now - Duration::from_secs(1);
                    }
                    PluginToHubMessage::Hello { .. } | PluginToHubMessage::Pong { .. } => {}
                },
                HubCommand::PluginDisconnected { app_id, conn_id } => {
                    if plugins.get(&app_id).is_some_and(|p| p.conn_id != conn_id) {
                        tracing::debug!("ignoring stale disconnect for {} (conn_id={})", app_id, conn_id);
                        continue;
                    }
                    plugins.remove(&app_id);
                    last_pushed_settings.remove(&app_id);
                    shared.music.release_audio_focus(&app_id);
                    tracing::info!("plugin disconnected: {}", app_id);
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &plugins,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        false,
                    );
                    if active_plugin_id.as_deref() == Some(app_id.as_str()) && state == PhoneState::AppActive {
                        active_plugin_id = None;
                        plugin_shm.close();
                        has_plugin_frame = false;
                        poller.set_disable_hold_exit(false);
                        poller.reset_hold();
                        state = PhoneState::HubHome;
                        view = HubView::Desktop;
                        show_toast(&mut toast, format!("插件 {} 已断开，已返回主界面", app_id), 1800);
                    }
                    last_render = now - Duration::from_secs(1);
                }
                HubCommand::WebForceEnterHub => {
                    set_prefer_hub_on_open(&shared, &mut prefer_hub_on_open, true);
                    if state != PhoneState::HubHome && state != PhoneState::AppActive {
                        state = PhoneState::HubHome;
                        view = HubView::Desktop;
                        grace_until = None;
                    }
                }
                HubCommand::WebForceExitToNative => {
                    set_prefer_hub_on_open(&shared, &mut prefer_hub_on_open, false);
                    exit_to_native(
                        &mut state,
                        &mut active_plugin_id,
                        &mut grace_until,
                        &mut plugin_shm,
                        &mut has_plugin_frame,
                        &plugins,
                        &resolved_cache,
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
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
                    );
                }
                HubCommand::WebLaunchApp(app_id) => {
                    if app_id == "music" {
                        state = PhoneState::HubHome;
                        view = HubView::Music;
                    } else if let Some(entry) = resolved_cache
                        .iter()
                        .find(|p| p.id == app_id && p.enabled)
                        .cloned()
                    {
                        let cfg = shared.snapshot_config();
                        unread_badges.remove(&entry.id);
                        launch_plugin(
                            &entry,
                            cfg.server.port,
                            &mut state,
                            &mut active_plugin_id,
                            &mut plugin_shm,
                            &mut has_plugin_frame,
                            &plugins,
                            &mut spawned,
                            &mut poller,
                        );
                        resolved_cache = refresh_resolved_and_sync(
                            &shared,
                            &plugins,
                            &unread_badges,
                            &mut spawned,
                            &mut last_pushed_settings,
                            false,
                        );
                    }
                }
                HubCommand::WebOpenLogin(app_id) => {
                    if let Some(entry) = resolved_cache.iter().find(|p| p.id == app_id).cloned() {
                        spawn_plugin_login_window(&entry, &spawned);
                        show_toast(&mut toast, format!("已打开 {} 外部登录窗口", entry.name), 1600);
                    }
                }
            }
        }

        // 2. Check spawned plugin process health (watchdog)
        for id in spawned.poll_dead() {
            if active_plugin_id.as_deref() == Some(id.as_str()) && !plugins.contains_key(&id) {
                shared.music.release_audio_focus(&id);
                active_plugin_id = None;
                plugin_shm.close();
                has_plugin_frame = false;
                poller.set_disable_hold_exit(false);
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
                            grace_until = None;
                            if prefer_hub_on_open {
                                state = PhoneState::HubHome;
                                view = HubView::Desktop;
                                last_render = now - Duration::from_secs(1);
                                tracing::debug!("in-game phone opened -> HUB_HOME (sticky)");
                            } else {
                                state = PhoneState::Native;
                                tracing::debug!("in-game phone opened -> NATIVE");
                            }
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
                            &resolved_cache,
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
                            &resolved_cache,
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
                    set_prefer_hub_on_open(&shared, &mut prefer_hub_on_open, true);
                    if state == PhoneState::Native {
                        state = PhoneState::HubHome;
                        view = HubView::Desktop;
                        grace_until = None;
                        last_render = now - Duration::from_secs(1);
                    }
                }
                InputAction::ExitToNative => {
                    set_prefer_hub_on_open(&shared, &mut prefer_hub_on_open, false);
                    exit_to_native(
                        &mut state,
                        &mut active_plugin_id,
                        &mut grace_until,
                        &mut plugin_shm,
                        &mut has_plugin_frame,
                        &plugins,
                        &resolved_cache,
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
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
                    );
                    show_toast(&mut toast, "已强制返回 Phone Hub 主界面".into(), 1500);
                    last_render = now - Duration::from_secs(1);
                }
                InputAction::Key { key, phase } => match state {
                    PhoneState::AppActive => {
                        if let Some(ref app_id) = active_plugin_id {
                            if let Some(p) = plugins.get(app_id) {
                                let wants_release = plugin_wants_key_release(app_id, &plugins, &resolved_cache);
                                if phase != KeyPhase::Release || wants_release {
                                    let _ = p.tx.send(HubToPluginMessage::Input {
                                        key,
                                        phase: phase.as_str().into(),
                                        repeat: phase == KeyPhase::Repeat,
                                    });
                                }
                            }
                        }
                    }
                    PhoneState::HubHome => {
                        if phase == KeyPhase::Release {
                            continue;
                        }
                        let cfg = shared.snapshot_config();
                        let tiles = build_home_tiles(&resolved_cache);
                        match view {
                            HubView::Desktop => {
                                let launched_id = handle_desktop_key(
                                    key,
                                    &cfg,
                                    &resolved_cache,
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
                                if let Some(lid) = launched_id {
                                    if unread_badges.remove(&lid).is_some() {
                                        resolved_cache = refresh_resolved_and_sync(
                                            &shared,
                                            &plugins,
                                            &unread_badges,
                                            &mut spawned,
                                            &mut last_pushed_settings,
                                            false,
                                        );
                                    }
                                }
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
            hold_exit_uses_r3: poller.hold_exit_uses_r3(),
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
                    let tiles = build_home_tiles(&resolved_cache);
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
                    let app_id = active_plugin_id.as_deref().unwrap_or("");
                    let entry = resolved_cache.iter().find(|p| p.id == app_id);
                    let app_name = entry
                        .map(|e| e.name.as_str())
                        .or_else(|| plugins.get(app_id).and_then(|p| p.meta.display_name.as_deref()))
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
                let cfg = shared.snapshot_config();
                let active_profile = cfg.effective_active_profile();
                let profile_sets = list_profile_sets(&cfg.resolve_profiles_dir(&shared.config_path), &active_profile);
                let mut st = shared.status.lock().unwrap_or_else(|e| e.into_inner());
                st.state = state;
                st.view = view;
                st.active_plugin_id = active_plugin_id.clone();
                st.active_profile = active_profile;
                st.profile_sets = profile_sets;
                st.connected_plugins = plugins.keys().cloned().collect();
                st.connected_plugins.sort();
            }
            last_status_sync = now;
        }

        std::thread::sleep(Duration::from_millis(12));
    }

    // Gracefully wait for plugins to flush saves, then terminate the entire plugin Job tree.
    spawned.shutdown_all();
    writer.publish_idle(0, 0);
}

fn refresh_resolved_and_sync(
    shared: &HubShared,
    live_plugins: &HashMap<String, LivePlugin>,
    badges: &HashMap<String, u32>,
    spawned: &mut PluginProcessManager,
    last_pushed_settings: &mut HashMap<String, (String, serde_json::Value)>,
    allow_autostart: bool,
) -> Vec<ResolvedPlugin> {
    let cfg = shared.snapshot_config();
    let active_set = cfg.effective_active_profile();
    let live_meta: HashMap<String, EphemeralPluginMeta> = live_plugins
        .iter()
        .map(|(k, v)| (k.clone(), v.meta.clone()))
        .collect();
    let resolved = resolve_all_plugins(&cfg, &shared.config_path, &live_meta, badges);
    *shared
        .resolved_plugins
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = resolved.clone();

    // Hot-push `config_update` to connected plugins whose settings or profile set changed
    for rp in &resolved {
        if let Some(lp) = live_plugins.get(&rp.id) {
            let key = (active_set.clone(), rp.effective_settings.clone());
            if last_pushed_settings.get(&rp.id) != Some(&key) {
                let _ = lp.tx.send(HubToPluginMessage::ConfigUpdate {
                    profile_set: active_set.clone(),
                    settings: rp.effective_settings.clone(),
                });
                last_pushed_settings.insert(rp.id.clone(), key);
            }
        }
        // Autostart background plugins (e.g. notification mirror / background radio)
        if allow_autostart
            && rp.enabled
            && rp.capabilities.autostart
            && !rp.launch_cmd.trim().is_empty()
            && !live_plugins.contains_key(&rp.id)
            && !spawned.contains_key(&rp.id)
        {
            spawn_plugin_process(rp, cfg.server.port, &rp.shm_name, spawned);
        }
    }

    resolved
}

fn sync_active_input_caps(
    active_plugin_id: &Option<String>,
    resolved: &[ResolvedPlugin],
    poller: &mut InputPoller,
) {
    let disable = active_plugin_id
        .as_deref()
        .and_then(|id| resolved.iter().find(|p| p.id == id))
        .is_some_and(|p| p.capabilities.disable_hold_exit);
    poller.set_disable_hold_exit(disable);
}

fn plugin_has_background_audio(
    app_id: &str,
    plugins: &HashMap<String, LivePlugin>,
    resolved: &[ResolvedPlugin],
) -> bool {
    let live_flag = plugins
        .get(app_id)
        .is_some_and(|p| p.meta.capabilities.background_audio);
    let manifest_flag = resolved
        .iter()
        .find(|p| p.id == app_id)
        .is_some_and(|p| p.capabilities.background_audio);
    live_flag || manifest_flag
}

fn plugin_wants_key_release(
    app_id: &str,
    plugins: &HashMap<String, LivePlugin>,
    resolved: &[ResolvedPlugin],
) -> bool {
    let live_flag = plugins
        .get(app_id)
        .is_some_and(|p| p.meta.capabilities.wants_key_release());
    let manifest_flag = resolved
        .iter()
        .find(|p| p.id == app_id)
        .is_some_and(|p| p.capabilities.wants_key_release());
    live_flag || manifest_flag
}

#[allow(clippy::too_many_arguments)]
fn handle_phone_closed(
    state: &mut PhoneState,
    active_plugin_id: &mut Option<String>,
    grace_until: &mut Option<Instant>,
    plugin_shm: &mut PluginShmReader,
    has_plugin_frame: &mut bool,
    plugins: &HashMap<String, LivePlugin>,
    resolved: &[ResolvedPlugin],
    music: &MusicEngine,
    poller: &mut InputPoller,
    writer: &mut ShmWriter,
    now_ms: u64,
) {
    if let Some(app_id) = active_plugin_id.take() {
        if !plugin_has_background_audio(&app_id, plugins, resolved) {
            music.release_audio_focus(&app_id);
        }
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
    poller.set_disable_hold_exit(false);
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
    resolved: &[ResolvedPlugin],
    music: &MusicEngine,
    poller: &mut InputPoller,
    with_grace: bool,
) {
    if let Some(app_id) = active_plugin_id.take() {
        if !plugin_has_background_audio(&app_id, plugins, resolved) {
            music.release_audio_focus(&app_id);
        }
        if let Some(p) = plugins.get(&app_id) {
            let _ = p.tx.send(HubToPluginMessage::Lifecycle {
                state: LifecycleState::Suspend,
            });
        }
    }
    *state = PhoneState::Native;
    *has_plugin_frame = false;
    plugin_shm.close();
    poller.set_disable_hold_exit(false);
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
    resolved: &[ResolvedPlugin],
    music: &MusicEngine,
    poller: &mut InputPoller,
) {
    if let Some(app_id) = active_plugin_id.take() {
        if !plugin_has_background_audio(&app_id, plugins, resolved) {
            music.release_audio_focus(&app_id);
        }
        if let Some(p) = plugins.get(&app_id) {
            let _ = p.tx.send(HubToPluginMessage::Lifecycle {
                state: LifecycleState::Blur,
            });
        }
    }
    *has_plugin_frame = false;
    plugin_shm.close();
    poller.set_disable_hold_exit(false);
    poller.reset_hold();
    *state = PhoneState::HubHome;
    *view = HubView::Desktop;
}

#[allow(clippy::too_many_arguments)]
fn launch_plugin(
    entry: &ResolvedPlugin,
    server_port: u16,
    state: &mut PhoneState,
    active_plugin_id: &mut Option<String>,
    plugin_shm: &mut PluginShmReader,
    has_plugin_frame: &mut bool,
    plugins: &HashMap<String, LivePlugin>,
    spawned: &mut PluginProcessManager,
    poller: &mut InputPoller,
) {
    let target_shm = plugins
        .get(&entry.id)
        .and_then(|p| p.meta.shm_name.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| entry.shm_name.clone());

    *active_plugin_id = Some(entry.id.clone());
    *state = PhoneState::AppActive;
    *has_plugin_frame = false;
    poller.set_disable_hold_exit(entry.capabilities.disable_hold_exit);
    poller.reset_hold();
    plugin_shm.set_target(&target_shm);

    if let Some(p) = plugins.get(&entry.id) {
        let _ = p.tx.send(HubToPluginMessage::Lifecycle {
            state: LifecycleState::Focus,
        });
        return;
    }

    if !entry.launch_cmd.trim().is_empty() && !spawned.contains_key(&entry.id) {
        spawn_plugin_process(entry, server_port, &target_shm, spawned);
    }
}

fn spawn_plugin_process(
    entry: &ResolvedPlugin,
    server_port: u16,
    target_shm: &str,
    spawned: &mut PluginProcessManager,
) {
    let raw_cmd = entry.launch_cmd.trim();
    if raw_cmd.is_empty() {
        return;
    }
    let ws_url = format!("ws://127.0.0.1:{}/ws", server_port);

    let mut cmd = if !entry.launch_args.is_empty() || Path::new(raw_cmd).is_file() {
        let mut c = Command::new(raw_cmd);
        c.args(&entry.launch_args);
        c
    } else {
        let mut c = Command::new("cmd.exe");
        c.args(["/C", raw_cmd]);
        c
    };

    if !entry.launch_cwd.trim().is_empty() && Path::new(entry.launch_cwd.trim()).is_dir() {
        cmd.current_dir(entry.launch_cwd.trim());
    }

    cmd.env("LARP_PHONE_HUB_WS", ws_url)
        .env("LARP_PHONE_APP_ID", &entry.id)
        .env("LARP_PHONE_APP_SHM", target_shm)
        .env("LARP_PHONE_WIDTH", DEFAULT_WIDTH.to_string())
        .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string());
    inject_plugin_runtime_env(&mut cmd, entry);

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
        tracing::warn!("failed to spawn launch_cmd for plugin {}: {}", entry.id, raw_cmd);
    }
}

/// Spawns a plugin in visible desktop login mode (`entry.login_args`), without CREATE_NO_WINDOW.
fn spawn_plugin_login_window(entry: &ResolvedPlugin, spawned: &PluginProcessManager) {
    let raw_cmd = entry.launch_cmd.trim();
    if raw_cmd.is_empty() || entry.launch_login_args.is_empty() {
        tracing::warn!("plugin {} has no login_args configured", entry.id);
        return;
    }
    let mut cmd = Command::new(raw_cmd);
    cmd.args(&entry.launch_login_args);
    if !entry.launch_cwd.trim().is_empty() && Path::new(entry.launch_cwd.trim()).is_dir() {
        cmd.current_dir(entry.launch_cwd.trim());
    }
    cmd.env("LARP_PHONE_APP_ID", &entry.id)
        .env("LARP_PHONE_WIDTH", DEFAULT_WIDTH.to_string())
        .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string());
    inject_plugin_runtime_env(&mut cmd, entry);
    match cmd.spawn() {
        Ok(child) => {
            spawned.track_auxiliary(&child);
            tracing::info!("opened external login window for {}", entry.id);
        }
        Err(err) => {
            tracing::warn!("failed to spawn login window for {}: {}", entry.id, err);
        }
    }
}

/// Injects self-contained per-plugin data/WebView2 paths inside `plugins/<id>/data`
/// so plugins never write state into Windows `%APPDATA%` / `%LOCALAPPDATA%`.
fn inject_plugin_runtime_env(cmd: &mut Command, entry: &ResolvedPlugin) {
    let plugin_root = entry
        .plugin_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let cwd = entry.launch_cwd.trim();
            if cwd.is_empty() { None } else { Some(cwd) }
        });
    if let Some(root) = plugin_root {
        let data_dir = Path::new(root).join("data");
        let webview_dir = data_dir.join("webview2");
        let _ = std::fs::create_dir_all(&data_dir);
        cmd.env("LARP_PHONE_PLUGIN_DIR", root)
            .env("LARP_PHONE_DATA_DIR", &data_dir)
            .env("WEBVIEW2_USER_DATA_FOLDER", &webview_dir);
    }
    if let Some(ref prof_path) = entry.profile_path {
        cmd.env("LARP_PHONE_PROFILE_PATH", prof_path);
    }
    if let Some(sink_path) = resolve_adjacent_shm_sink() {
        cmd.env("LARP_PHONE_SHM_SINK", sink_path);
    }
}

fn resolve_adjacent_shm_sink() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let candidate = dir.join("phone-shm-sink.exe");
    if candidate.is_file() {
        return Some(candidate.to_string_lossy().to_string());
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn handle_desktop_key(
    key: LogicalKey,
    cfg: &HubConfig,
    resolved: &[ResolvedPlugin],
    tiles: &[HomeAppTile],
    focus: &mut usize,
    state: &mut PhoneState,
    view: &mut HubView,
    active_plugin_id: &mut Option<String>,
    grace_until: &mut Option<Instant>,
    plugin_shm: &mut PluginShmReader,
    has_plugin_frame: &mut bool,
    plugins: &HashMap<String, LivePlugin>,
    spawned: &mut PluginProcessManager,
    music: &MusicEngine,
    poller: &mut InputPoller,
    writer: &mut ShmWriter,
    now_ms: u64,
) -> Option<String> {
    let n = tiles.len();
    match key {
        LogicalKey::Left | LogicalKey::Right | LogicalKey::Up | LogicalKey::Down => {
            *focus = step_home_focus(*focus, n, key);
        }
        LogicalKey::Confirm => {
            if let Some(tile) = tiles.get(*focus) {
                if tile.is_music {
                    *view = HubView::Music;
                } else if let Some(entry) = resolved.iter().find(|p| p.id == tile.id && p.enabled) {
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
                    return Some(entry.id.clone());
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
                resolved,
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
        LogicalKey::Lb | LogicalKey::Rb => {}
    }
    None
}

fn set_prefer_hub_on_open(shared: &HubShared, slot: &mut bool, val: bool) {
    if *slot == val {
        return;
    }
    *slot = val;
    let mut cfg = shared.config.lock().unwrap_or_else(|e| e.into_inner());
    if cfg.prefer_hub_on_open != val {
        cfg.prefer_hub_on_open = val;
        let _ = cfg.save(&shared.config_path);
    }
}

fn handle_music_key(key: LogicalKey, view: &mut HubView, music: &MusicEngine) {
    match key {
        LogicalKey::Up => music.move_focus(-1),
        LogicalKey::Down => music.move_focus(1),
        LogicalKey::Left | LogicalKey::Lb => music.prev(),
        LogicalKey::Right | LogicalKey::Rb => music.next(),
        LogicalKey::Confirm => music.play_focused(),
        LogicalKey::Back => *view = HubView::Desktop,
        LogicalKey::Fn1 => music.cycle_mode(),
        LogicalKey::Fn2 => music.step_volume(),
    }
}

fn build_home_tiles(resolved: &[ResolvedPlugin]) -> Vec<HomeAppTile> {
    let mut tiles = vec![HomeAppTile {
        id: "music".into(),
        name: "音乐".into(),
        subtitle: "本地后台播放".into(),
        accent: [30, 215, 96],
        icon_path: String::new(),
        connected: true,
        is_music: true,
        badge_count: 0,
    }];
    for p in resolved {
        if !p.enabled {
            continue;
        }
        tiles.push(HomeAppTile {
            id: p.id.clone(),
            name: p.name.clone(),
            subtitle: p.subtitle.clone(),
            accent: parse_hex_color(&p.accent, [59, 130, 246]),
            icon_path: p.icon_path.clone(),
            connected: p.connected,
            is_music: false,
            badge_count: p.badge_count,
        });
    }
    tiles
}

fn step_home_focus(focus: usize, n: usize, key: LogicalKey) -> usize {
    if n == 0 {
        return 0;
    }
    match key {
        LogicalKey::Left => (focus + n - 1) % n,
        LogicalKey::Right => (focus + 1) % n,
        LogicalKey::Up => {
            if n > HOME_GRID_COLS {
                (focus + n - HOME_GRID_COLS) % n
            } else {
                (focus + n - 1) % n
            }
        }
        LogicalKey::Down => {
            if n > HOME_GRID_COLS {
                (focus + HOME_GRID_COLS) % n
            } else {
                (focus + 1) % n
            }
        }
        _ => focus,
    }
}

fn current_clock_hhmm() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_grid_navigation_uses_three_columns() {
        assert_eq!(HOME_GRID_COLS, 3);
        // 6 tiles => 2 rows x 3 cols: [0,1,2] / [3,4,5]
        assert_eq!(step_home_focus(0, 6, LogicalKey::Right), 1);
        assert_eq!(step_home_focus(0, 6, LogicalKey::Down), 3);
        assert_eq!(step_home_focus(1, 6, LogicalKey::Down), 4);
        assert_eq!(step_home_focus(2, 6, LogicalKey::Down), 5);
        assert_eq!(step_home_focus(4, 6, LogicalKey::Up), 1);
        assert_eq!(step_home_focus(0, 6, LogicalKey::Up), 3);
        assert_eq!(step_home_focus(0, 6, LogicalKey::Left), 5);
        // Single-row fallback when tiles <= 3
        assert_eq!(step_home_focus(0, 3, LogicalKey::Down), 1);
        assert_eq!(step_home_focus(0, 3, LogicalKey::Up), 2);
    }

    #[cfg(windows)]
    #[test]
    fn job_group_terminates_child_and_descendant_tree() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let job = PluginJobGroup::new().expect("should create Windows Job Object");
        // Spawn a cmd.exe that launches a descendant ping.exe process.
        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn cmd.exe");
        assert!(job.assign_child(&child), "child should assign into Job Object");

        // Let cmd.exe spawn its descendant ping.exe.
        std::thread::sleep(Duration::from_millis(250));
        assert!(child.try_wait().unwrap().is_none(), "child should still be running before job close");

        // Dropping the Job Object (KILL_ON_JOB_CLOSE) must immediately terminate both cmd.exe and ping.exe.
        drop(job);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut exited = false;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(exited, "child process tree must terminate when Job Object closes");
    }
}
