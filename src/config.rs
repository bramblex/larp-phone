use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::protocol::PluginCapabilities;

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

pub fn default_enabled() -> bool {
    true
}

pub fn default_accent() -> String {
    "#3b82f6".to_string()
}

pub fn default_active_profile() -> String {
    "default".to_string()
}

pub fn default_registry_url() -> String {
    "https://raw.githubusercontent.com/bramblex/larp-phone-hub-plugins/main/registry.json".to_string()
}

fn default_schema_version() -> u32 {
    1
}

fn default_plugin_version() -> String {
    "0.1.0".to_string()
}

fn default_min_hub_protocol() -> u32 {
    1
}

/// Legacy inline plugin entry in `phone-hub.json` (still supported for backward compatibility).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    #[serde(default)]
    pub icon_path: String,
    #[serde(default)]
    pub shm_name: String,
    #[serde(default)]
    pub launch_cmd: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl PluginEntry {
    pub fn effective_shm_name(&self) -> String {
        if !self.shm_name.trim().is_empty() {
            self.shm_name.trim().to_string()
        } else {
            format!(r"Local\LarpPhoneApp_{}", self.id)
        }
    }
}

/// Process launch specification inside `plugins/<id>/plugin.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PluginEntrySpec {
    #[serde(default)]
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub login_args: Vec<String>,
    #[serde(default)]
    pub cwd: String,
}

/// Supported schema-driven WebUI field types for plugin profiles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingFieldType {
    #[default]
    String,
    Number,
    Bool,
    Select,
    Path,
    Secret,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SettingSchemaField {
    pub key: String,
    pub label: String,
    #[serde(rename = "type", default)]
    pub field_type: SettingFieldType,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default: serde_json::Value,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
}

/// Read-only static manifest stored at `plugins/<id>/plugin.json` (or `.lpp` archive root).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    #[serde(default = "default_plugin_version")]
    pub version: String,
    #[serde(default = "default_min_hub_protocol")]
    pub min_hub_protocol: u32,
    pub name: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub shm_name: String,
    #[serde(default)]
    pub entry: PluginEntrySpec,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    #[serde(default)]
    pub settings_schema: Vec<SettingSchemaField>,
}

impl PluginManifest {
    pub fn effective_shm_name(&self) -> String {
        if !self.shm_name.trim().is_empty() {
            self.shm_name.trim().to_string()
        } else {
            format!(r"Local\LarpPhoneApp_{}", self.id)
        }
    }
}

/// Writable per-plugin user profile persisted at `profiles/<active_profile>/<id>.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginProfile {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub sort_order: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_cmd_override: Option<String>,
    #[serde(default)]
    pub settings: serde_json::Map<String, serde_json::Value>,
}

impl Default for PluginProfile {
    fn default() -> Self {
        Self {
            enabled: true,
            sort_order: 0,
            name_override: None,
            subtitle_override: None,
            accent_override: None,
            launch_cmd_override: None,
            settings: serde_json::Map::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSource {
    Installed,
    LegacyConfig,
    Ephemeral,
}

/// Unified runtime descriptor merging static manifest / legacy entry / ephemeral WS attach + user profile.
#[derive(Clone, Debug, Serialize)]
pub struct ResolvedPlugin {
    pub id: String,
    pub source: PluginSource,
    pub version: String,
    pub name: String,
    pub subtitle: String,
    pub accent: String,
    pub icon_path: String,
    pub shm_name: String,
    pub launch_cmd: String,
    pub launch_args: Vec<String>,
    pub launch_login_args: Vec<String>,
    pub launch_cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_path: Option<String>,
    pub enabled: bool,
    pub sort_order: i32,
    pub capabilities: PluginCapabilities,
    pub settings_schema: Vec<SettingSchemaField>,
    pub profile: PluginProfile,
    pub effective_settings: serde_json::Value,
    pub connected: bool,
    pub badge_count: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HubConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub music: MusicConfig,
    #[serde(default)]
    pub prefer_hub_on_open: bool,
    #[serde(default = "default_active_profile")]
    pub active_profile: String,
    #[serde(default)]
    pub plugins_dir: String,
    #[serde(default)]
    pub profiles_dir: String,
    #[serde(default = "default_registry_url")]
    pub registry_url: String,
    #[serde(default)]
    pub plugins: Vec<PluginEntry>,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            music: MusicConfig::default(),
            prefer_hub_on_open: false,
            active_profile: default_active_profile(),
            plugins_dir: String::new(),
            profiles_dir: String::new(),
            registry_url: default_registry_url(),
            plugins: Vec::new(),
        }
    }
}

impl HubConfig {
    pub fn resolve_plugins_dir(&self, config_path: &Path) -> PathBuf {
        let base = config_base_dir(config_path);
        if self.plugins_dir.trim().is_empty() {
            base.join("plugins")
        } else {
            let p = PathBuf::from(self.plugins_dir.trim());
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
        if let Ok(mut cfg) = serde_json::from_str::<HubConfig>(&raw) {
            // Migrate legacy `apps` array if `plugins` is empty in older phone-hub.json
            if cfg.plugins.is_empty() {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(apps) = val.get("apps").and_then(|v| v.as_array()) {
                        for app in apps {
                            let id = app.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
                            if id.is_empty() || id == "music" {
                                continue;
                            }
                            let name = app.get("name").and_then(|v| v.as_str()).unwrap_or(id).to_string();
                            let subtitle = app.get("subtitle").and_then(|v| v.as_str()).unwrap_or("").to_string();
                            let accent = app
                                .get("accent")
                                .and_then(|v| v.as_str())
                                .unwrap_or("#3b82f6")
                                .to_string();
                            let shm_name = app
                                .get("shm_name")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!(r"Local\LarpPhoneApp_{id}"));
                            let launch_cmd = app
                                .get("launch_cmd")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            cfg.plugins.push(PluginEntry {
                                id: id.to_string(),
                                name,
                                subtitle,
                                accent,
                                icon_path: String::new(),
                                shm_name,
                                launch_cmd,
                                enabled: true,
                            });
                        }
                    }
                }
            }
            if cfg.active_profile.trim().is_empty() {
                cfg.active_profile = default_active_profile();
            }
            if cfg.registry_url.trim().is_empty() {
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
    if let Ok(env_p) = std::env::var("LARP_PHONE_HUB_CONFIG") {
        let p = PathBuf::from(env_p);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("phone-hub.json");
            if beside.exists() {
                return beside;
            }
            if let Some(parent) = dir.parent() {
                let above = parent.join("phone-hub.json");
                if above.exists() {
                    return above;
                }
                if let Some(gp) = parent.parent() {
                    let root = gp.join("phone-hub.json");
                    if root.exists() {
                        return root;
                    }
                }
            }
        }
    }
    PathBuf::from("phone-hub.json")
}
