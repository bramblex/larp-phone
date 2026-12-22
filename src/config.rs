use std::fs;
use std::path::{Path, PathBuf};

use larp_phone_protocol::{
    AppCapabilities, AppProfile, AppRuntime, AppSource, SettingSchemaField, WebAppSpec,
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
    19880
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

pub fn default_active_profile() -> String {
    "default".to_string()
}

pub fn default_registry_url() -> String {
    "https://raw.githubusercontent.com/bramblex/larp-phone-apps/main/registry.json".to_string()
}

/// Unified runtime descriptor merging `apps/<id>/app.json` (or ephemeral WS attach) + user profile.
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

    pub fn effective_active_profile(&self) -> String {
        let s = self.active_profile.trim();
        if s.is_empty() {
            default_active_profile()
        } else {
            s.to_string()
        }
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
