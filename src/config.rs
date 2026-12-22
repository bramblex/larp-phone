use std::fs;
use std::path::{Path, PathBuf};

use larp_phone_protocol::{
    AppCapabilities, AppProfile, AppRuntime, AppSource, LOCALE_AUTO, SettingSchemaField,
    WebAppSpec, normalize_locale_pref, resolve_effective_locale,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_port")]
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { port: default_port() }
    }
}

fn default_port() -> u16 {
    0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub pid: u32,
    pub http_port: u16,
    pub ctrl_pipe: String,
    pub frame_pipe: String,
}

impl RuntimeInfo {
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, format!("{body}\n"))?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn load(path: &Path) -> Option<Self> {
        let raw = fs::read_to_string(path).ok()?;
        serde_json::from_str::<Self>(&raw).ok()
    }
}

pub fn probe_live_http_port(port: u16) -> bool {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    if port == 0 {
        return false;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    let req = format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    match stream.read(&mut buf) {
        Ok(n) if n > 0 => {
            let head = String::from_utf8_lossy(&buf[..n]);
            head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
        }
        _ => false,
    }
}

pub fn read_live_runtime_info(path: &Path) -> Option<RuntimeInfo> {
    let info = RuntimeInfo::load(path)?;
    if probe_live_http_port(info.http_port) {
        Some(info)
    } else {
        None
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MusicConfig {
    #[serde(default = "default_music_folder")]
    pub folder: String,
    #[serde(default = "default_music_mode")]
    pub mode: String,
    #[serde(default = "default_music_volume")]
    pub volume: u8,
    #[serde(default)]
    pub last_track: String,
}

impl Default for MusicConfig {
    fn default() -> Self {
        Self {
            folder: default_music_folder(),
            mode: default_music_mode(),
            volume: default_music_volume(),
            last_track: String::new(),
        }
    }
}

fn default_music_folder() -> String {
    r"E:\Music".to_string()
}

fn default_music_mode() -> String {
    "shuffle".to_string()
}

fn default_music_volume() -> u8 {
    25
}

fn default_true_val() -> bool {
    true
}

fn default_overlay_anchor() -> String {
    "top_center".to_string()
}

fn default_overlay_scale_pct() -> u16 {
    100
}

fn default_overlay_offset_y() -> i32 {
    16
}

fn default_overlay_notify_duration_ms() -> u64 {
    4000
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OverlayConfig {
    #[serde(default = "default_true_val")]
    pub enabled: bool,
    #[serde(default = "default_true_val")]
    pub show_lyrics: bool,
    #[serde(default = "default_true_val")]
    pub show_notifications: bool,
    #[serde(default = "default_true_val")]
    pub hide_lyrics_in_music_screen: bool,
    /// Anchor corner/edge: `top_center` | `top_left` | `top_right` | `bottom_center` | `bottom_left` | `bottom_right`
    #[serde(default = "default_overlay_anchor")]
    pub anchor: String,
    /// UI scale percentage (`50..=250`, default `100`)
    #[serde(default = "default_overlay_scale_pct")]
    pub scale_pct: u16,
    /// Horizontal pixel offset from anchor (`-1200..=1200`, +right / -left)
    #[serde(default)]
    pub offset_x: i32,
    /// Vertical pixel offset from anchor (`-1200..=1200`, +down / -up)
    #[serde(default = "default_overlay_offset_y")]
    pub offset_y: i32,
    /// Default notification display duration in milliseconds (`1000..=15000`, default `4000`)
    #[serde(default = "default_overlay_notify_duration_ms")]
    pub notification_duration_ms: u64,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            show_lyrics: true,
            show_notifications: true,
            hide_lyrics_in_music_screen: true,
            anchor: default_overlay_anchor(),
            scale_pct: default_overlay_scale_pct(),
            offset_x: 0,
            offset_y: default_overlay_offset_y(),
            notification_duration_ms: default_overlay_notify_duration_ms(),
        }
    }
}

impl OverlayConfig {
    pub fn sanitize(&mut self) {
        self.anchor = larp_phone_protocol::HudAnchor::from_str_lossy(&self.anchor)
            .as_str()
            .to_string();
        self.scale_pct = self.scale_pct.clamp(50, 250);
        self.offset_x = self.offset_x.clamp(-1200, 1200);
        self.offset_y = self.offset_y.clamp(-1200, 1200);
        self.notification_duration_ms = self.notification_duration_ms.clamp(1000, 15_000);
    }
}

pub fn default_active_profile() -> String {
    "default".to_string()
}

pub fn default_theme() -> String {
    "sunset".to_string()
}

pub fn default_locale() -> String {
    LOCALE_AUTO.to_string()
}

pub fn normalize_theme(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "midnight" => "midnight".to_string(),
        "gold" => "gold".to_string(),
        _ => "sunset".to_string(),
    }
}

pub fn default_registry_url() -> String {
    "https://raw.githubusercontent.com/bramblex/larp-phone-apps/main/registry.json".to_string()
}

/// Unified runtime descriptor merging `apps/<id>/app.json` (or ephemeral `LarpPhoneCtrl` attach) + user profile.
#[derive(Clone, Debug, Serialize)]
pub struct ResolvedApp {
    pub id: String,
    pub source: AppSource,
    pub runtime: AppRuntime,
    pub version: String,
    pub name: String,
    pub subtitle: String,
    pub accent: String,
    pub icon_path: String,
    pub has_login: bool,
    pub launch_cmd: String,
    pub launch_args: Vec<String>,
    pub launch_login_args: Vec<String>,
    pub launch_cwd: String,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub launch_env: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webapp: Option<WebAppSpec>,
    pub enabled: bool,
    pub sort_order: i32,
    pub capabilities: AppCapabilities,
    pub settings_schema: Vec<SettingSchemaField>,
    pub profile: AppProfile,
    pub effective_settings: serde_json::Value,
    pub connected: bool,
    pub badge_count: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhoneConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub music: MusicConfig,
    #[serde(default)]
    pub overlay: OverlayConfig,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default, alias = "prefer_hub_on_open")]
    pub prefer_phone_on_open: bool,
    #[serde(default = "default_active_profile")]
    pub active_profile: String,
    #[serde(default)]
    pub apps_dir: String,
    #[serde(default)]
    pub profiles_dir: String,
    #[serde(default = "default_registry_url")]
    pub registry_url: String,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            music: MusicConfig::default(),
            overlay: OverlayConfig::default(),
            theme: default_theme(),
            locale: default_locale(),
            prefer_phone_on_open: false,
            active_profile: default_active_profile(),
            apps_dir: String::new(),
            profiles_dir: String::new(),
            registry_url: default_registry_url(),
        }
    }
}

impl PhoneConfig {
    pub fn resolve_apps_dir(&self, config_path: &Path) -> PathBuf {
        let base = config_base_dir(config_path);
        if self.apps_dir.trim().is_empty() {
            base.join("apps")
        } else {
            let p = PathBuf::from(self.apps_dir.trim());
            if p.is_absolute() { p } else { base.join(p) }
        }
    }

    pub fn resolve_profiles_dir(&self, config_path: &Path) -> PathBuf {
        let base = config_base_dir(config_path);
        if self.profiles_dir.trim().is_empty() {
            base.join("profiles")
        } else {
            let p = PathBuf::from(self.profiles_dir.trim());
            if p.is_absolute() { p } else { base.join(p) }
        }
    }

    pub fn resolve_os_webview_dir(&self, config_path: &Path) -> PathBuf {
        config_base_dir(config_path).join(".webview").join("os")
    }

    pub fn resolve_manager_webview_dir(&self, config_path: &Path) -> PathBuf {
        config_base_dir(config_path).join(".webview").join("manager")
    }

    pub fn resolve_runtime_info_path(&self, config_path: &Path) -> PathBuf {
        config_base_dir(config_path).join("larp-phone.runtime.json")
    }

    pub fn effective_active_profile(&self) -> String {
        let s = self.active_profile.trim();
        if s.is_empty() {
            default_active_profile()
        } else {
            s.to_string()
        }
    }

    pub fn effective_theme(&self) -> String {
        normalize_theme(&self.theme)
    }

    pub fn effective_locale_pref(&self) -> &'static str {
        normalize_locale_pref(&self.locale)
    }

    /// Best-effort discovery of the companion `larp` runtime directory containing `data\*\settings.ini`.
    pub fn discover_larp_dir(config_path: &Path) -> Option<PathBuf> {
        let base = config_base_dir(config_path);
        if let Some(parent) = base.parent() {
            // Portable bundle: `<root>\larp-phone\larp-phone.json` -> `<root>\data`
            if parent.join("data").is_dir() {
                return Some(parent.to_path_buf());
            }
            // Dev workspace: `<root>\runtime\Larp-Phone\larp-phone.json` -> `<root>\runtime\Larp\data`
            let sibling_larp = parent.join("Larp");
            if sibling_larp.join("data").is_dir() {
                return Some(sibling_larp);
            }
        }
        if base.join("data").is_dir() {
            return Some(base);
        }
        None
    }

    pub fn resolve_effective_locale(
        &self,
        config_path: &Path,
        live_game_locale: Option<&str>,
    ) -> &'static str {
        let larp_dir = Self::discover_larp_dir(config_path);
        resolve_effective_locale(&self.locale, live_game_locale, larp_dir.as_deref())
    }

    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        if let Ok(mut cfg) = serde_json::from_str::<PhoneConfig>(&raw) {
            if cfg.active_profile.trim().is_empty() {
                cfg.active_profile = default_active_profile();
            }
            if cfg.registry_url.trim().is_empty()
                || cfg.registry_url.contains("larp-phone-hub-plugins")
            {
                cfg.registry_url = default_registry_url();
            }
            cfg.music.volume = cfg.music.volume.min(100);
            cfg.overlay.sanitize();
            cfg.theme = normalize_theme(&cfg.theme);
            cfg.locale = normalize_locale_pref(&cfg.locale).to_string();
            return cfg;
        }
        Self::default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, format!("{body}\n"))?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

fn config_base_dir(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

pub fn resolve_config_path(cli_path: Option<PathBuf>) -> PathBuf {
    if let Some(p) = cli_path {
        return p;
    }
    if let Ok(env_p) = std::env::var("LARP_PHONE_CONFIG") {
        let p = PathBuf::from(env_p);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [
                dir.join("larp-phone.json"),
                dir.join("larp-phone").join("larp-phone.json"),
            ] {
                if candidate.exists() {
                    return candidate;
                }
            }
            if let Some(parent) = dir.parent() {
                for candidate in [
                    parent.join("larp-phone.json"),
                    parent.join("larp-phone").join("larp-phone.json"),
                ] {
                    if candidate.exists() {
                        return candidate;
                    }
                }
                if let Some(gp) = parent.parent() {
                    let root = gp.join("larp-phone.json");
                    if root.exists() {
                        return root;
                    }
                }
            }
        }
    }
    PathBuf::from("larp-phone.json")
}
