use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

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

fn default_enabled() -> bool {
    true
}

fn default_accent() -> String {
    "#3b82f6".to_string()
}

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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HubConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub music: MusicConfig,
    #[serde(default)]
    pub plugins: Vec<PluginEntry>,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            music: MusicConfig::default(),
            plugins: Vec::new(),
        }
    }
}

impl HubConfig {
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
            cfg.music.volume = cfg.music.volume.min(100);
            return cfg;
        }
        Self::default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, format!("{body}\n"))?;
        fs::rename(&tmp, path)?;
        Ok(())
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
