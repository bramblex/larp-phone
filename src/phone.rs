use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use larp_phone_protocol::shm::{HudShmWriter, StatusReader};
use larp_phone_protocol::{
    AppCapabilities, AppProfile, AppRuntime, AppToPhoneMessage, AudioFocusAction,
    DEFAULT_CTRL_PIPE, DEFAULT_HEIGHT, DEFAULT_HUD_SHM, DEFAULT_STATUS_SHM, DEFAULT_WIDTH,
    FLAG_DESKTOP_BACK, FLAG_KBM_CANCEL, FLAG_HIJACK_INPUT, FLAG_HUB_READY, HudAnchor, HudOverlayPacket, HudPriority, LOCALE_AUTO,
    LOCALE_EN_US, LOCALE_ZH_CN, LifecycleState, LogicalKey, PHONE_PROTOCOL_VERSION,
    PhoneToAppMessage, normalize_locale_pref, parse_hex_rgb,
};

#[inline]
fn is_zh(locale: &str) -> bool {
    locale == LOCALE_ZH_CN
}

#[inline]
fn tr(locale: &str, zh: &'static str, en: &'static str) -> &'static str {
    if is_zh(locale) { zh } else { en }
}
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
// Preserve an app through a missed RT observation. This never extends input ownership.
const APP_SUSPEND_DELAY: Duration = Duration::from_millis(100);
const ACTIVE_APP_GAP: Duration = Duration::from_millis(650);
const RT_STALL_TIMEOUT: Duration = Duration::from_millis(180);

#[derive(Default)]
struct NativePhone {
    last_hit: Option<(u64, Instant)>,
    missing_since: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum NativeVisibility {
    Open,
    Missing,
    Closed,
}

impl NativeVisibility {
    fn accepts_input(&self, mode: InputMode, acknowledged: bool) -> bool {
        match mode {
            InputMode::Closed => false,
            InputMode::Native => *self == Self::Open,
            // LPST measures render observations. LPS1 is the actual backend
            // lease, including its bounded grace for missing render targets.
            InputMode::AppActive | InputMode::HubHome => *self != Self::Closed && acknowledged,
        }
    }
}

impl NativePhone {
    fn observe_status(&mut self, status: Option<(u64, u64)>, now: Instant, app_active: bool) -> NativeVisibility {
        // A zero sequence with a retained timestamp means a missed render
        // observation. Both zero means the native mapper left the phone.
        if status == Some((0, 0)) {
            *self = Self::default();
            return NativeVisibility::Closed;
        }
        self.observe(status.map(|(seq, _)| seq), now, app_active)
    }

    fn observe(&mut self, seq: Option<u64>, now: Instant, app_active: bool) -> NativeVisibility {
        match seq {
            None if !app_active => {
                *self = Self::default();
                NativeVisibility::Closed
            }
            None | Some(0) => {
                let delay = if app_active { ACTIVE_APP_GAP } else { APP_SUSPEND_DELAY };
                let since = *self.missing_since.get_or_insert(now);
                if self.last_hit.is_some() && now.saturating_duration_since(since) < delay {
                    NativeVisibility::Missing
                } else {
                    self.last_hit = None;
                    NativeVisibility::Closed
                }
            }
            Some(n) => {
                self.missing_since = None;
                if let Some((prev, at)) = self.last_hit {
                    if prev == n {
                        let age = now.saturating_duration_since(at);
                        return if age < RT_STALL_TIMEOUT {
                            NativeVisibility::Open
                        } else if app_active && age < ACTIVE_APP_GAP {
                            NativeVisibility::Missing
                        } else {
                            NativeVisibility::Closed
                        };
                    }
                }
                self.last_hit = Some((n, now));
                NativeVisibility::Open
            }
        }
    }
}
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
            if let Ok(Some(status)) = child.try_wait() {
                tracing::info!("app {id} pid={} exited: {status}", child.id());
                dead.push(id.clone());
            }
        }
        for id in &dead {
            self.children.remove(id);
        }
        dead
    }

    fn kill_app(&mut self, id: &str) -> bool {
        if let Some((mut child, _assigned)) = self.children.remove(id) {
            kill_process_tree_fallback(child.id());
            let _ = child.kill();
            let _ = child.wait();
            true
        } else {
            false
        }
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
    Settings,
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
    pub locale: String,
    pub locale_pref: String,
    pub game_locale: Option<String>,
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
    PushNotification {
        app_id: Option<String>,
        app_name: String,
        title: String,
        body: String,
        priority: HudPriority,
        duration_ms: Option<u64>,
        accent: Option<String>,
        tag: Option<String>,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MusicTab {
    Player,
    Settings,
}

const MUSIC_SETTINGS_COUNT: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsTab {
    Overlay,
    System,
    Apps,
}

impl SettingsTab {
    fn as_str(self) -> &'static str {
        match self {
            Self::Overlay => "overlay",
            Self::System => "system",
            Self::Apps => "apps",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Overlay => Self::System,
            Self::System => Self::Apps,
            Self::Apps => Self::Overlay,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Overlay => Self::Apps,
            Self::System => Self::Overlay,
            Self::Apps => Self::System,
        }
    }
}

struct SettingsUiState {
    tab: SettingsTab,
    focus: usize,
    app_detail_id: Option<String>,
    app_detail_focus: usize,
}

impl Default for SettingsUiState {
    fn default() -> Self {
        Self {
            tab: SettingsTab::Overlay,
            focus: 0,
            app_detail_id: None,
            app_detail_focus: 0,
        }
    }
}

const OVERLAY_SETTINGS_COUNT: usize = 7;
const SYSTEM_TAB_SETTINGS_COUNT: usize = 4;

#[derive(Clone, Debug)]
struct ActiveHudNotification {
    app_name: String,
    title: String,
    body: String,
    priority: HudPriority,
    accent_rgb: u32,
    expires_at: Instant,
}

struct LiveApp {
    conn_id: u64,
    tx: UnboundedSender<PhoneToAppMessage>,
    meta: EphemeralAppMeta,
    held_keys: std::collections::HashSet<LogicalKey>,
}

impl LiveApp {
    fn release_keys(&mut self) {
        for key in self.held_keys.drain() {
            let _ = self.tx.send(PhoneToAppMessage::Input {
                key,
                phase: KeyPhase::Release.as_str().into(),
                repeat: false,
            });
        }
    }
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

    pub fn effective_locale(&self) -> &'static str {
        let st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if st.locale == LOCALE_ZH_CN {
            LOCALE_ZH_CN
        } else if st.locale == LOCALE_EN_US {
            LOCALE_EN_US
        } else {
            let cfg = self.snapshot_config();
            cfg.resolve_effective_locale(&self.config_path, st.game_locale.as_deref())
        }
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
    is_settings: bool,
    badge_count: u32,
}

// Keep only the latest foreground departure. No page content, URLs or user input.
fn record_app_departure(config: &Path, id: &str, cause: &str) {
    let event = serde_json::json!({"time_ms": now_unix_ms(), "app_id": id, "cause": cause});
    let _ = std::fs::write(config.with_file_name("larp-phone.last-exit.json"), event.to_string());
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
    let mut hud_writer = match HudShmWriter::create(DEFAULT_HUD_SHM) {
        Ok(w) => Some(w),
        Err(err) => {
            tracing::warn!("failed to create HUD overlay SHM {}: {}", DEFAULT_HUD_SHM, err);
            None
        }
    };
    let mut active_hud_notif: Option<ActiveHudNotification> = None;
    let mut last_hud_packet: Option<HudOverlayPacket> = None;
    let mut last_hud_sync = Instant::now() - Duration::from_secs(1);
    let mut last_hud_heartbeat = Instant::now() - Duration::from_secs(1);
    let mut poller = InputPoller::new(opts.always_open, opts.watch_pid);

    let mut state = if opts.always_open {
        PhoneState::PhoneHome
    } else {
        PhoneState::Closed
    };
    let last_ui_path = shared.config_path.with_extension("last-ui");
    let mut last_larp = read_last_ui(&last_ui_path);
    let mut live_game_locale: Option<String> = shared.snapshot_status().game_locale;
    let mut active_locale: &'static str = shared
        .snapshot_config()
        .resolve_effective_locale(&shared.config_path, live_game_locale.as_deref());
    let mut view = HomeView::Desktop;
    let mut desktop_back = DesktopBack::default();
    let mut music_tab = MusicTab::Player;
    let mut music_settings_focus: usize = 0;
    let mut settings_ui = SettingsUiState::default();
    let mut home_focus: usize = 0;
    let mut active_app_id: Option<String> = None;

    let mut native_phone = NativePhone::default();
    let mut last_status_reopen = Instant::now();

    let mut live_apps: HashMap<String, LiveApp> = HashMap::new();
    let mut spawned = AppProcessManager::new();
    let mut reconnect: Option<(String, Instant)> = None;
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
        if let Some(notif) = &active_hud_notif {
            if now >= notif.expires_at {
                active_hud_notif = None;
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
                    new_cfg.music.volume = new_cfg.music.volume.min(100);
                    new_cfg.overlay.sanitize();
                    new_cfg.theme = crate::config::normalize_theme(&new_cfg.theme);
                    new_cfg.locale = normalize_locale_pref(&new_cfg.locale).to_string();
                    let next_locale = new_cfg.resolve_effective_locale(
                        &shared.config_path,
                        live_game_locale.as_deref(),
                    );
                    shared.music.reload_config(&new_cfg.music);
                    let _ = new_cfg.save(&shared.config_path);
                    *shared.config.lock().unwrap_or_else(|e| e.into_inner()) = new_cfg;
                    if next_locale != active_locale {
                        active_locale = next_locale;
                        for (_, a) in live_apps.iter() {
                            let _ = a.tx.send(PhoneToAppMessage::Locale {
                                locale: active_locale.to_string(),
                            });
                        }
                    }
                    last_hud_packet = None;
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
                    show_toast(
                        &mut toast,
                        tr(active_locale, "配置已保存并热加载", "Settings saved & applied").into(),
                        1400,
                    );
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
                        show_toast(
                            &mut toast,
                            if is_zh(active_locale) {
                                format!("应用 {} 设置已热更新", app_id)
                            } else {
                                format!("{} settings updated", app_id)
                            },
                            1400,
                        );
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
                        show_toast(
                            &mut toast,
                            if is_zh(active_locale) {
                                format!("已切换场景 Profile: {}", clean_set)
                            } else {
                                format!("Switched profile: {}", clean_set)
                            },
                            1500,
                        );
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
                    show_toast(
                        &mut toast,
                        if is_zh(active_locale) {
                            format!("已刷新应用列表 ({} 个)", resolved_cache.len())
                        } else {
                            format!("Apps rescanned ({})", resolved_cache.len())
                        },
                        1300,
                    );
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
                    show_toast(
                        &mut toast,
                        tr(active_locale, "桌面应用排序已更新", "App order updated").into(),
                        1300,
                    );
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
                            held_keys: Default::default(),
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
                        host_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                        features: larp_phone_protocol::HOST_FEATURES
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect(),
                        app_id: app_id.clone(),
                        active: is_active,
                        input_mode: Some(poller.input_mode()),
                        locale: Some(active_locale.to_string()),
                        profile_set: Some(active_set),
                        settings: Some(effective_settings),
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
                            record_app_departure(&shared.config_path, &app_id, "app_exit");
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
                        priority,
                        duration_ms,
                        silent,
                        tag: _tag,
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
                        let is_silent = silent.unwrap_or(false);
                        let cfg_snap = shared.snapshot_config();
                        let effective_ms = duration_ms
                            .unwrap_or(cfg_snap.overlay.notification_duration_ms)
                            .clamp(1000, 15_000);
                        if !is_silent && (!title.trim().is_empty() || !body.trim().is_empty()) {
                            let entry = resolved_cache.iter().find(|a| a.id == app_id);
                            let app_name = entry
                                .map(|e| e.name.clone())
                                .or_else(|| live_apps.get(&app_id).and_then(|a| a.meta.display_name.clone()))
                                .unwrap_or_else(|| app_id.clone());
                            let accent_rgb = entry
                                .map(|e| parse_hex_rgb(&e.accent))
                                .filter(|&c| c != 0)
                                .unwrap_or(0x00ff_2e93);
                            let prio = priority
                                .as_deref()
                                .map(HudPriority::from_str_lossy)
                                .unwrap_or(HudPriority::Normal);
                            active_hud_notif = Some(ActiveHudNotification {
                                app_name,
                                title: title.trim().to_string(),
                                body: body.trim().to_string(),
                                priority: prio,
                                accent_rgb,
                                expires_at: Instant::now() + Duration::from_millis(effective_ms),
                            });
                            last_hud_packet = None;

                            let banner = if body.trim().is_empty() {
                                title
                            } else {
                                format!("{}: {}", title, body)
                            };
                            show_toast(&mut toast, banner, effective_ms.min(3500));
                        }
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
                        // webapp-host retries the control pipe after 600 ms. Keep the
                        // foreground selection so Welcome + Focus resume the same page.
                        let retry = spawned.contains_key(&app_id)
                            && resolved_cache.iter().any(|a| a.id == app_id && a.webapp.is_some());
                        let grace = if retry { Duration::from_secs(2) } else { Duration::ZERO };
                        tracing::warn!("control pipe lost: {app_id} conn={conn_id}, grace={grace:?}");
                        reconnect = Some((app_id, Instant::now() + grace));
                    }
                }
                PhoneCommand::WebForceEnterPhone => {
                    if state != PhoneState::PhoneHome && state != PhoneState::AppActive {
                        state = PhoneState::PhoneHome;
                        view = HomeView::Desktop;
                    }
                }
                PhoneCommand::WebForceExitToNative => {
                    exit_to_native(
                        &mut state,
                        &mut active_app_id,
                        &frame_coord,
                        &live_apps,
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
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
                    } else if app_id == "settings" {
                        state = PhoneState::PhoneHome;
                        view = HomeView::Settings;
                    } else if let Some(entry) = resolved_cache
                        .iter()
                        .find(|a| a.id == app_id && a.enabled)
                        .cloned()
                    {
                        unread_badges.remove(&entry.id);
                        launch_app(
                            &entry,
                            &opts.ctrl_pipe,
                            active_locale,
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
                        spawn_app_login_window(&entry, &opts.ctrl_pipe, active_locale, &spawned);
                        show_toast(
                            &mut toast,
                            if is_zh(active_locale) {
                                format!("已打开 {} 登录/设置窗口", entry.name)
                            } else {
                                format!("Opened {} login/settings window", entry.name)
                            },
                            1600,
                        );
                    }
                }
                PhoneCommand::PushNotification {
                    app_id,
                    app_name,
                    title,
                    body,
                    priority,
                    duration_ms,
                    accent,
                    tag: _tag,
                } => {
                    let cfg_snap = shared.snapshot_config();
                    let effective_ms = duration_ms
                        .unwrap_or(cfg_snap.overlay.notification_duration_ms)
                        .clamp(1000, 15_000);
                    let resolved_entry = app_id
                        .as_deref()
                        .and_then(|id| resolved_cache.iter().find(|a| a.id == id));
                    let source_name = if !app_name.trim().is_empty() {
                        app_name.trim().to_string()
                    } else if let Some(e) = resolved_entry {
                        e.name.clone()
                    } else {
                        "Vice Phone".to_string()
                    };
                    let accent_rgb = accent
                        .as_deref()
                        .map(parse_hex_rgb)
                        .filter(|&c| c != 0)
                        .or_else(|| resolved_entry.map(|e| parse_hex_rgb(&e.accent)).filter(|&c| c != 0))
                        .unwrap_or(0x00ff_2e93);
                    active_hud_notif = Some(ActiveHudNotification {
                        app_name: source_name,
                        title: title.trim().to_string(),
                        body: body.trim().to_string(),
                        priority,
                        accent_rgb,
                        expires_at: Instant::now() + Duration::from_millis(effective_ms),
                    });
                    last_hud_packet = None;
                    let banner = if body.trim().is_empty() {
                        title
                    } else {
                        format!("{}: {}", title, body)
                    };
                    show_toast(&mut toast, banner, effective_ms.min(3500));
                }
            }
        }

        // 2. Check spawned app process health
        for id in spawned.poll_dead() {
            if active_app_id.as_deref() == Some(id.as_str()) && !live_apps.contains_key(&id) {
                record_app_departure(&shared.config_path, &id, "process_exit");
                shared.music.release_audio_focus(&id);
                active_app_id = None;
                frame_coord.set_active_app(None);
                poller.set_disable_hold_exit(false);
                poller.reset_hold();
                if state == PhoneState::AppActive {
                    state = PhoneState::PhoneHome;
                    view = HomeView::Desktop;
                    show_toast(
                        &mut toast,
                        if is_zh(active_locale) {
                            format!("应用 {} 已退出", id)
                        } else {
                            format!("App {} exited", id)
                        },
                        1600,
                    );
                }
            }
        }

        if let Some((app_id, deadline)) = reconnect.as_ref() {
            let active = (state == PhoneState::AppActive).then_some(active_app_id.as_deref()).flatten();
            if active != Some(app_id.as_str()) || live_apps.contains_key(app_id) {
                reconnect = None;
            } else if Instant::now() >= *deadline {
                record_app_departure(&shared.config_path, app_id, "control_disconnected");
                active_app_id = None;
                frame_coord.set_active_app(None);
                poller.set_disable_hold_exit(false);
                poller.reset_hold();
                state = PhoneState::PhoneHome;
                view = HomeView::Desktop;
                show_toast(
                    &mut toast,
                    if is_zh(active_locale) {
                        format!("应用 {} 已断开，已返回桌面", app_id)
                    } else {
                        format!("{} disconnected, returned home", app_id)
                    },
                    1800,
                );
                reconnect = None;
            }
        }

        // 3. Poll in-game phone RT status (`Local\LarpPhoneStatus`)
        let mut lpst_wheel_up: Option<u32> = None;
        let mut lpst_wheel_down: Option<u32> = None;
        let mut lpst_input_kind: u32 = 0;
        let status_sample = status_reader.read();
        if let Some(st) = status_sample {
            lpst_wheel_up = Some(st.wheel_up_seq);
            lpst_wheel_down = Some(st.wheel_down_seq);
            lpst_input_kind = st.last_input_kind;
            if let Some(game_loc) = st.game_locale_str() {
                if live_game_locale.as_deref() != Some(game_loc) {
                    live_game_locale = Some(game_loc.to_string());
                    let next_loc = shared
                        .snapshot_config()
                        .resolve_effective_locale(&shared.config_path, live_game_locale.as_deref());
                    if next_loc != active_locale {
                        active_locale = next_loc;
                        last_hud_packet = None;
                        for (_, a) in live_apps.iter() {
                            let _ = a.tx.send(PhoneToAppMessage::Locale {
                                locale: active_locale.to_string(),
                            });
                        }
                    }
                }
            }
        }
        let visibility = native_phone.observe_status(
            status_sample.map(|st| (st.rt_hit_seq, st.last_hit_ms)), now, state == PhoneState::AppActive,
        );
        if !opts.always_open {
            match visibility {
                NativeVisibility::Open if state == PhoneState::Closed => {
                    if last_larp {
                        state = PhoneState::PhoneHome;
                        view = HomeView::Desktop;
                    } else {
                        state = PhoneState::Native;
                    }
                }
                NativeVisibility::Closed if state != PhoneState::Closed => {
                    if let Some(id) = &active_app_id {
                        let cause = match status_sample.map(|st| st.rt_hit_seq) {
                            None => "status_unavailable",
                            Some(0) => "phone_hidden",
                            Some(_) => "render_stalled",
                        };
                        record_app_departure(&shared.config_path, id, cause);
                    }
                    handle_phone_closed(
                        &mut state,
                        &mut active_app_id,
                        &frame_coord,
                        &live_apps,
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
                    );
                }
                _ => {}
            }
            if status_sample.is_none()
                && now.saturating_duration_since(last_status_reopen) >= Duration::from_secs(2)
            {
                status_reader.close();
                last_status_reopen = now;
            }
        }

        // 4. Poll hardware input (XInput + PC KBM/Mouse + LPST wheel)
        let input_mode = match state {
            PhoneState::Closed => InputMode::Closed,
            PhoneState::Native => InputMode::Native,
            PhoneState::PhoneHome => InputMode::HubHome,
            PhoneState::AppActive => InputMode::AppActive,
        };
        // Sample held keys even while hidden so restoring the phone cannot replay a press.
        let can_interact = opts.always_open
            || visibility.accepts_input(input_mode, frame_coord.input_acknowledged());
        let actions = poller.poll(input_mode, now, lpst_wheel_up, lpst_wheel_down, lpst_input_kind);
        let actions = poller.route_actions(actions, can_interact);
        // Only loss of ownership or of the app session cancels held keys.
        for (id, app) in &mut live_apps {
            if !can_interact || active_app_id.as_ref() != Some(id) || state != PhoneState::AppActive {
                app.release_keys();
            }
        }
        for action in actions {
            match action {
                InputAction::InputModeChanged(next_dev_mode) => {
                    for app in live_apps.values() {
                        let _ = app.tx.send(PhoneToAppMessage::InputMode { mode: next_dev_mode });
                    }
                }
                InputAction::EnterHub => {
                    if state == PhoneState::Native {
                        state = PhoneState::PhoneHome;
                        view = HomeView::Desktop;
                    }
                }
                InputAction::ExitToNative => {
                    exit_to_native(
                        &mut state,
                        &mut active_app_id,
                        &frame_coord,
                        &live_apps,
                        &resolved_cache,
                        &shared.music,
                        &mut poller,
                    );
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
                    show_toast(
                        &mut toast,
                        tr(active_locale, "已强制返回 Vice Phone 桌面", "Returned to Vice Phone Home").into(),
                        1500,
                    );
                }
                InputAction::Key { key, phase, from_wheel } => match state {
                    PhoneState::AppActive => {
                        if let Some(ref app_id) = active_app_id {
                            let wants_release = app_wants_key_release(app_id, &live_apps, &resolved_cache);
                            if let Some(a) = live_apps.get_mut(app_id) {
                                if wants_release && !from_wheel && phase == KeyPhase::Press {
                                    a.held_keys.insert(key);
                                }
                                if phase != KeyPhase::Release || a.held_keys.remove(&key) {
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
                        let tiles = build_home_tiles(&resolved_cache, active_locale);
                        match view {
                            HomeView::Desktop => {
                                if from_wheel && !tiles.is_empty() {
                                    if key == LogicalKey::Up {
                                        home_focus = if home_focus == 0 { tiles.len() - 1 } else { home_focus - 1 };
                                        continue;
                                    } else if key == LogicalKey::Down {
                                        home_focus = (home_focus + 1) % tiles.len();
                                        continue;
                                    }
                                }
                                let launched_id = handle_desktop_key(
                                    key,
                                    &opts.ctrl_pipe,
                                    active_locale,
                                    &resolved_cache,
                                    &tiles,
                                    &mut home_focus,
                                    &mut state,
                                    &mut view,
                                    &mut active_app_id,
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
                                if handle_music_key(
                                    key,
                                    &mut view,
                                    &mut music_tab,
                                    &mut music_settings_focus,
                                    &shared,
                                    active_locale,
                                    &mut toast,
                                ) {
                                    last_hud_packet = None;
                                }
                            }
                            HomeView::Settings => {
                                let action = handle_settings_key(
                                    key,
                                    &mut view,
                                    &mut settings_ui,
                                    &mut active_locale,
                                    live_game_locale.as_deref(),
                                    &shared,
                                    &mut resolved_cache,
                                    &mut live_apps,
                                    &mut spawned,
                                    &mut unread_badges,
                                    &mut last_pushed_settings,
                                    &opts.ctrl_pipe,
                                    frame_coord.pipe_name(),
                                    &mut toast,
                                );
                                if action {
                                    last_hud_packet = None;
                                }
                            }
                        }
                    }
                    _ => {}
                },
            }
        }

        // 5. Render & publish via built-in WebView2 OS UI or active App FramePipeServer
        // Observe all transitions, including desktop Back and manager commands.
        // Only an acknowledged Vice Phone frame counts as use of the replacement UI.
        if !opts.always_open && (visibility == NativeVisibility::Open || state == PhoneState::Native) {
            remember_ui(&last_ui_path, &mut last_larp, state, frame_coord.input_acknowledged());
        }

        let hold_prog = if state == PhoneState::AppActive {
            poller.hold_back_progress(now)
        } else {
            None
        };
        let toast_text = toast.as_ref().map(|(t, _)| t.clone());
        let hold_uses_r3 = poller.hold_exit_uses_r3();
        let old_back_flags = desktop_back.flags;
        let back_flags = desktop_back.update(
            state == PhoneState::PhoneHome && view == HomeView::Desktop && can_interact,
            poller.back_held(),
            poller.kbm_back_held(),
        );

        match state {
            PhoneState::Closed | PhoneState::Native => {
                os_webview.set_capture_active(false);
                if now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(50) {
                    frame_coord.publish_idle(FLAG_HUB_READY);
                    last_heartbeat = now;
                }
            }
            PhoneState::PhoneHome => {
                os_webview.set_capture_active(true);
                if now.saturating_duration_since(last_ui_push) >= Duration::from_millis(50) {
                    let tiles = build_home_tiles(&resolved_cache, active_locale);
                    if !tiles.is_empty() && home_focus >= tiles.len() {
                        home_focus = tiles.len() - 1;
                    }
                    let total_pages = tiles.len().div_ceil(HOME_PAGE_SIZE).max(1);
                    let page = home_focus / HOME_PAGE_SIZE;
                    let cfg = shared.snapshot_config();
                    let active_prof = cfg.effective_active_profile();
                    let profile_sets = list_profile_sets(
                        &cfg.resolve_profiles_dir(&shared.config_path),
                        &active_prof,
                    );
                    let settings_dto = if view == HomeView::Settings {
                        build_settings_dto(
                            &cfg,
                            &profile_sets,
                            &resolved_cache,
                            &settings_ui,
                            active_locale,
                            live_game_locale.as_deref(),
                        )
                    } else {
                        serde_json::Value::Null
                    };
                    let ui_payload = serde_json::json!({
                        "screen": match view {
                            HomeView::Desktop => "desktop",
                            HomeView::Music => "music",
                            HomeView::Settings => "settings",
                        },
                        "theme": cfg.effective_theme(),
                        "locale": active_locale,
                        "locale_pref": cfg.effective_locale_pref(),
                        "game_locale": live_game_locale,
                        "clock": phone_clock_hhmm(status_sample.and_then(|s| s.game_minutes), opts.always_open),
                        "active_profile": active_prof,
                        "tiles": tiles,
                        "focus": home_focus,
                        "page": page,
                        "total_pages": total_pages,
                        "page_size": HOME_PAGE_SIZE,
                        "music": shared.music.snapshot(),
                        "music_tab": match music_tab {
                            MusicTab::Player => "player",
                            MusicTab::Settings => "settings",
                        },
                        "music_settings_focus": music_settings_focus,
                        "overlay_enabled": cfg.overlay.enabled,
                        "overlay_show_lyrics": cfg.overlay.show_lyrics,
                        "settings": settings_dto,
                        "toast": toast_text,
                        "hold_progress": serde_json::Value::Null,
                        "hold_exit_uses_r3": hold_uses_r3,
                        "input_mode": poller.input_mode().as_str(),
                    })
                    .to_string();
                    if ui_payload != last_ui_json {
                        os_webview.push_state_json(ui_payload.clone());
                        last_ui_json = ui_payload;
                    }
                    last_ui_push = now;
                }

                if os_webview.copy_latest_frame(&mut frame_buf, &mut last_os_frame_seq) {
                    frame_coord.publish_os_bgra(&frame_buf, FLAG_HUB_READY | FLAG_HIJACK_INPUT | back_flags);
                    last_heartbeat = now;
                } else if old_back_flags != back_flags
                    || now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(50)
                {
                    frame_coord.refresh_os_heartbeat(back_flags);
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
                                "locale": active_locale,
                                "toast": toast_text,
                                "hold_progress": hold_prog,
                                "hold_exit_uses_r3": hold_uses_r3,
                                "input_mode": poller.input_mode().as_str(),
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
                        let accent = entry.map(|e| e.accent.as_str()).unwrap_or("#ff2e93");
                        let loading_has_icon = entry
                            .map(|e| !e.icon_path.trim().is_empty() && Path::new(&e.icon_path).is_file())
                            .unwrap_or(false);
                        let status_line = if live_apps.contains_key(app_id) {
                            tr(active_locale, "应用已连接，等待画面...", "Connected, waiting for video...")
                        } else {
                            tr(active_locale, "正在启动应用...", "Launching app...")
                        };
                        let ld_payload = serde_json::json!({
                            "screen": "loading",
                            "theme": shared.snapshot_config().effective_theme(),
                            "locale": active_locale,
                            "clock": phone_clock_hhmm(status_sample.and_then(|s| s.game_minutes), opts.always_open),
                            "music_playing": shared.music.snapshot().playing,
                            "loading_id": app_id,
                            "loading_has_icon": loading_has_icon,
                            "loading_name": app_name,
                            "loading_status": status_line,
                            "loading_accent": accent,
                            "toast": toast_text,
                            "hold_progress": hold_prog,
                            "hold_exit_uses_r3": hold_uses_r3,
                            "input_mode": poller.input_mode().as_str(),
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
                    } else if old_back_flags != 0 || now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(50) {
                        frame_coord.refresh_os_heartbeat(0);
                        last_heartbeat = now;
                    }
                }
            }
        }

        // 5b. Sync native game overlay (`Local\LarpPhoneHud`) — hidden while Vice Phone is open,
        // except live preview when the user is actively adjusting Overlay in Settings -> Overlay tab.
        if let Some(ref mut hw) = hud_writer {
            if last_hud_packet.is_none()
                || now.saturating_duration_since(last_hud_sync) >= Duration::from_millis(100)
            {
                last_hud_sync = now;
                let cfg_snap = shared.snapshot_config();
                let music_snap = shared.music.snapshot();
                let phone_open = matches!(state, PhoneState::PhoneHome | PhoneState::AppActive);
                let live_preview = state == PhoneState::PhoneHome
                    && view == HomeView::Settings
                    && settings_ui.tab == SettingsTab::Overlay
                    && settings_ui.app_detail_id.is_none();
                let desired = build_hud_packet(
                    &cfg_snap.overlay,
                    active_hud_notif.as_ref(),
                    &music_snap,
                    phone_open,
                    live_preview,
                    active_locale,
                );
                let changed = match &last_hud_packet {
                    Some(prev) => {
                        prev.visible != desired.visible
                            || prev.is_notification != desired.is_notification
                            || prev.anchor != desired.anchor
                            || prev.priority != desired.priority
                            || prev.scale_pct != desired.scale_pct
                            || prev.offset_x != desired.offset_x
                            || prev.offset_y != desired.offset_y
                            || prev.accent_rgb != desired.accent_rgb
                            || prev.tag != desired.tag
                            || prev.line1 != desired.line1
                            || prev.line2 != desired.line2
                    }
                    None => true,
                };
                if changed {
                    let mut to_send = desired.clone();
                    to_send.heartbeat_ms = now_unix_ms();
                    hw.publish(&to_send);
                    last_hud_packet = Some(desired);
                    last_hud_heartbeat = now;
                } else if desired.visible
                    && now.saturating_duration_since(last_hud_heartbeat) >= Duration::from_millis(500)
                {
                    hw.refresh_heartbeat(now_unix_ms());
                    last_hud_heartbeat = now;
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
                st.locale = active_locale.to_string();
                st.locale_pref = cfg.effective_locale_pref().to_string();
                st.game_locale = live_game_locale.clone();
            }
            last_status_sync = now;
        }

        let period = Duration::from_millis(if state == PhoneState::AppActive { 4 } else { 12 });
        std::thread::sleep(period.saturating_sub(now.elapsed()));
    }

    if let Some(ref mut hw) = hud_writer {
        hw.hide(now_unix_ms());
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
            let eff_locale = shared.effective_locale();
            spawn_app_process(ra, ctrl_pipe, frame_pipe, eff_locale, spawned);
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
    frame_coord.set_active_app(None);
    poller.set_disable_hold_exit(false);
    poller.reset_hold();
    frame_coord.publish_idle(FLAG_HUB_READY);
}

#[allow(clippy::too_many_arguments)]
fn exit_to_native(
    state: &mut PhoneState,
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
                state: LifecycleState::Suspend,
            });
        }
    }
    *state = PhoneState::Native;
    frame_coord.set_active_app(None);
    poller.set_disable_hold_exit(false);
    poller.reset_hold();
    frame_coord.publish_idle(FLAG_HUB_READY);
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
    locale: &str,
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
        spawn_app_process(entry, ctrl_pipe, frame_coord.pipe_name(), locale, spawned);
    }
}

fn spawn_app_process(
    entry: &ResolvedApp,
    ctrl_pipe: &str,
    frame_pipe: &str,
    locale: &str,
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
        .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string())
        .env("LARP_PHONE_LOCALE", locale);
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

pub fn spawn_app_login_window_standalone(entry: &ResolvedApp, ctrl_pipe: &str, locale: &str) {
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
        .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string())
        .env("LARP_PHONE_LOCALE", locale);
    inject_app_runtime_env(&mut cmd, entry);
    let _ = cmd.spawn();
}

fn spawn_app_login_window(
    entry: &ResolvedApp,
    ctrl_pipe: &str,
    locale: &str,
    spawned: &AppProcessManager,
) {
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
        .env("LARP_PHONE_HEIGHT", DEFAULT_HEIGHT.to_string())
        .env("LARP_PHONE_LOCALE", locale);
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
    let mut data_dir_str = String::new();
    let mut app_dir_str = String::new();
    if let Some(root) = app_root {
        let data_dir = Path::new(root).join("data");
        let webview_dir = data_dir.join("webview2");
        let _ = std::fs::create_dir_all(&data_dir);
        app_dir_str = root.to_string();
        data_dir_str = data_dir.to_string_lossy().to_string();
        cmd.env("LARP_PHONE_APP_DIR", root)
            .env("LARP_PHONE_DATA_DIR", &data_dir)
            .env("WEBVIEW2_USER_DATA_FOLDER", &webview_dir);
    }
    if let Some(ref prof_path) = entry.profile_path {
        cmd.env("LARP_PHONE_PROFILE_PATH", prof_path);
    }
    for (k, v) in &entry.launch_env {
        let rendered = larp_phone_protocol::render_template(
            v,
            &entry.effective_settings,
            None,
            &data_dir_str,
            &app_dir_str,
        );
        cmd.env(k, rendered);
    }
}

#[derive(Default)]
struct DesktopBack {
    flags: u32,
}

impl DesktopBack {
    fn update(&mut self, desktop: bool, held: bool, kbm: bool) -> u32 {
        // Never forward the tail of the press that returned from an app or submenu.
        self.flags = if !desktop || (held && self.flags == 0) {
            0
        } else if kbm {
            FLAG_DESKTOP_BACK | FLAG_KBM_CANCEL
        } else {
            FLAG_DESKTOP_BACK
        };
        self.flags
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_desktop_key(
    key: LogicalKey,
    ctrl_pipe: &str,
    locale: &str,
    resolved: &[ResolvedApp],
    tiles: &[OsTileDto],
    focus: &mut usize,
    state: &mut PhoneState,
    view: &mut HomeView,
    active_app_id: &mut Option<String>,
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
                } else if tile.is_settings {
                    *view = HomeView::Settings;
                } else if let Some(entry) = resolved.iter().find(|a| a.id == tile.id && a.enabled) {
                    launch_app(
                        entry,
                        ctrl_pipe,
                        locale,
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
        // The game closes the native phone. Keep replacing its texture through the animation.
        LogicalKey::Back => {}
        LogicalKey::Fn1 => music.toggle(),
        LogicalKey::Fn2 => music.next(),
    }
    None
}

fn read_last_ui(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|s| s.trim() == "larp-phone")
}

fn remember_ui(path: &Path, last_larp: &mut bool, state: PhoneState, presented: bool) {
    let current = match state {
        PhoneState::Native => false,
        PhoneState::PhoneHome | PhoneState::AppActive if presented => true,
        _ => return,
    };
    if *last_larp == current {
        return;
    }
    *last_larp = current;
    let tmp = path.with_extension("last-ui.tmp");
    let value = if current { "larp-phone" } else { "native" };
    if let Err(err) = std::fs::write(&tmp, value).and_then(|_| std::fs::rename(&tmp, path)) {
        tracing::warn!(%err, "could not persist last phone interface");
    }
}

/// Handles keys in the 2-tab Music App (`Player` / `Settings`, switched via `LB`/`RB`).
/// Returns `true` if overlay config changed and HUD should refresh immediately.
fn handle_music_key(
    key: LogicalKey,
    view: &mut HomeView,
    tab: &mut MusicTab,
    settings_focus: &mut usize,
    shared: &PhoneShared,
    locale: &str,
    toast: &mut Option<(String, Instant)>,
) -> bool {
    match key {
        LogicalKey::Back => {
            *tab = MusicTab::Player;
            *view = HomeView::Desktop;
            return false;
        }
        LogicalKey::Lb => {
            *tab = match *tab {
                MusicTab::Player => MusicTab::Settings,
                MusicTab::Settings => MusicTab::Player,
            };
            return false;
        }
        LogicalKey::Rb => {
            *tab = match *tab {
                MusicTab::Player => MusicTab::Settings,
                MusicTab::Settings => MusicTab::Player,
            };
            return false;
        }
        _ => {}
    }

    match *tab {
        MusicTab::Player => {
            match key {
                LogicalKey::Up => shared.music.move_focus(-1),
                LogicalKey::Down => shared.music.move_focus(1),
                LogicalKey::Left => shared.music.prev(),
                LogicalKey::Right => shared.music.next(),
                LogicalKey::Confirm => {
                    let snap = shared.music.snapshot();
                    if snap.playing_idx == Some(snap.focus_idx) {
                        shared.music.toggle();
                    } else {
                        shared.music.play_focused();
                    }
                }
                LogicalKey::Fn1 => shared.music.toggle(),
                LogicalKey::Fn2 => shared.music.next(),
                _ => {}
            }
            false
        }
        MusicTab::Settings => match key {
            LogicalKey::Up => {
                *settings_focus = (*settings_focus + MUSIC_SETTINGS_COUNT - 1) % MUSIC_SETTINGS_COUNT;
                false
            }
            LogicalKey::Down => {
                *settings_focus = (*settings_focus + 1) % MUSIC_SETTINGS_COUNT;
                false
            }
            LogicalKey::Left | LogicalKey::Right | LogicalKey::Confirm => match *settings_focus {
                // 0: Toggle in-game top lyric capsule
                0 => {
                    let next_val = {
                        let mut cfg = shared.config.lock().unwrap_or_else(|e| e.into_inner());
                        cfg.overlay.show_lyrics = !cfg.overlay.show_lyrics;
                        let val = cfg.overlay.show_lyrics;
                        let _ = cfg.save(&shared.config_path);
                        val
                    };
                    *toast = Some((
                        if next_val {
                            tr(locale, "已开启游戏内顶部歌词", "In-game lyric bar enabled")
                        } else {
                            tr(locale, "已关闭游戏内顶部歌词", "In-game lyric bar disabled")
                        }
                        .to_string(),
                        Instant::now() + Duration::from_millis(1400),
                    ));
                    true
                }
                // 1: Playback mode
                1 => {
                    shared.music.cycle_mode();
                    false
                }
                // 2: Music volume (-5% / +5% / step)
                2 => {
                    let cur = shared.music.snapshot().volume;
                    let next = match key {
                        LogicalKey::Left => cur.saturating_sub(5),
                        LogicalKey::Right => (cur + 5).min(100),
                        _ => {
                            shared.music.step_volume();
                            return false;
                        }
                    };
                    shared.music.set_volume(next);
                    false
                }
                // 3: Rescan local music folder
                3 => {
                    if key == LogicalKey::Confirm {
                        shared.music.rescan();
                        *toast = Some((
                            tr(locale, "已重新扫描本地曲库", "Music library rescanned").to_string(),
                            Instant::now() + Duration::from_millis(1500),
                        ));
                    }
                    false
                }
                _ => false,
            },
            _ => false,
        },
    }
}

fn build_hud_packet(
    ov: &crate::config::OverlayConfig,
    notif: Option<&ActiveHudNotification>,
    music: &MusicSnapshot,
    phone_open: bool,
    live_preview: bool,
    locale: &str,
) -> HudOverlayPacket {
    let anchor = HudAnchor::from_str_lossy(&ov.anchor);
    let scale_pct = ov.scale_pct.clamp(50, 250);
    let offset_x = ov.offset_x.clamp(-1200, 1200);
    let offset_y = ov.offset_y.clamp(-1200, 1200);

    // Hide the game-screen capsule whenever Vice Phone is open, except while tuning Overlay in Settings
    if !ov.enabled || (phone_open && !live_preview) {
        return HudOverlayPacket {
            visible: false,
            anchor,
            scale_pct,
            offset_x,
            offset_y,
            ..HudOverlayPacket::default()
        };
    }

    if ov.show_notifications {
        if let Some(n) = notif {
            let single_line = match (n.title.is_empty(), n.body.is_empty()) {
                (false, false) => format!("{} · {}", n.title, n.body),
                (false, true) => n.title.clone(),
                (true, false) => n.body.clone(),
                (true, true) => String::new(),
            };
            if !single_line.is_empty() {
                return HudOverlayPacket {
                    seq: 0,
                    heartbeat_ms: 0,
                    visible: true,
                    is_notification: true,
                    anchor,
                    priority: n.priority,
                    scale_pct,
                    offset_x,
                    offset_y,
                    accent_rgb: n.accent_rgb,
                    tag: n.app_name.clone(),
                    line1: single_line,
                    line2: String::new(),
                };
            }
        }
    }

    if ov.show_lyrics && music.playing {
        let lyric = music
            .current_lyric_idx
            .and_then(|idx| music.lyrics.get(idx))
            .map(|l| l.text.trim())
            .filter(|s| !s.is_empty());
        let title = music.title.trim();
        let text = lyric.unwrap_or(title);
        if !text.is_empty() {
            return HudOverlayPacket {
                seq: 0,
                heartbeat_ms: 0,
                visible: true,
                is_notification: false,
                anchor,
                priority: HudPriority::Normal,
                scale_pct,
                offset_x,
                offset_y,
                accent_rgb: 0x00ff_2e93,
                tag: "♫".to_string(),
                line1: text.to_string(),
                line2: String::new(),
            };
        }
    }

    if live_preview {
        return HudOverlayPacket {
            seq: 0,
            heartbeat_ms: 0,
            visible: true,
            is_notification: false,
            anchor,
            priority: HudPriority::Normal,
            scale_pct,
            offset_x,
            offset_y,
            accent_rgb: 0x00ff_2e93,
            tag: "♫".to_string(),
            line1: tr(
                locale,
                "Vice Phone 胶囊位置与大小预览",
                "Vice Phone HUD Position & Scale Preview",
            )
            .to_string(),
            line2: String::new(),
        };
    }

    HudOverlayPacket {
        visible: false,
        anchor,
        scale_pct,
        offset_x,
        offset_y,
        ..HudOverlayPacket::default()
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn quick_editable_fields(app: &ResolvedApp) -> Vec<&larp_phone_protocol::SettingSchemaField> {
    use larp_phone_protocol::SettingFieldType;
    app.settings_schema
        .iter()
        .filter(|f| {
            matches!(
                f.field_type,
                SettingFieldType::Bool | SettingFieldType::Select | SettingFieldType::Number
            )
        })
        .collect()
}

fn anchor_default_offset(anchor: HudAnchor) -> (i32, i32) {
    match anchor {
        HudAnchor::TopLeft => (16, 16),
        HudAnchor::TopCenter => (0, 16),
        HudAnchor::TopRight => (-16, 16),
        HudAnchor::BottomLeft => (16, -16),
        HudAnchor::BottomCenter => (0, -16),
        HudAnchor::BottomRight => (-16, -16),
    }
}

fn build_settings_dto(
    cfg: &PhoneConfig,
    profile_sets: &[String],
    resolved: &[ResolvedApp],
    ui: &SettingsUiState,
    locale: &str,
    game_locale: Option<&str>,
) -> serde_json::Value {
    let app_detail = ui.app_detail_id.as_deref().and_then(|id| {
        let app = resolved.iter().find(|a| a.id == id)?;
        let fields: Vec<serde_json::Value> = quick_editable_fields(app)
            .into_iter()
            .map(|f| {
                let val = app
                    .effective_settings
                    .get(&f.key)
                    .cloned()
                    .unwrap_or_else(|| f.default.clone());
                serde_json::json!({
                    "key": f.key,
                    "label": if f.label.is_empty() { &f.key } else { &f.label },
                    "type": f.field_type,
                    "value": val,
                    "min": f.min,
                    "max": f.max,
                })
            })
            .collect();
        Some(serde_json::json!({
            "id": app.id,
            "name": app.name,
            "focus": ui.app_detail_focus,
            "fields": fields,
        }))
    });

    let apps_list: Vec<serde_json::Value> = resolved
        .iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "name": a.name,
                "connected": a.connected,
                "enabled": a.enabled,
                "editable_count": quick_editable_fields(a).len(),
            })
        })
        .collect();

    serde_json::json!({
        "tab": ui.tab.as_str(),
        "focus": ui.focus,
        "overlay": cfg.overlay,
        "theme": cfg.effective_theme(),
        "locale": locale,
        "locale_pref": cfg.effective_locale_pref(),
        "game_locale": game_locale,
        "active_profile": cfg.effective_active_profile(),
        "profile_count": profile_sets.len(),
        "apps": apps_list,
        "app_detail": app_detail,
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_settings_key(
    key: LogicalKey,
    view: &mut HomeView,
    ui: &mut SettingsUiState,
    active_locale: &mut &'static str,
    live_game_locale: Option<&str>,
    shared: &PhoneShared,
    resolved_cache: &mut Vec<ResolvedApp>,
    live_apps: &mut HashMap<String, LiveApp>,
    spawned: &mut AppProcessManager,
    unread_badges: &mut HashMap<String, u32>,
    last_pushed_settings: &mut HashMap<String, (String, serde_json::Value)>,
    ctrl_pipe: &str,
    frame_pipe: &str,
    toast: &mut Option<(String, Instant)>,
) -> bool {
    // Sub-view: per-App quick settings
    if let Some(app_id) = ui.app_detail_id.clone() {
        let Some(app_snapshot) = resolved_cache.iter().find(|a| a.id == app_id).cloned() else {
            ui.app_detail_id = None;
            return false;
        };
        let fields = quick_editable_fields(&app_snapshot);
        if fields.is_empty() || key == LogicalKey::Back {
            ui.app_detail_id = None;
            ui.app_detail_focus = 0;
            return false;
        }
        let count = fields.len();
        ui.app_detail_focus = ui.app_detail_focus.min(count - 1);
        match key {
            LogicalKey::Up => {
                ui.app_detail_focus = (ui.app_detail_focus + count - 1) % count;
            }
            LogicalKey::Down => {
                ui.app_detail_focus = (ui.app_detail_focus + 1) % count;
            }
            LogicalKey::Left | LogicalKey::Right | LogicalKey::Confirm => {
                let field = fields[ui.app_detail_focus];
                let cur_val = app_snapshot
                    .effective_settings
                    .get(&field.key)
                    .cloned()
                    .unwrap_or_else(|| field.default.clone());
                let next_val = match field.field_type {
                    larp_phone_protocol::SettingFieldType::Bool => {
                        serde_json::Value::Bool(!cur_val.as_bool().unwrap_or(false))
                    }
                    larp_phone_protocol::SettingFieldType::Select => {
                        if field.options.is_empty() {
                            cur_val
                        } else {
                            let cur_s = cur_val.as_str().unwrap_or("");
                            let idx = field.options.iter().position(|o| o == cur_s).unwrap_or(0);
                            let next_idx = if key == LogicalKey::Left {
                                (idx + field.options.len() - 1) % field.options.len()
                            } else {
                                (idx + 1) % field.options.len()
                            };
                            serde_json::Value::String(field.options[next_idx].clone())
                        }
                    }
                    larp_phone_protocol::SettingFieldType::Number => {
                        let cur_n = cur_val.as_f64().unwrap_or(0.0);
                        let min_v = field.min.unwrap_or(0.0);
                        let max_v = field.max.unwrap_or(100.0);
                        let span = (max_v - min_v).abs();
                        let step = if span >= 50.0 { 5.0 } else { 1.0 };
                        let next_n = if key == LogicalKey::Left {
                            (cur_n - step).max(min_v)
                        } else {
                            (cur_n + step).min(max_v)
                        };
                        if (next_n.fract()).abs() < 1e-6 {
                            serde_json::json!(next_n as i64)
                        } else {
                            serde_json::json!(next_n)
                        }
                    }
                    _ => cur_val,
                };

                let mut prof = app_snapshot.profile.clone();
                prof.settings.insert(field.key.clone(), next_val);
                let cfg = shared.snapshot_config();
                let pdir = cfg.resolve_profiles_dir(&shared.config_path);
                let aset = cfg.effective_active_profile();
                if save_app_profile(&pdir, &aset, &app_id, &prof).is_ok() {
                    *resolved_cache = refresh_resolved_and_sync(
                        shared,
                        live_apps,
                        unread_badges,
                        spawned,
                        last_pushed_settings,
                        ctrl_pipe,
                        frame_pipe,
                        false,
                    );
                }
            }
            _ => {}
        }
        return false;
    }

    // Top-level 3-tab navigation
    match key {
        LogicalKey::Back => {
            ui.app_detail_id = None;
            *view = HomeView::Desktop;
            return true; // refresh HUD so live preview hides immediately
        }
        LogicalKey::Lb => {
            ui.tab = ui.tab.prev();
            ui.focus = 0;
            return true;
        }
        LogicalKey::Rb => {
            ui.tab = ui.tab.next();
            ui.focus = 0;
            return true;
        }
        _ => {}
    }

    match ui.tab {
        SettingsTab::Overlay => match key {
            LogicalKey::Up => {
                ui.focus = (ui.focus + OVERLAY_SETTINGS_COUNT - 1) % OVERLAY_SETTINGS_COUNT;
                false
            }
            LogicalKey::Down => {
                ui.focus = (ui.focus + 1) % OVERLAY_SETTINGS_COUNT;
                false
            }
            LogicalKey::Left | LogicalKey::Right | LogicalKey::Confirm => {
                let dir: i32 = if key == LogicalKey::Left { -1 } else { 1 };
                let msg: Option<String> = {
                    let mut cfg = shared.config.lock().unwrap_or_else(|e| e.into_inner());
                    let m = match ui.focus {
                        0 => {
                            cfg.overlay.enabled = !cfg.overlay.enabled;
                            Some(
                                if cfg.overlay.enabled {
                                    tr(*active_locale, "已开启游戏内 Overlay", "In-game overlay enabled")
                                } else {
                                    tr(*active_locale, "已关闭游戏内 Overlay", "In-game overlay disabled")
                                }
                                .to_string(),
                            )
                        }
                        1 => {
                            cfg.overlay.show_notifications = !cfg.overlay.show_notifications;
                            Some(
                                if cfg.overlay.show_notifications {
                                    tr(*active_locale, "已开启 App 通知弹窗", "App notifications enabled")
                                } else {
                                    tr(*active_locale, "已开启勿扰（暂停弹窗）", "Do Not Disturb enabled")
                                }
                                .to_string(),
                            )
                        }
                        2 => {
                            const ANCHORS: [HudAnchor; 6] = [
                                HudAnchor::TopCenter,
                                HudAnchor::TopLeft,
                                HudAnchor::TopRight,
                                HudAnchor::BottomCenter,
                                HudAnchor::BottomLeft,
                                HudAnchor::BottomRight,
                            ];
                            let cur = HudAnchor::from_str_lossy(&cfg.overlay.anchor);
                            let idx = ANCHORS.iter().position(|&a| a == cur).unwrap_or(0);
                            let next = if dir < 0 {
                                ANCHORS[(idx + ANCHORS.len() - 1) % ANCHORS.len()]
                            } else {
                                ANCHORS[(idx + 1) % ANCHORS.len()]
                            };
                            cfg.overlay.anchor = next.as_str().to_string();
                            let (ox, oy) = anchor_default_offset(next);
                            cfg.overlay.offset_x = ox;
                            cfg.overlay.offset_y = oy;
                            None
                        }
                        3 => {
                            let next = (cfg.overlay.scale_pct as i32 + dir * 10).clamp(50, 250) as u16;
                            cfg.overlay.scale_pct = next;
                            None
                        }
                        4 => {
                            cfg.overlay.offset_x = (cfg.overlay.offset_x + dir * 10).clamp(-1200, 1200);
                            None
                        }
                        5 => {
                            cfg.overlay.offset_y = (cfg.overlay.offset_y + dir * 10).clamp(-1200, 1200);
                            None
                        }
                        6 => {
                            if key == LogicalKey::Confirm {
                                cfg.overlay.anchor = "top_center".to_string();
                                cfg.overlay.offset_x = 0;
                                cfg.overlay.offset_y = 16;
                                cfg.overlay.scale_pct = 100;
                                Some(
                                    tr(*active_locale, "胶囊位置与大小已重置默认", "HUD position & scale reset")
                                        .to_string(),
                                )
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    cfg.overlay.sanitize();
                    let _ = cfg.save(&shared.config_path);
                    m
                };
                if let Some(text) = msg {
                    *toast = Some((text, Instant::now() + Duration::from_millis(1400)));
                }
                true
            }
            _ => false,
        },
        SettingsTab::System => match key {
            LogicalKey::Up => {
                ui.focus = (ui.focus + SYSTEM_TAB_SETTINGS_COUNT - 1) % SYSTEM_TAB_SETTINGS_COUNT;
                false
            }
            LogicalKey::Down => {
                ui.focus = (ui.focus + 1) % SYSTEM_TAB_SETTINGS_COUNT;
                false
            }
            LogicalKey::Left | LogicalKey::Right | LogicalKey::Confirm => {
                let dir: isize = if key == LogicalKey::Left { -1 } else { 1 };
                match ui.focus {
                    // 0: Wallpaper theme
                    0 => {
                        const THEMES: [&str; 3] = ["sunset", "midnight", "gold"];
                        let mut cfg = shared.config.lock().unwrap_or_else(|e| e.into_inner());
                        let cur = cfg.effective_theme();
                        let idx = THEMES.iter().position(|&t| t == cur).unwrap_or(0);
                        let next = THEMES[((idx as isize + dir).rem_euclid(THEMES.len() as isize)) as usize];
                        cfg.theme = next.to_string();
                        let _ = cfg.save(&shared.config_path);
                        false
                    }
                    // 1: Display language (`auto` -> `zh-CN` -> `en-US`)
                    1 => {
                        const LOCALES: [&str; 3] = [LOCALE_AUTO, LOCALE_ZH_CN, LOCALE_EN_US];
                        let next_eff = {
                            let mut cfg = shared.config.lock().unwrap_or_else(|e| e.into_inner());
                            let cur = cfg.effective_locale_pref();
                            let idx = LOCALES.iter().position(|&l| l == cur).unwrap_or(0);
                            let next = LOCALES[((idx as isize + dir).rem_euclid(LOCALES.len() as isize)) as usize];
                            cfg.locale = next.to_string();
                            let _ = cfg.save(&shared.config_path);
                            cfg.resolve_effective_locale(&shared.config_path, live_game_locale)
                        };
                        if next_eff != *active_locale {
                            *active_locale = next_eff;
                            for (_, a) in live_apps.iter() {
                                let _ = a.tx.send(PhoneToAppMessage::Locale {
                                    locale: (*active_locale).to_string(),
                                });
                            }
                            return true;
                        }
                        false
                    }
                    // 2: Switch profile set
                    2 => {
                        let cfg_snap = shared.snapshot_config();
                        let pdir = cfg_snap.resolve_profiles_dir(&shared.config_path);
                        let cur = cfg_snap.effective_active_profile();
                        let sets = list_profile_sets(&pdir, &cur);
                        if sets.len() > 1 {
                            let idx = sets.iter().position(|s| s == &cur).unwrap_or(0);
                            let next_set = sets[((idx as isize + dir).rem_euclid(sets.len() as isize)) as usize].clone();
                            {
                                let mut cfg = shared.config.lock().unwrap_or_else(|e| e.into_inner());
                                cfg.active_profile = next_set.clone();
                                let _ = cfg.save(&shared.config_path);
                            }
                            *resolved_cache = refresh_resolved_and_sync(
                                shared,
                                live_apps,
                                unread_badges,
                                spawned,
                                last_pushed_settings,
                                ctrl_pipe,
                                frame_pipe,
                                true,
                            );
                            *toast = Some((
                                if is_zh(*active_locale) {
                                    format!("已切换配置集: {}", next_set)
                                } else {
                                    format!("Profile switched: {}", next_set)
                                },
                                Instant::now() + Duration::from_millis(1400),
                            ));
                        }
                        false
                    }
                    // 3: Clear all unread badges
                    3 => {
                        if key == LogicalKey::Confirm {
                            unread_badges.clear();
                            *resolved_cache = refresh_resolved_and_sync(
                                shared,
                                live_apps,
                                unread_badges,
                                spawned,
                                last_pushed_settings,
                                ctrl_pipe,
                                frame_pipe,
                                false,
                            );
                            *toast = Some((
                                tr(*active_locale, "已清空全部未读通知红点", "All unread badges cleared")
                                    .to_string(),
                                Instant::now() + Duration::from_millis(1400),
                            ));
                        }
                        false
                    }
                    _ => false,
                }
            }
            _ => false,
        },
        SettingsTab::Apps => {
            // Rows: resolved_cache[0..N] + final row "Rescan apps"
            let total = resolved_cache.len() + 1;
            ui.focus = ui.focus.min(total - 1);
            match key {
                LogicalKey::Up => {
                    ui.focus = (ui.focus + total - 1) % total;
                    false
                }
                LogicalKey::Down => {
                    ui.focus = (ui.focus + 1) % total;
                    false
                }
                LogicalKey::Confirm => {
                    if ui.focus == resolved_cache.len() {
                        *resolved_cache = refresh_resolved_and_sync(
                            shared,
                            live_apps,
                            unread_badges,
                            spawned,
                            last_pushed_settings,
                            ctrl_pipe,
                            frame_pipe,
                            true,
                        );
                        *toast = Some((
                            if is_zh(*active_locale) {
                                format!("已重新扫描应用 ({} 个)", resolved_cache.len())
                            } else {
                                format!("Apps rescanned ({})", resolved_cache.len())
                            },
                            Instant::now() + Duration::from_millis(1400),
                        ));
                    } else if let Some(app) = resolved_cache.get(ui.focus) {
                        if quick_editable_fields(app).is_empty() {
                            *toast = Some((
                                if is_zh(*active_locale) {
                                    format!("{} 暂无手机内可调参数", app.name)
                                } else {
                                    format!("{} has no in-phone settings", app.name)
                                },
                                Instant::now() + Duration::from_millis(1400),
                            ));
                        } else {
                            ui.app_detail_id = Some(app.id.clone());
                            ui.app_detail_focus = 0;
                        }
                    }
                    false
                }
                LogicalKey::Fn1 => {
                    // X: Force-stop background App process
                    if let Some(app) = resolved_cache.get(ui.focus).cloned() {
                        let had_live = if let Some(live) = live_apps.remove(&app.id) {
                            let _ = live.tx.send(PhoneToAppMessage::Lifecycle {
                                state: LifecycleState::Terminate,
                            });
                            true
                        } else {
                            false
                        };
                        let killed_proc = spawned.kill_app(&app.id);
                        shared.music.release_audio_focus(&app.id);
                        last_pushed_settings.remove(&app.id);
                        if had_live || killed_proc {
                            *resolved_cache = refresh_resolved_and_sync(
                                shared,
                                live_apps,
                                unread_badges,
                                spawned,
                                last_pushed_settings,
                                ctrl_pipe,
                                frame_pipe,
                                false,
                            );
                            *toast = Some((
                                if is_zh(*active_locale) {
                                    format!("已结束 {} 后台进程", app.name)
                                } else {
                                    format!("Stopped {} background process", app.name)
                                },
                                Instant::now() + Duration::from_millis(1500),
                            ));
                        } else {
                            *toast = Some((
                                if is_zh(*active_locale) {
                                    format!("{} 当前未在运行", app.name)
                                } else {
                                    format!("{} is not running", app.name)
                                },
                                Instant::now() + Duration::from_millis(1200),
                            ));
                        }
                    }
                    false
                }
                _ => false,
            }
        }
    }
}

fn build_home_tiles(resolved: &[ResolvedApp], locale: &str) -> Vec<OsTileDto> {
    let mut tiles = vec![OsTileDto {
        id: "music".into(),
        name: tr(locale, "音乐", "Music").into(),
        subtitle: tr(locale, "本地后台播放", "Local Playback").into(),
        accent: "#ff2e93".into(),
        runtime: AppRuntime::Webapp,
        has_icon: false,
        connected: true,
        is_music: true,
        is_settings: false,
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
            is_settings: false,
            badge_count: a.badge_count,
        });
    }
    tiles.push(OsTileDto {
        id: "settings".into(),
        name: tr(locale, "设置", "Settings").into(),
        subtitle: tr(locale, "Vice Phone 设置", "Vice Phone Settings").into(),
        accent: "#64748b".into(),
        runtime: AppRuntime::Webapp,
        has_icon: false,
        connected: false,
        is_music: false,
        is_settings: true,
        badge_count: 0,
    });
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

fn phone_clock_hhmm(game_minutes: Option<u32>, standalone: bool) -> String {
    if let Some(minutes) = game_minutes.filter(|_| !standalone) {
        return format!("{:02}:{:02}", minutes / 60, minutes % 60);
    }
    current_clock_hhmm()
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
    #[test]
    fn phone_clock_follows_pause_midnight_and_time_skips() {
        for (minutes, expected) in [(1439, "23:59"), (1439, "23:59"), (0, "00:00"), (485, "08:05"), (62, "01:02")] {
            assert_eq!(super::phone_clock_hhmm(Some(minutes), false), expected);
        }
        let before = super::current_clock_hhmm();
        let offline = super::phone_clock_hhmm(None, false);
        let standalone = super::phone_clock_hhmm(Some(0), true);
        let after = super::current_clock_hhmm();
        assert!([&before, &after].contains(&&offline));
        assert!([&before, &after].contains(&&standalone));
    }

    use super::*;

    #[test]
    fn desktop_back_stays_on_replacement_and_requires_a_fresh_press() {
        let mut route = DesktopBack::default();
        assert_eq!(route.update(false, true, false), 0);
        assert_eq!(route.update(true, true, false), 0);
        assert_eq!(route.update(true, false, false), FLAG_DESKTOP_BACK);
        assert_eq!(route.update(true, true, false), FLAG_DESKTOP_BACK);
        assert_eq!(route.update(false, true, false), 0);
        assert_eq!(route.update(true, true, true), 0);
        assert_eq!(route.update(true, false, false), FLAG_DESKTOP_BACK);
        assert_eq!(route.update(true, true, true), FLAG_DESKTOP_BACK | FLAG_KBM_CANCEL);
        assert_eq!(route.update(false, false, false), 0);
    }

    #[test]
    fn last_ui_follows_displayed_phone_and_survives_close() {
        let path = std::env::temp_dir().join(format!("larp-{}.last-ui", std::process::id()));
        let mut last = read_last_ui(&path);
        assert!(!last);
        remember_ui(&path, &mut last, PhoneState::PhoneHome, false);
        assert!(!read_last_ui(&path));
        remember_ui(&path, &mut last, PhoneState::PhoneHome, true);
        remember_ui(&path, &mut last, PhoneState::Closed, false);
        assert!(read_last_ui(&path));
        remember_ui(&path, &mut last, PhoneState::Native, false);
        assert!(!read_last_ui(&path));
        remember_ui(&path, &mut last, PhoneState::AppActive, true);
        assert!(read_last_ui(&path));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn interrupted_app_input_releases_each_held_key_once() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = LiveApp {
            conn_id: 1, tx, meta: EphemeralAppMeta::default(),
            held_keys: [LogicalKey::Confirm].into_iter().collect(),
        };
        app.release_keys();
        app.release_keys();
        assert!(matches!(rx.try_recv(), Ok(PhoneToAppMessage::Input {
            key: LogicalKey::Confirm, phase, repeat: false
        }) if phase == "release"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn native_context_exit_bypasses_missing_frame_grace() {
        use NativeVisibility::*;
        for app_active in [true, false] {
            let mut phone = NativePhone::default();
            let now = Instant::now();
            let mut tick = |seq, ms| phone.observe_status(Some((seq, ms)), now, app_active);
            assert_eq!(tick(1, 50), Open);
            assert_eq!(tick(0, 50), Missing);
            let closed = tick(0, 0);
            assert_eq!(closed, Closed);
            for mode in [InputMode::Native, InputMode::AppActive, InputMode::HubHome] {
                assert!(!closed.accepts_input(mode, true));
            }
            assert_eq!(tick(0, 50), Closed);
            assert_eq!(tick(2, 80), Open);
        }
    }

    #[test]
    fn render_gap_with_live_lease_preserves_input_until_revoke() {
        use NativeVisibility::*;
        let mut phone = NativePhone::default();
        let start = Instant::now();
        let mut held = true;
        for i in 0..1250 {
            let status = phone.observe(Some(if i % 3 == 1 { 0 } else { i + 1 }),
                start + Duration::from_millis(i * 4), true);
            held &= status.accepts_input(InputMode::AppActive, true);
        }
        assert!(held);
        assert!(!Missing.accepts_input(InputMode::AppActive, false));
        assert!(!Open.accepts_input(InputMode::AppActive, false));
        assert!(!Closed.accepts_input(InputMode::AppActive, true));
        assert!(!Missing.accepts_input(InputMode::Native, true));
    }

    #[test]
    fn native_rt_loss_debounces_before_app_suspend_and_recovers() {
        use NativeVisibility::*;
        let mut phone = NativePhone::default();
        let start = Instant::now();
        let mut tick = |seq, ms| phone.observe(seq, start + Duration::from_millis(ms), false);
        assert_eq!(tick(Some(0), 0), Closed);
        assert_eq!(tick(Some(1), 10), Open);
        assert_eq!(tick(Some(0), 26), Missing);
        assert_eq!(tick(Some(2), 42), Open);
        assert_eq!(tick(Some(0), 58), Missing);
        assert_eq!(tick(Some(0), 158), Closed);
        assert_eq!(tick(Some(3), 180), Open);
        assert_eq!(tick(Some(3), 361), Closed);
        assert_eq!(tick(Some(3), 400), Closed);
        assert_eq!(tick(None, 401), Closed);
    }

    #[test]
    fn active_app_survives_render_gaps_until_suspend_timeout() {
        use NativeVisibility::*;
        for gap in [None, Some(0), Some(1)] {
            let mut phone = NativePhone::default();
            let start = Instant::now();
            let mut tick = |seq, ms| phone.observe(seq, start + Duration::from_millis(ms), true);
            assert_eq!(tick(Some(1), 0), Open);
            tick(gap, 16);
            assert_eq!(tick(gap, 250), Missing);
            assert_eq!(tick(gap, 500), Missing);
            assert_eq!(tick(Some(2), 510), Open);
            assert_eq!(tick(Some(0), 550), Missing);
            assert_eq!(tick(Some(0), 1200), Closed);
            assert_eq!(tick(Some(3), 1220), Open);
            assert_eq!(tick(Some(3), 1900), Closed);
        }
    }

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
