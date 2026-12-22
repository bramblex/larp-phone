use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use larp_phone_protocol::shm::StatusReader;
use larp_phone_protocol::{
    AppCapabilities, AppProfile, AppRuntime, AppToPhoneMessage, AudioFocusAction,
    DEFAULT_CTRL_PIPE, DEFAULT_HEIGHT, DEFAULT_STATUS_SHM, DEFAULT_WIDTH, FLAG_HIJACK_INPUT,
    FLAG_HUB_READY, LifecycleState, LogicalKey, PHONE_PROTOCOL_VERSION, PhoneToAppMessage,
};
use larp_webview::OsWebViewHandle;
use serde::Serialize;
use tokio::sync::mpsc::UnboundedSender;

use crate::apps::{
    EphemeralAppMeta, compute_workspace_fingerprint, list_profile_sets, resolve_all_apps,
    save_app_profile, validate_profile_set,
};
use crate::config::{PhoneConfig, ResolvedApp};
use crate::frame_pipe::FramePipeCoordinator;
use crate::input::{InputAction, InputMode, InputPoller, KeyPhase};
use crate::music::{MusicEngine, MusicSnapshot};

pub const HOME_GRID_COLS: usize = 3;
pub const HOME_GRID_ROWS: usize = 4;
pub const HOME_PAGE_SIZE: usize = HOME_GRID_COLS * HOME_GRID_ROWS;
const PHONE_CLOSE_TIMEOUT: Duration = Duration::from_millis(800);
const EXIT_GRACE_DURATION: Duration = Duration::from_millis(220);
const WORKSPACE_SCAN_INTERVAL: Duration = Duration::from_millis(1500);
const SHUTDOWN_GRACE_TIMEOUT: Duration = Duration::from_millis(800);

struct AppJobGroup {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for AppJobGroup {}

impl AppJobGroup {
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
            unsafe { AssignProcessToJobObject(self.handle, proc_handle) != 0 }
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

impl Drop for AppJobGroup {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            if !self.handle.is_null() {
                unsafe { CloseHandle(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

struct AppProcessManager {
    children: HashMap<String, (Child, bool)>,
    job: Option<AppJobGroup>,
}

impl AppProcessManager {
    fn new() -> Self {
        Self {
            children: HashMap::new(),
            job: AppJobGroup::new(),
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
        if let Some(job) = self.job.as_ref() {
            job.terminate_all();
        }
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
    PhoneHome,
    AppActive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeView {
    Desktop,
    Music,
}

#[derive(Clone, Debug, Serialize)]
pub struct PhoneStatusSnapshot {
    pub state: PhoneState,
    pub view: HomeView,
    pub active_app_id: Option<String>,
    pub active_profile: String,
    pub profile_sets: Vec<String>,
    pub server_port: u16,
    pub ctrl_pipe: String,
    pub frame_pipe: String,
    pub connected_apps: Vec<String>,
    pub music: MusicSnapshot,
}

pub enum PhoneCommand {
    AppConnected {
        app_id: String,
        conn_id: u64,
        name: Option<String>,
        subtitle: Option<String>,
        accent: Option<String>,
        capabilities: AppCapabilities,
        tx: UnboundedSender<PhoneToAppMessage>,
    },
    AppMessage {
        app_id: String,
        msg: AppToPhoneMessage,
    },
    AppDisconnected {
        app_id: String,
        conn_id: u64,
    },
    UpdateConfig(PhoneConfig),
    UpdateAppProfile {
        app_id: String,
        profile: AppProfile,
    },
    SwitchProfileSet(String),
    RescanApps,
    AppsReordered,
    WebForceEnterPhone,
    WebForceExitToNative,
    WebForceExitApp,
    WebLaunchApp(String),
    WebOpenLogin(String),
    Shutdown,
}

struct LiveApp {
    conn_id: u64,
    tx: UnboundedSender<PhoneToAppMessage>,
    meta: EphemeralAppMeta,
}

pub struct PhoneShared {
    pub config_path: PathBuf,
    pub config: Mutex<PhoneConfig>,
    pub resolved_apps: Mutex<Vec<ResolvedApp>>,
    pub status: Mutex<PhoneStatusSnapshot>,
    pub music: MusicEngine,
    pub cmd_tx: UnboundedSender<PhoneCommand>,
}

impl PhoneShared {
    pub fn snapshot_config(&self) -> PhoneConfig {
        self.config.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn snapshot_resolved_apps(&self) -> Vec<ResolvedApp> {
        self.resolved_apps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn snapshot_status(&self) -> PhoneStatusSnapshot {
        let mut snap = self.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
        snap.music = self.music.snapshot();
        snap
    }
}

pub struct PhoneRuntimeOptions {
    pub status_shm: String,
    pub ctrl_pipe: String,
    pub always_open: bool,
    pub watch_pid: Option<u32>,
}

impl Default for PhoneRuntimeOptions {
    fn default() -> Self {
        Self {
            status_shm: DEFAULT_STATUS_SHM.into(),
            ctrl_pipe: DEFAULT_CTRL_PIPE.into(),
            always_open: false,
            watch_pid: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct OsTileDto {
    id: String,
    name: String,
    subtitle: String,
    accent: String,
    runtime: AppRuntime,
    has_icon: bool,
    connected: bool,
    is_music: bool,
    badge_count: u32,
}

pub fn run_phone_loop(
    shared: Arc<PhoneShared>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<PhoneCommand>,
    os_webview: Arc<OsWebViewHandle>,
    frame_coord: Arc<FramePipeCoordinator>,
    opts: PhoneRuntimeOptions,
) {
    let width = DEFAULT_WIDTH as usize;
    let height = DEFAULT_HEIGHT as usize;
    let frame_bytes = width * height * 4;

    let mut status_reader = StatusReader::new(opts.status_shm.clone());
    let mut poller = InputPoller::new(opts.always_open, opts.watch_pid);

    let mut state = if opts.always_open {
        PhoneState::PhoneHome
    } else {
        PhoneState::Closed
    };
    let mut prefer_phone_on_open = shared.snapshot_config().prefer_phone_on_open;
    let mut view = HomeView::Desktop;
    let mut home_focus: usize = 0;
    let mut active_app_id: Option<String> = None;
    let mut grace_until: Option<Instant> = None;

    let mut last_rt_seq: Option<u64> = None;
    let mut last_rt_change = Instant::now();
    let mut last_status_reopen = Instant::now();

    let mut live_apps: HashMap<String, LiveApp> = HashMap::new();
    let mut spawned = AppProcessManager::new();
    let mut unread_badges: HashMap<String, u32> = HashMap::new();
    let mut last_pushed_settings: HashMap<String, (String, serde_json::Value)> = HashMap::new();
    let mut toast: Option<(String, Instant)> = None;

    let mut frame_buf = vec![0u8; frame_bytes];
    let mut overlay_frame_buf = vec![0u8; frame_bytes];
    let mut last_os_frame_seq = 0u64;
    let mut last_ui_json = String::new();
    let mut last_ui_push = Instant::now() - Duration::from_secs(1);
    let mut last_heartbeat = Instant::now() - Duration::from_secs(1);
    let mut last_status_sync = Instant::now() - Duration::from_secs(1);
    let mut last_workspace_scan = Instant::now() - Duration::from_secs(5);

    let show_toast = |toast_slot: &mut Option<(String, Instant)>, text: String, ms: u64| {
        *toast_slot = Some((text, Instant::now() + Duration::from_millis(ms.max(400))));
    };

    let mut resolved_cache = refresh_resolved_and_sync(
        &shared,
        &live_apps,
        &unread_badges,
        &mut spawned,
        &mut last_pushed_settings,
        &opts.ctrl_pipe,
        frame_coord.pipe_name(),
        true,
    );
    let mut last_workspace_fp = {
        let cfg = shared.snapshot_config();
        compute_workspace_fingerprint(
            &cfg.resolve_apps_dir(&shared.config_path),
            &cfg.resolve_profiles_dir(&shared.config_path),
            &cfg.effective_active_profile(),
        )
    };

    'main_loop: loop {
        let now = Instant::now();

        if let Some((_, until)) = &toast {
            if now >= *until {
                toast = None;
            }
        }

        // 0. Periodic dynamic workspace scan (`apps/` & `profiles/`)
        if now.saturating_duration_since(last_workspace_scan) >= WORKSPACE_SCAN_INTERVAL {
            last_workspace_scan = now;
            let cfg = shared.snapshot_config();
            let fp = compute_workspace_fingerprint(
                &cfg.resolve_apps_dir(&shared.config_path),
                &cfg.resolve_profiles_dir(&shared.config_path),
                &cfg.effective_active_profile(),
            );
            if fp != last_workspace_fp {
                last_workspace_fp = fp;
                resolved_cache = refresh_resolved_and_sync(
                    &shared,
                    &live_apps,
                    &unread_badges,
                    &mut spawned,
                    &mut last_pushed_settings,
                    &opts.ctrl_pipe,
                    frame_coord.pipe_name(),
                    true,
                );
                sync_active_input_caps(&active_app_id, &resolved_cache, &mut poller);
            }
        }

        // 1. Drain async commands from CtrlPipeServer & internal HTTP server
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                PhoneCommand::Shutdown => {
                    for (_, a) in live_apps.iter() {
                        let _ = a.tx.send(PhoneToAppMessage::Lifecycle {
                            state: LifecycleState::Terminate,
                        });
                    }
                    break 'main_loop;
                }
                PhoneCommand::UpdateConfig(mut new_cfg) => {
                    if new_cfg.active_profile.trim().is_empty() {
                        new_cfg.active_profile = "default".into();
                    }
                    prefer_phone_on_open = new_cfg.prefer_phone_on_open;
                    shared.music.reload_config(&new_cfg.music);
                    let _ = new_cfg.save(&shared.config_path);
                    *shared.config.lock().unwrap_or_else(|e| e.into_inner()) = new_cfg;
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &live_apps,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        &opts.ctrl_pipe,
                        frame_coord.pipe_name(),
                        true,
                    );
                    sync_active_input_caps(&active_app_id, &resolved_cache, &mut poller);
                    show_toast(&mut toast, "配置已保存并热加载".into(), 1400);
                }
                PhoneCommand::UpdateAppProfile { app_id, profile } => {
                    let cfg = shared.snapshot_config();
                    let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
                    let active_set = cfg.effective_active_profile();
                    if save_app_profile(&profiles_dir, &active_set, &app_id, &profile).is_ok() {
                        resolved_cache = refresh_resolved_and_sync(
                            &shared,
                            &live_apps,
                            &unread_badges,
                            &mut spawned,
                            &mut last_pushed_settings,
                            &opts.ctrl_pipe,
                            frame_coord.pipe_name(),
                            true,
                        );
                        sync_active_input_caps(&active_app_id, &resolved_cache, &mut poller);
                        show_toast(&mut toast, format!("应用 {} 设置已热更新", app_id), 1400);
                    }
                }
                PhoneCommand::SwitchProfileSet(new_set) => {
                    if let Ok(clean_set) = validate_profile_set(&new_set) {
                        let mut cfg = shared.snapshot_config();
                        let profiles_dir = cfg.resolve_profiles_dir(&shared.config_path);
                        let _ = std::fs::create_dir_all(profiles_dir.join(&clean_set));
                        cfg.active_profile = clean_set.clone();
                        let _ = cfg.save(&shared.config_path);
                        *shared.config.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
                        resolved_cache = refresh_resolved_and_sync(
                            &shared,
                            &live_apps,
                            &unread_badges,
                            &mut spawned,
                            &mut last_pushed_settings,
                            &opts.ctrl_pipe,
                            frame_coord.pipe_name(),
                            true,
                        );
                        sync_active_input_caps(&active_app_id, &resolved_cache, &mut poller);
                        show_toast(&mut toast, format!("已切换场景 Profile: {}", clean_set), 1500);
                    }
                }
                PhoneCommand::RescanApps => {
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &live_apps,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        &opts.ctrl_pipe,
                        frame_coord.pipe_name(),
                        true,
                    );
                    let cfg = shared.snapshot_config();
                    last_workspace_fp = compute_workspace_fingerprint(
                        &cfg.resolve_apps_dir(&shared.config_path),
                        &cfg.resolve_profiles_dir(&shared.config_path),
                        &cfg.effective_active_profile(),
                    );
                    sync_active_input_caps(&active_app_id, &resolved_cache, &mut poller);
                    show_toast(&mut toast, format!("已刷新应用列表 ({} 个)", resolved_cache.len()), 1300);
                }
                PhoneCommand::AppsReordered => {
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &live_apps,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        &opts.ctrl_pipe,
                        frame_coord.pipe_name(),
                        false,
                    );
                    let cfg = shared.snapshot_config();
                    last_workspace_fp = compute_workspace_fingerprint(
                        &cfg.resolve_apps_dir(&shared.config_path),
                        &cfg.resolve_profiles_dir(&shared.config_path),
                        &cfg.effective_active_profile(),
                    );
                    show_toast(&mut toast, "桌面应用排序已更新".into(), 1300);
                }
                PhoneCommand::AppConnected {
                    app_id,
                    conn_id,
                    name,
                    subtitle,
                    accent,
                    capabilities,
                    tx,
                } => {
                    live_apps.insert(
                        app_id.clone(),
                        LiveApp {
                            conn_id,
                            tx: tx.clone(),
                            meta: EphemeralAppMeta {
                                display_name: name,
                                subtitle,
                                accent,
                                capabilities,
                            },
                        },
                    );
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &live_apps,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        &opts.ctrl_pipe,
                        frame_coord.pipe_name(),
                        false,
                    );
                    let cfg = shared.snapshot_config();
                    let active_set = cfg.effective_active_profile();
                    let effective_settings = resolved_cache
                        .iter()
                        .find(|a| a.id == app_id)
                        .map(|a| a.effective_settings.clone())
                        .unwrap_or_else(|| serde_json::json!({}));
                    last_pushed_settings.insert(app_id.clone(), (active_set.clone(), effective_settings.clone()));

                    let is_active = active_app_id.as_deref() == Some(app_id.as_str())
                        && state == PhoneState::AppActive;
                    let _ = tx.send(PhoneToAppMessage::Welcome {
                        protocol_version: PHONE_PROTOCOL_VERSION,
                        app_id: app_id.clone(),
                        active: is_active,
                        profile_set: Some(active_set),
                        profile: Some(effective_settings),
                    });
                    if is_active {
                        sync_active_input_caps(&active_app_id, &resolved_cache, &mut poller);
                        let _ = tx.send(PhoneToAppMessage::Lifecycle {
                            state: LifecycleState::Focus,
                        });
                    }
                    tracing::info!("app connected: {}", app_id);
                }
                PhoneCommand::AppMessage { app_id, msg } => match msg {
                    AppToPhoneMessage::Exit { reason } => {
                        tracing::info!("app {} requested exit: {:?}", app_id, reason);
                        let keep_bg_audio = app_has_background_audio(&app_id, &live_apps, &resolved_cache);
                        if !keep_bg_audio {
                            shared.music.release_audio_focus(&app_id);
                        }
                        if active_app_id.as_deref() == Some(app_id.as_str()) {
                            if let Some(a) = live_apps.get(&app_id) {
                                let _ = a.tx.send(PhoneToAppMessage::Lifecycle {
                                    state: LifecycleState::Blur,
                                });
                            }
                            active_app_id = None;
                            frame_coord.set_active_app(None);
                            poller.set_disable_hold_exit(false);
                            poller.reset_hold();
                            if state == PhoneState::AppActive {
                                state = PhoneState::PhoneHome;
                                view = HomeView::Desktop;
                            }
                        }
                    }
                    AppToPhoneMessage::AudioFocus { action } => match action {
                        AudioFocusAction::Acquire => shared.music.acquire_audio_focus(&app_id),
                        AudioFocusAction::Release => shared.music.release_audio_focus(&app_id),
                    },
                    AppToPhoneMessage::Toast { text, duration_ms } => {
                        show_toast(&mut toast, text, duration_ms.unwrap_or(1400));
                    }
                    AppToPhoneMessage::Notification {
                        title,
                        body,
                        badge_count,
                        duration_ms,
                        ..
                    } => {
                        let is_fg = active_app_id.as_deref() == Some(app_id.as_str())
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
                            &live_apps,
                            &unread_badges,
                            &mut spawned,
                            &mut last_pushed_settings,
                            &opts.ctrl_pipe,
                            frame_coord.pipe_name(),
                            false,
                        );
                    }
                    AppToPhoneMessage::Hello { .. } | AppToPhoneMessage::Pong { .. } => {}
                },
                PhoneCommand::AppDisconnected { app_id, conn_id } => {
                    if live_apps.get(&app_id).is_some_and(|a| a.conn_id != conn_id) {
                        continue;
                    }
                    live_apps.remove(&app_id);
                    last_pushed_settings.remove(&app_id);
                    shared.music.release_audio_focus(&app_id);
                    resolved_cache = refresh_resolved_and_sync(
                        &shared,
                        &live_apps,
                        &unread_badges,
                        &mut spawned,
                        &mut last_pushed_settings,
                        &opts.ctrl_pipe,
                        frame_coord.pipe_name(),
                        false,
                    );
                    if active_app_id.as_deref() == Some(app_id.as_str()) && state == PhoneState::AppActive {
                        active_app_id = None;
                        frame_coord.set_active_app(None);
                        poller.set_disable_hold_exit(false);
                        poller.reset_hold();
                        state = PhoneState::PhoneHome;
                        view = HomeView::Desktop;
                        show_toast(&mut toast, format!("应用 {} 已断开，已返回桌面", app_id), 1800);
                    }
                }
                PhoneCommand::WebForceEnterPhone => {
                    set_prefer_phone_on_open(&shared, &mut prefer_phone_on_open, true);
                    if state != PhoneState::PhoneHome && state != PhoneState::AppActive {
                        state = PhoneState::PhoneHome;
                        view = HomeView::Desktop;
                        grace_until = None;
                    }
                }
                PhoneCommand::WebForceExitToNative => {
                    set_prefer_phone_on_open(&shared, &mut prefer_phone_on_open, false);
                    exit_to_native(
                        &mut state,
                        &mut active_app_id,
                        &mut grace_until,
                        &frame_coord,
                        &live_apps,
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
                        false,
                    );
                }
                PhoneCommand::WebForceExitApp => {
                    exit_active_app_to_home(
                        &mut state,
                        &mut view,
                        &mut active_app_id,
                        &frame_coord,
                        &live_apps,
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
                    );
                }
                PhoneCommand::WebLaunchApp(app_id) => {
                    if app_id == "music" {
                        state = PhoneState::PhoneHome;
                        view = HomeView::Music;
                    } else if let Some(entry) = resolved_cache
                        .iter()
                        .find(|a| a.id == app_id && a.enabled)
                        .cloned()
                    {
                        unread_badges.remove(&entry.id);
                        launch_app(
                            &entry,
                            &opts.ctrl_pipe,
                            &mut state,
                            &mut active_app_id,
                            &frame_coord,
                            &live_apps,
                            &mut spawned,
                            &mut poller,
                        );
                        resolved_cache = refresh_resolved_and_sync(
                            &shared,
                            &live_apps,
                            &unread_badges,
                            &mut spawned,
                            &mut last_pushed_settings,
                            &opts.ctrl_pipe,
                            frame_coord.pipe_name(),
                            false,
                        );
                    }
                }
                PhoneCommand::WebOpenLogin(app_id) => {
                    if let Some(entry) = resolved_cache.iter().find(|a| a.id == app_id).cloned() {
                        spawn_app_login_window(&entry, &opts.ctrl_pipe, &spawned);
                        show_toast(&mut toast, format!("已打开 {} 登录/设置窗口", entry.name), 1600);
                    }
                }
            }
        }

        // 2. Check spawned app process health
        for id in spawned.poll_dead() {
            if active_app_id.as_deref() == Some(id.as_str()) && !live_apps.contains_key(&id) {
                shared.music.release_audio_focus(&id);
                active_app_id = None;
                frame_coord.set_active_app(None);
                poller.set_disable_hold_exit(false);
                poller.reset_hold();
                if state == PhoneState::AppActive {
                    state = PhoneState::PhoneHome;
                    view = HomeView::Desktop;
                    show_toast(&mut toast, format!("应用 {} 已退出", id), 1600);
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
                            if prefer_phone_on_open {
                                state = PhoneState::PhoneHome;
                                view = HomeView::Desktop;
                            } else {
                                state = PhoneState::Native;
                            }
                        }
                    } else if state != PhoneState::Closed
                        && now.saturating_duration_since(last_rt_change) >= PHONE_CLOSE_TIMEOUT
                    {
                        handle_phone_closed(
                            &mut state,
                            &mut active_app_id,
                            &mut grace_until,
                            &frame_coord,
                            &live_apps,
                            &resolved_cache,
                            &shared.music,
                            &mut poller,
                        );
                    }
                }
                _ => {
                    if state != PhoneState::Closed {
                        handle_phone_closed(
                            &mut state,
                            &mut active_app_id,
                            &mut grace_until,
                            &frame_coord,
                            &live_apps,
                            &resolved_cache,
                            &shared.music,
                            &mut poller,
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

        // 4. Poll hardware input (pure XInput + 11 keyboard keys)
        let input_mode = match state {
            PhoneState::Closed => InputMode::Closed,
            PhoneState::Native => InputMode::Native,
            PhoneState::PhoneHome => InputMode::HubHome,
            PhoneState::AppActive => InputMode::AppActive,
        };
        for action in poller.poll(input_mode, now) {
            match action {
                InputAction::EnterHub => {
                    set_prefer_phone_on_open(&shared, &mut prefer_phone_on_open, true);
                    if state == PhoneState::Native {
                        state = PhoneState::PhoneHome;
                        view = HomeView::Desktop;
                        grace_until = None;
                    }
                }
                InputAction::ExitToNative => {
                    set_prefer_phone_on_open(&shared, &mut prefer_phone_on_open, false);
                    exit_to_native(
                        &mut state,
                        &mut active_app_id,
                        &mut grace_until,
                        &frame_coord,
                        &live_apps,
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
                        true,
                    );
                    frame_coord.publish_idle(FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                }
                InputAction::ForceExitApp => {
                    exit_active_app_to_home(
                        &mut state,
                        &mut view,
                        &mut active_app_id,
                        &frame_coord,
                        &live_apps,
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
                    );
                    show_toast(&mut toast, "已强制返回 LarpPhone 桌面".into(), 1500);
                }
                InputAction::Key { key, phase } => match state {
                    PhoneState::AppActive => {
                        if let Some(ref app_id) = active_app_id {
                            if let Some(a) = live_apps.get(app_id) {
                                let wants_release = app_wants_key_release(app_id, &live_apps, &resolved_cache);
                                if phase != KeyPhase::Release || wants_release {
                                    let _ = a.tx.send(PhoneToAppMessage::Input {
                                        key,
                                        phase: phase.as_str().into(),
                                        repeat: phase == KeyPhase::Repeat,
                                    });
                                }
                            }
                        }
                    }
                    PhoneState::PhoneHome => {
                        if phase == KeyPhase::Release {
                            continue;
                        }
                        let tiles = build_home_tiles(&resolved_cache);
                        match view {
                            HomeView::Desktop => {
                                let launched_id = handle_desktop_key(
                                    key,
                                    &opts.ctrl_pipe,
                                    &resolved_cache,
                                    &tiles,
                                    &mut home_focus,
                                    &mut state,
                                    &mut view,
                                    &mut active_app_id,
                                    &mut grace_until,
                                    &frame_coord,
                                    &live_apps,
                                    &mut spawned,
                                    &shared.music,
                                    &mut poller,
                                );
                                if let Some(lid) = launched_id {
                                    if unread_badges.remove(&lid).is_some() {
                                        resolved_cache = refresh_resolved_and_sync(
                                            &shared,
                                            &live_apps,
                                            &unread_badges,
                                            &mut spawned,
                                            &mut last_pushed_settings,
                                            &opts.ctrl_pipe,
                                            frame_coord.pipe_name(),
                                            false,
                                        );
                                    }
                                }
                            }
                            HomeView::Music => {
                                handle_music_key(key, &mut view, &shared.music);
                            }
                        }
                    }
                    _ => {}
                },
            }
        }

        // 5. Render & publish via built-in WebView2 OS UI or active App FramePipeServer
        let hold_prog = if state == PhoneState::AppActive {
            poller.hold_back_progress(now)
        } else {
            None
        };
        let toast_text = toast.as_ref().map(|(t, _)| t.clone());
        let hold_uses_r3 = poller.hold_exit_uses_r3();

        match state {
            PhoneState::Closed | PhoneState::Native => {
                os_webview.set_capture_active(false);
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
                    frame_coord.publish_idle(flags);
                    last_heartbeat = now;
                }
            }
            PhoneState::PhoneHome => {
                os_webview.set_capture_active(true);
                if now.saturating_duration_since(last_ui_push) >= Duration::from_millis(50) {
                    let tiles = build_home_tiles(&resolved_cache);
                    if !tiles.is_empty() && home_focus >= tiles.len() {
                        home_focus = tiles.len() - 1;
                    }
                    let total_pages = tiles.len().div_ceil(HOME_PAGE_SIZE).max(1);
                    let page = home_focus / HOME_PAGE_SIZE;
                    let cfg = shared.snapshot_config();
                    let ui_payload = serde_json::json!({
                        "screen": match view {
                            HomeView::Desktop => "desktop",
                            HomeView::Music => "music",
                        },
                        "clock": current_clock_hhmm(),
                        "active_profile": cfg.effective_active_profile(),
                        "tiles": tiles,
                        "focus": home_focus,
                        "page": page,
                        "total_pages": total_pages,
                        "page_size": HOME_PAGE_SIZE,
                        "music": shared.music.snapshot(),
                        "toast": toast_text,
                        "hold_progress": serde_json::Value::Null,
                        "hold_exit_uses_r3": hold_uses_r3,
                    })
                    .to_string();
                    if ui_payload != last_ui_json {
                        os_webview.push_state_json(ui_payload.clone());
                        last_ui_json = ui_payload;
                    }
                    last_ui_push = now;
                }

                if os_webview.copy_latest_frame(&mut frame_buf, &mut last_os_frame_seq) {
                    frame_coord.publish_os_bgra(&frame_buf, FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                    last_heartbeat = now;
                } else if now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(50) {
                    frame_coord.refresh_os_heartbeat(FLAG_HUB_READY | FLAG_HIJACK_INPUT, last_os_frame_seq > 0);
                    last_heartbeat = now;
                }
            }
            PhoneState::AppActive => {
                let has_app_frame = frame_coord.active_app_has_frame();
                let has_overlay = toast_text.is_some() || hold_prog.is_some();

                if has_app_frame {
                    os_webview.set_capture_active(has_overlay);
                    if has_overlay {
                        if now.saturating_duration_since(last_ui_push) >= Duration::from_millis(40) {
                            let ov_payload = serde_json::json!({
                                "screen": "overlay",
                                "toast": toast_text,
                                "hold_progress": hold_prog,
                                "hold_exit_uses_r3": hold_uses_r3,
                            })
                            .to_string();
                            if ov_payload != last_ui_json {
                                os_webview.push_state_json(ov_payload.clone());
                                last_ui_json = ov_payload;
                            }
                            last_ui_push = now;
                        }
                        if os_webview.copy_latest_frame(&mut overlay_frame_buf, &mut last_os_frame_seq) {
                            frame_coord.set_overlay_frame(Some(&overlay_frame_buf));
                            last_heartbeat = now;
                        }
                    } else {
                        frame_coord.set_overlay_frame(None);
                    }
                    if now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(50) {
                        frame_coord.refresh_heartbeat_lockfree(FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                        last_heartbeat = now;
                    }
                } else {
                    os_webview.set_capture_active(true);
                    if now.saturating_duration_since(last_ui_push) >= Duration::from_millis(80) {
                        let app_id = active_app_id.as_deref().unwrap_or("");
                        let entry = resolved_cache.iter().find(|a| a.id == app_id);
                        let app_name = entry
                            .map(|e| e.name.as_str())
                            .or_else(|| live_apps.get(app_id).and_then(|a| a.meta.display_name.as_deref()))
                            .unwrap_or(app_id);
                        let accent = entry.map(|e| e.accent.as_str()).unwrap_or("#3b82f6");
                        let status_line = if live_apps.contains_key(app_id) {
                            "应用已连接，等待画面推流..."
                        } else {
                            "正在启动应用并建立连接..."
                        };
                        let ld_payload = serde_json::json!({
                            "screen": "loading",
                            "clock": current_clock_hhmm(),
                            "loading_name": app_name,
                            "loading_status": status_line,
                            "loading_accent": accent,
                            "toast": toast_text,
                            "hold_progress": hold_prog,
                            "hold_exit_uses_r3": hold_uses_r3,
                        })
                        .to_string();
                        if ld_payload != last_ui_json {
                            os_webview.push_state_json(ld_payload.clone());
                            last_ui_json = ld_payload;
                        }
                        last_ui_push = now;
                    }
                    if os_webview.copy_latest_frame(&mut frame_buf, &mut last_os_frame_seq) {
                        frame_coord.publish_os_bgra(&frame_buf, FLAG_HUB_READY | FLAG_HIJACK_INPUT);
                        last_heartbeat = now;
                    } else if now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(50) {
                        frame_coord.refresh_os_heartbeat(FLAG_HUB_READY | FLAG_HIJACK_INPUT, last_os_frame_seq > 0);
                        last_heartbeat = now;
                    }
                }
            }
        }

        // 6. Periodically persist music config & refresh HTTP status snapshot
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
                st.active_app_id = active_app_id.clone();
                st.active_profile = active_profile;
                st.profile_sets = profile_sets;
                st.connected_apps = live_apps.keys().cloned().collect();
                st.connected_apps.sort();
            }
            last_status_sync = now;
        }

        std::thread::sleep(Duration::from_millis(12));
    }

    frame_coord.shutdown();
    os_webview.shutdown();
    spawned.shutdown_all();
    frame_coord.publish_idle(0);
}

#[allow(clippy::too_many_arguments)]
fn refresh_resolved_and_sync(
    shared: &PhoneShared,
    live_apps: &HashMap<String, LiveApp>,
    badges: &HashMap<String, u32>,
    spawned: &mut AppProcessManager,
    last_pushed_settings: &mut HashMap<String, (String, serde_json::Value)>,
    ctrl_pipe: &str,
    frame_pipe: &str,
    allow_autostart: bool,
) -> Vec<ResolvedApp> {
    let cfg = shared.snapshot_config();
    let active_set = cfg.effective_active_profile();
    let live_meta: HashMap<String, EphemeralAppMeta> = live_apps
        .iter()
        .map(|(k, v)| (k.clone(), v.meta.clone()))
        .collect();
    let resolved = resolve_all_apps(&cfg, &shared.config_path, &live_meta, badges);
    *shared.resolved_apps.lock().unwrap_or_else(|e| e.into_inner()) = resolved.clone();

    for ra in &resolved {
        if let Some(la) = live_apps.get(&ra.id) {
            let key = (active_set.clone(), ra.effective_settings.clone());
            if last_pushed_settings.get(&ra.id) != Some(&key) {
                let _ = la.tx.send(PhoneToAppMessage::ConfigUpdate {
                    profile_set: active_set.clone(),
                    settings: ra.effective_settings.clone(),
                });
                last_pushed_settings.insert(ra.id.clone(), key);
            }
        }
        if allow_autostart
            && ra.enabled
            && ra.capabilities.autostart
            && !ra.launch_cmd.trim().is_empty()
            && !live_apps.contains_key(&ra.id)
            && !spawned.contains_key(&ra.id)
        {
            spawn_app_process(ra, ctrl_pipe, frame_pipe, spawned);
        }
    }
    resolved
}

fn sync_active_input_caps(active_app_id: &Option<String>, resolved: &[ResolvedApp], poller: &mut InputPoller) {
    let disable = active_app_id
        .as_deref()
        .and_then(|id| resolved.iter().find(|a| a.id == id))
        .is_some_and(|a| a.capabilities.disable_hold_exit);
    poller.set_disable_hold_exit(disable);
}

fn app_has_background_audio(app_id: &str, live: &HashMap<String, LiveApp>, resolved: &[ResolvedApp]) -> bool {
    live.get(app_id).is_some_and(|a| a.meta.capabilities.background_audio)
        || resolved
            .iter()
            .find(|a| a.id == app_id)
            .is_some_and(|a| a.capabilities.background_audio)
}

fn app_wants_key_release(app_id: &str, live: &HashMap<String, LiveApp>, resolved: &[ResolvedApp]) -> bool {
    live.get(app_id).is_some_and(|a| a.meta.capabilities.wants_key_release())
        || resolved
            .iter()
            .find(|a| a.id == app_id)
            .is_some_and(|a| a.capabilities.wants_key_release())
}

#[allow(clippy::too_many_arguments)]
fn handle_phone_closed(
    state: &mut PhoneState,
    active_app_id: &mut Option<String>,
    grace_until: &mut Option<Instant>,
    frame_coord: &FramePipeCoordinator,
    live_apps: &HashMap<String, LiveApp>,
    resolved: &[ResolvedApp],
    music: &MusicEngine,
    poller: &mut InputPoller,
) {
    if let Some(app_id) = active_app_id.take() {
        if !app_has_background_audio(&app_id, live_apps, resolved) {
            music.release_audio_focus(&app_id);
        }
        if let Some(a) = live_apps.get(&app_id) {
            let _ = a.tx.send(PhoneToAppMessage::Lifecycle {
                state: LifecycleState::Suspend,
            });
        }
    }
    *state = PhoneState::Closed;
    *grace_until = None;
    frame_coord.set_active_app(None);
    poller.set_disable_hold_exit(false);
    poller.reset_hold();
    frame_coord.publish_idle(FLAG_HUB_READY);
}

#[allow(clippy::too_many_arguments)]
fn exit_to_native(
    state: &mut PhoneState,
    active_app_id: &mut Option<String>,
    grace_until: &mut Option<Instant>,
    frame_coord: &FramePipeCoordinator,
    live_apps: &HashMap<String, LiveApp>,
    resolved: &[ResolvedApp],
    music: &MusicEngine,
    poller: &mut InputPoller,
    with_grace: bool,
) {
    if let Some(app_id) = active_app_id.take() {
        if !app_has_background_audio(&app_id, live_apps, resolved) {
            music.release_audio_focus(&app_id);
        }
        if let Some(a) = live_apps.get(&app_id) {
            let _ = a.tx.send(PhoneToAppMessage::Lifecycle {
                state: LifecycleState::Suspend,
            });
        }
    }
    *state = PhoneState::Native;
    frame_coord.set_active_app(None);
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
    view: &mut HomeView,
    active_app_id: &mut Option<String>,
    frame_coord: &FramePipeCoordinator,
    live_apps: &HashMap<String, LiveApp>,
    resolved: &[ResolvedApp],
    music: &MusicEngine,
    poller: &mut InputPoller,
) {
    if let Some(app_id) = active_app_id.take() {
        if !app_has_background_audio(&app_id, live_apps, resolved) {
            music.release_audio_focus(&app_id);
        }
        if let Some(a) = live_apps.get(&app_id) {
            let _ = a.tx.send(PhoneToAppMessage::Lifecycle {
                state: LifecycleState::Blur,
            });
        }
    }
    frame_coord.set_active_app(None);
    poller.set_disable_hold_exit(false);
    poller.reset_hold();
    *state = PhoneState::PhoneHome;
    *view = HomeView::Desktop;
}

#[allow(clippy::too_many_arguments)]
fn launch_app(
    entry: &ResolvedApp,
    ctrl_pipe: &str,
    state: &mut PhoneState,
    active_app_id: &mut Option<String>,
    frame_coord: &FramePipeCoordinator,
    live_apps: &HashMap<String, LiveApp>,
    spawned: &mut AppProcessManager,
    poller: &mut InputPoller,
) {
    *active_app_id = Some(entry.id.clone());
    *state = PhoneState::AppActive;
    frame_coord.set_active_app(Some(entry.id.clone()));
    poller.set_disable_hold_exit(entry.capabilities.disable_hold_exit);
    poller.reset_hold();

    if let Some(a) = live_apps.get(&entry.id) {
        let _ = a.tx.send(PhoneToAppMessage::Lifecycle {
            state: LifecycleState::Focus,
        });
        return;
    }
    if !entry.launch_cmd.trim().is_empty() && !spawned.contains_key(&entry.id) {
        spawn_app_process(entry, ctrl_pipe, frame_coord.pipe_name(), spawned);
    }
}

fn spawn_app_process(
    entry: &ResolvedApp,
    ctrl_pipe: &str,
    frame_pipe: &str,
    spawned: &mut AppProcessManager,
) {
    let raw_cmd = entry.launch_cmd.trim();
    if raw_cmd.is_empty() {
        return;
    }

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

    cmd.env("LARP_PHONE_CTRL_PIPE", ctrl_pipe)
        .env("LARP_PHONE_FRAME_PIPE", frame_pipe)
        .env("LARP_PHONE_APP_ID", &entry.id)
        .env("LARP_PHONE_WIDTH", DEFAULT_WIDTH.to_string())
        .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string());
    inject_app_runtime_env(&mut cmd, entry);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    if let Ok(child) = cmd.spawn() {
        spawned.insert(entry.id.clone(), child);
        tracing::info!("spawned app process for {} (runtime={:?})", entry.id, entry.runtime);
    } else {
        tracing::warn!("failed to spawn app {}: {}", entry.id, raw_cmd);
    }
}

pub fn spawn_app_login_window_standalone(entry: &ResolvedApp, ctrl_pipe: &str) {
    let raw_cmd = entry.launch_cmd.trim();
    if raw_cmd.is_empty() || entry.launch_login_args.is_empty() {
        return;
    }
    let mut cmd = Command::new(raw_cmd);
    cmd.args(&entry.launch_login_args);
    if !entry.launch_cwd.trim().is_empty() && Path::new(entry.launch_cwd.trim()).is_dir() {
        cmd.current_dir(entry.launch_cwd.trim());
    }
    cmd.env("LARP_PHONE_CTRL_PIPE", ctrl_pipe)
        .env("LARP_PHONE_APP_ID", &entry.id)
        .env("LARP_PHONE_WIDTH", DEFAULT_WIDTH.to_string())
        .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string());
    inject_app_runtime_env(&mut cmd, entry);
    let _ = cmd.spawn();
}

fn spawn_app_login_window(entry: &ResolvedApp, ctrl_pipe: &str, spawned: &AppProcessManager) {
    let raw_cmd = entry.launch_cmd.trim();
    if raw_cmd.is_empty() || entry.launch_login_args.is_empty() {
        return;
    }
    let mut cmd = Command::new(raw_cmd);
    cmd.args(&entry.launch_login_args);
    if !entry.launch_cwd.trim().is_empty() && Path::new(entry.launch_cwd.trim()).is_dir() {
        cmd.current_dir(entry.launch_cwd.trim());
    }
    cmd.env("LARP_PHONE_CTRL_PIPE", ctrl_pipe)
        .env("LARP_PHONE_APP_ID", &entry.id)
        .env("LARP_PHONE_WIDTH", DEFAULT_WIDTH.to_string())
        .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string());
    inject_app_runtime_env(&mut cmd, entry);

    if let Ok(child) = cmd.spawn() {
        spawned.track_auxiliary(&child);
        tracing::info!("opened login/settings window for {}", entry.id);
    }
}

fn inject_app_runtime_env(cmd: &mut Command, entry: &ResolvedApp) {
    let app_root = entry
        .app_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let cwd = entry.launch_cwd.trim();
            if cwd.is_empty() { None } else { Some(cwd) }
        });
    if let Some(root) = app_root {
        let data_dir = Path::new(root).join("data");
        let webview_dir = data_dir.join("webview2");
        let _ = std::fs::create_dir_all(&data_dir);
        cmd.env("LARP_PHONE_APP_DIR", root)
            .env("LARP_PHONE_DATA_DIR", &data_dir)
            .env("WEBVIEW2_USER_DATA_FOLDER", &webview_dir);
    }
    if let Some(ref prof_path) = entry.profile_path {
        cmd.env("LARP_PHONE_PROFILE_PATH", prof_path);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_desktop_key(
    key: LogicalKey,
    ctrl_pipe: &str,
    resolved: &[ResolvedApp],
    tiles: &[OsTileDto],
    focus: &mut usize,
    state: &mut PhoneState,
    view: &mut HomeView,
    active_app_id: &mut Option<String>,
    grace_until: &mut Option<Instant>,
    frame_coord: &FramePipeCoordinator,
    live_apps: &HashMap<String, LiveApp>,
    spawned: &mut AppProcessManager,
    music: &MusicEngine,
    poller: &mut InputPoller,
) -> Option<String> {
    let n = tiles.len();
    match key {
        LogicalKey::Left
        | LogicalKey::Right
        | LogicalKey::Up
        | LogicalKey::Down
        | LogicalKey::Lb
        | LogicalKey::Rb => {
            *focus = step_home_focus(*focus, n, key);
        }
        LogicalKey::Confirm => {
            if let Some(tile) = tiles.get(*focus) {
                if tile.is_music {
                    *view = HomeView::Music;
                } else if let Some(entry) = resolved.iter().find(|a| a.id == tile.id && a.enabled) {
                    launch_app(
                        entry,
                        ctrl_pipe,
                        state,
                        active_app_id,
                        frame_coord,
                        live_apps,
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
                active_app_id,
                grace_until,
                frame_coord,
                live_apps,
                resolved,
                music,
                poller,
                true,
            );
            frame_coord.publish_idle(FLAG_HUB_READY | FLAG_HIJACK_INPUT);
        }
        LogicalKey::Fn1 => music.toggle(),
        LogicalKey::Fn2 => music.next(),
    }
    None
}

fn set_prefer_phone_on_open(shared: &PhoneShared, slot: &mut bool, val: bool) {
    if *slot == val {
        return;
    }
    *slot = val;
    let mut cfg = shared.config.lock().unwrap_or_else(|e| e.into_inner());
    if cfg.prefer_phone_on_open != val {
        cfg.prefer_phone_on_open = val;
        let _ = cfg.save(&shared.config_path);
    }
}

fn handle_music_key(key: LogicalKey, view: &mut HomeView, music: &MusicEngine) {
    match key {
        LogicalKey::Up => music.move_focus(-1),
        LogicalKey::Down => music.move_focus(1),
        LogicalKey::Left | LogicalKey::Lb => music.prev(),
        LogicalKey::Right | LogicalKey::Rb => music.next(),
        LogicalKey::Confirm => music.play_focused(),
        LogicalKey::Back => *view = HomeView::Desktop,
        LogicalKey::Fn1 => music.cycle_mode(),
        LogicalKey::Fn2 => music.step_volume(),
    }
}

fn build_home_tiles(resolved: &[ResolvedApp]) -> Vec<OsTileDto> {
    let mut tiles = vec![OsTileDto {
        id: "music".into(),
        name: "音乐".into(),
        subtitle: "本地后台播放".into(),
        accent: "#1ed760".into(),
        runtime: AppRuntime::Webapp,
        has_icon: false,
        connected: true,
        is_music: true,
        badge_count: 0,
    }];
    for a in resolved {
        if !a.enabled {
            continue;
        }
        tiles.push(OsTileDto {
            id: a.id.clone(),
            name: a.name.clone(),
            subtitle: a.subtitle.clone(),
            accent: a.accent.clone(),
            runtime: a.runtime,
            has_icon: !a.icon_path.trim().is_empty() && Path::new(&a.icon_path).is_file(),
            connected: a.connected,
            is_music: false,
            badge_count: a.badge_count,
        });
    }
    tiles
}

/// 3-column x 4-row multi-page Home grid navigation:
/// - `Right` at right edge (`col == 2`) or last tile of page flips to next page same row col 0 (clamped) when `total_pages > 1`.
/// - `Left` at left edge (`col == 0`) flips to previous page same row col 2 (clamped) when `total_pages > 1`.
/// - `LB` / `RB` switch previous / next page directly preserving `(row, col)` (clamped).
/// - `Up` / `Down` navigate vertically within the current page with wrap-around.
pub fn step_home_focus(focus: usize, n: usize, key: LogicalKey) -> usize {
    if n == 0 {
        return 0;
    }
    let focus = focus.min(n - 1);
    let total_pages = n.div_ceil(HOME_PAGE_SIZE);
    let page = focus / HOME_PAGE_SIZE;
    let page_start = page * HOME_PAGE_SIZE;
    let page_len = (n - page_start).min(HOME_PAGE_SIZE);
    let local = focus - page_start;
    let row = local / HOME_GRID_COLS;
    let col = local % HOME_GRID_COLS;

    match key {
        LogicalKey::Right => {
            if col + 1 < HOME_GRID_COLS && local + 1 < page_len {
                focus + 1
            } else if total_pages > 1 {
                let next_page = (page + 1) % total_pages;
                let next_start = next_page * HOME_PAGE_SIZE;
                let next_len = (n - next_start).min(HOME_PAGE_SIZE);
                let target_local = (row * HOME_GRID_COLS).min(next_len - 1);
                next_start + target_local
            } else {
                (focus + 1) % n
            }
        }
        LogicalKey::Left => {
            if col > 0 {
                focus - 1
            } else if total_pages > 1 {
                let prev_page = (page + total_pages - 1) % total_pages;
                let prev_start = prev_page * HOME_PAGE_SIZE;
                let prev_len = (n - prev_start).min(HOME_PAGE_SIZE);
                let target_local = (row * HOME_GRID_COLS + (HOME_GRID_COLS - 1)).min(prev_len - 1);
                prev_start + target_local
            } else {
                (focus + n - 1) % n
            }
        }
        LogicalKey::Down => {
            if local + HOME_GRID_COLS < page_len {
                page_start + local + HOME_GRID_COLS
            } else if row == 0 && page_len > HOME_GRID_COLS {
                page_start + page_len - 1
            } else if page_len > HOME_GRID_COLS {
                page_start + col
            } else {
                page_start + (local + 1) % page_len
            }
        }
        LogicalKey::Up => {
            if local >= HOME_GRID_COLS {
                page_start + local - HOME_GRID_COLS
            } else if page_len > HOME_GRID_COLS {
                let mut bottom = local;
                for r in 1..HOME_GRID_ROWS {
                    let cand = r * HOME_GRID_COLS + col;
                    if cand < page_len {
                        bottom = cand;
                    }
                }
                if bottom == local {
                    page_start + page_len - 1
                } else {
                    page_start + bottom
                }
            } else {
                page_start + (local + page_len - 1) % page_len
            }
        }
        LogicalKey::Rb => {
            if total_pages <= 1 {
                return focus;
            }
            let next_page = (page + 1) % total_pages;
            let next_start = next_page * HOME_PAGE_SIZE;
            let next_len = (n - next_start).min(HOME_PAGE_SIZE);
            next_start + local.min(next_len - 1)
        }
        LogicalKey::Lb => {
            if total_pages <= 1 {
                return focus;
            }
            let prev_page = (page + total_pages - 1) % total_pages;
            let prev_start = prev_page * HOME_PAGE_SIZE;
            let prev_len = (n - prev_start).min(HOME_PAGE_SIZE);
            prev_start + local.min(prev_len - 1)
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
    fn home_grid_navigation_uses_three_by_four_multipage() {
        assert_eq!(HOME_GRID_COLS, 3);
        assert_eq!(HOME_GRID_ROWS, 4);
        assert_eq!(HOME_PAGE_SIZE, 12);

        // Single page (6 tiles: 2 rows x 3 cols)
        assert_eq!(step_home_focus(0, 6, LogicalKey::Right), 1);
        assert_eq!(step_home_focus(0, 6, LogicalKey::Down), 3);
        assert_eq!(step_home_focus(4, 6, LogicalKey::Up), 1);
        assert_eq!(step_home_focus(0, 6, LogicalKey::Up), 3);
        assert_eq!(step_home_focus(0, 3, LogicalKey::Down), 1);
        assert_eq!(step_home_focus(2, 6, LogicalKey::Rb), 2);
        assert_eq!(step_home_focus(2, 6, LogicalKey::Lb), 2);

        // Multi-page (15 tiles: Page 0 = [0..11], Page 1 = [12, 13, 14])
        assert_eq!(step_home_focus(2, 15, LogicalKey::Right), 12); // col 2 row 0 -> next page col 0 row 0
        assert_eq!(step_home_focus(5, 15, LogicalKey::Right), 14); // col 2 row 1 -> clamped to last tile on page 1
        assert_eq!(step_home_focus(12, 15, LogicalKey::Left), 2);  // col 0 row 0 -> prev page col 2 row 0
        assert_eq!(step_home_focus(14, 15, LogicalKey::Right), 0); // last page right edge wraps to page 0 row 0 col 0
        assert_eq!(step_home_focus(1, 15, LogicalKey::Rb), 13);    // RB preserves (row=0, col=1)
        assert_eq!(step_home_focus(4, 15, LogicalKey::Rb), 14);    // RB clamps to page 1 len
        assert_eq!(step_home_focus(13, 15, LogicalKey::Lb), 1);    // LB preserves (row=0, col=1)
        assert_eq!(step_home_focus(0, 15, LogicalKey::Lb), 12);    // LB wraps from page 0 to last page
        assert_eq!(step_home_focus(1, 15, LogicalKey::Up), 10);    // Up wraps inside page 0 col 1
        assert_eq!(step_home_focus(10, 15, LogicalKey::Down), 1);  // Down wraps inside page 0 col 1
    }

    #[cfg(windows)]
    #[test]
    fn job_group_terminates_child_and_descendant_tree() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let job = AppJobGroup::new().expect("create job object");
        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn cmd.exe");
        assert!(job.assign_child(&child));
        std::thread::sleep(Duration::from_millis(250));
        assert!(child.try_wait().unwrap().is_none());

        drop(job);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut exited = false;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(exited);
    }
}
