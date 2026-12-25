use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use larp_phone_protocol::{
    LOCALE_AUTO, LOCALE_ZH_CN, normalize_locale_pref, resolve_effective_locale,
};
use serde::{Deserialize, Serialize};

pub const GAME_EXE_NAME: &str = "game_scarlett_master.exe";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameBackend {
    Larp,
    Vodka,
}

impl GameBackend {
    pub fn id(self) -> &'static str {
        match self {
            Self::Larp => "larp",
            Self::Vodka => "vodka",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Larp => "LarpCity",
            Self::Vodka => "VODKA",
        }
    }

    pub fn exe_name(self) -> &'static str {
        match self {
            Self::Larp => "larp.exe",
            Self::Vodka => "vodka.exe",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "larp" | "larpcity" => Some(Self::Larp),
            "vodka" => Some(Self::Vodka),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BackendInstall {
    pub backend: GameBackend,
    pub dir: PathBuf,
    pub exe: PathBuf,
}

#[derive(Clone, Debug)]
pub struct RuntimeLayout {
    pub self_exe: PathBuf,
    pub self_dir: PathBuf,
    pub backends: Vec<BackendInstall>,
    pub phone_exe: PathBuf,
    pub phone_data_dir: PathBuf,
    pub phone_config_path: PathBuf,
    pub phone_example_config: PathBuf,
    pub icon_path: PathBuf,
    pub mode_label: &'static str,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LauncherState {
    #[serde(default)]
    pub backend: String,
    #[serde(default = "default_preset")]
    pub last_preset: String,
    #[serde(default = "default_true")]
    pub skip_intro: bool,
    #[serde(default = "default_true")]
    pub enable_phone: bool,
    #[serde(default = "default_locale")]
    pub locale: String,
}

fn default_preset() -> String {
    "series-s".to_string()
}

fn default_true() -> bool {
    true
}

fn default_locale() -> String {
    LOCALE_AUTO.to_string()
}

impl Default for LauncherState {
    fn default() -> Self {
        Self {
            backend: String::new(),
            last_preset: default_preset(),
            skip_intro: true,
            enable_phone: true,
            locale: default_locale(),
        }
    }
}

impl LauncherState {
    pub fn normalized_preset(&self) -> &'static str {
        if self.last_preset.eq_ignore_ascii_case("series-x") {
            "series-x"
        } else {
            "series-s"
        }
    }

    pub fn normalized_locale_pref(&self) -> &'static str {
        normalize_locale_pref(&self.locale)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchOptions {
    pub frame_rate: String,
    pub stream_budget: String,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            frame_rate: "60".to_string(),
            stream_budget: "default".to_string(),
        }
    }
}

impl RuntimeLayout {
    /// Auto-discovers portable bundle (`<root>\bin\{larp,vodka}.exe`)
    /// or dev workspace (`<root>\runtime\{Larp,Vodka}\bin\{larp,vodka}.exe`).
    pub fn discover(self_exe: PathBuf) -> Self {
        let self_dir = self_exe
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));

        let mut candidates: Vec<PathBuf> = vec![self_dir.clone()];
        let mut cur = self_dir.as_path();
        for _ in 0..4 {
            if let Some(parent) = cur.parent() {
                candidates.push(parent.to_path_buf());
                cur = parent;
            } else {
                break;
            }
        }

        // 1. Portable bundle layout: `<dir>\bin\larp.exe` and/or `<dir>\bin\vodka.exe`
        for base in &candidates {
            let mut found = Vec::new();
            let larp_exe = base.join("bin").join("larp.exe");
            if larp_exe.is_file() {
                found.push(BackendInstall {
                    backend: GameBackend::Larp,
                    dir: base.clone(),
                    exe: larp_exe,
                });
            }
            let vodka_exe = base.join("bin").join("vodka.exe");
            if vodka_exe.is_file() {
                found.push(BackendInstall {
                    backend: GameBackend::Vodka,
                    dir: base.clone(),
                    exe: vodka_exe,
                });
            }
            if !found.is_empty() {
                let phone_exe = base.join("bin").join("larp-phone.exe");
                let phone_data_dir = base.join("larp-phone");
                let icon = base.join("bin").join("gta6.ico");
                return Self {
                    self_exe: self_exe.clone(),
                    self_dir: base.clone(),
                    backends: found,
                    phone_exe,
                    phone_config_path: phone_data_dir.join("larp-phone.json"),
                    phone_example_config: phone_data_dir.join("larp-phone.example.json"),
                    phone_data_dir,
                    icon_path: if icon.is_file() { icon } else { self_exe },
                    mode_label: "portable",
                };
            }
        }

        // 2. Dev workspace layout: `<dir>\runtime\Larp\bin\larp.exe` and/or `<dir>\runtime\Vodka\bin\vodka.exe`
        for base in &candidates {
            let mut found = Vec::new();
            let larp_dir = base.join("runtime").join("Larp");
            let larp_exe = larp_dir.join("bin").join("larp.exe");
            if larp_exe.is_file() {
                found.push(BackendInstall {
                    backend: GameBackend::Larp,
                    dir: larp_dir.clone(),
                    exe: larp_exe,
                });
            }
            let vodka_dir = base.join("runtime").join("Vodka");
            let vodka_exe = vodka_dir.join("bin").join("vodka.exe");
            if vodka_exe.is_file() {
                found.push(BackendInstall {
                    backend: GameBackend::Vodka,
                    dir: vodka_dir.clone(),
                    exe: vodka_exe,
                });
            }
            if !found.is_empty() {
                let phone_data_dir = base.join("runtime").join("Larp-Phone");
                let phone_exe_rt = phone_data_dir.join("larp-phone.exe");
                let phone_exe_target = base
                    .join("src")
                    .join("larp-phone")
                    .join("target")
                    .join("release")
                    .join("larp-phone.exe");
                let phone_exe = if phone_exe_rt.is_file() {
                    phone_exe_rt
                } else {
                    phone_exe_target
                };
                let icon = found
                    .iter()
                    .map(|b| b.dir.join("bin").join("gta6.ico"))
                    .find(|p| p.is_file())
                    .unwrap_or_else(|| self_exe.clone());
                return Self {
                    self_exe: self_exe.clone(),
                    self_dir: base.clone(),
                    backends: found,
                    phone_exe,
                    phone_config_path: phone_data_dir.join("larp-phone.json"),
                    phone_example_config: phone_data_dir.join("larp-phone.example.json"),
                    phone_data_dir,
                    icon_path: icon,
                    mode_label: "workspace",
                };
            }
        }

        // Fallback to portable layout beside Launcher.exe
        let phone_data_dir = self_dir.join("larp-phone");
        Self {
            backends: vec![BackendInstall {
                backend: GameBackend::Larp,
                dir: self_dir.clone(),
                exe: self_dir.join("bin").join("larp.exe"),
            }],
            phone_exe: self_dir.join("bin").join("larp-phone.exe"),
            phone_config_path: phone_data_dir.join("larp-phone.json"),
            phone_example_config: phone_data_dir.join("larp-phone.example.json"),
            phone_data_dir,
            icon_path: self_exe.clone(),
            self_exe,
            self_dir,
            mode_label: "portable",
        }
    }

    pub fn active_backend(&self, requested: &str) -> &BackendInstall {
        if let Some(wanted) = GameBackend::parse(requested) {
            if let Some(found) = self.backends.iter().find(|b| b.backend == wanted) {
                return found;
            }
        }
        self.backends.iter().find(|b| b.backend == GameBackend::Vodka)
            .unwrap_or(&self.backends[0])
    }

    pub fn primary_dir(&self) -> &Path {
        &self.backends[0].dir
    }

    pub fn game_dir_file_for(&self, inst: &BackendInstall) -> PathBuf {
        inst.dir.join("game-dir.txt")
    }

    pub fn state_file(&self) -> PathBuf {
        self.primary_dir().join("launcher-state.json")
    }

    pub fn read_game_dir(&self, inst: &BackendInstall) -> String {
        let read_one = |p: PathBuf| {
            fs::read_to_string(p).ok().and_then(|s| {
                s.lines()
                    .next()
                    .map(|l| l.trim().trim_start_matches('\u{feff}').to_string())
                    .filter(|l| !l.is_empty())
            })
        };
        if let Some(dir) = read_one(self.game_dir_file_for(inst)) {
            return dir;
        }
        for other in &self.backends {
            if let Some(dir) = read_one(self.game_dir_file_for(other)) {
                return dir;
            }
        }
        String::new()
    }

    pub fn write_game_dir(&self, dir: &Path, locale: &str) -> Result<String, String> {
        let is_zh = locale == LOCALE_ZH_CN;
        let exe = dir.join(GAME_EXE_NAME);
        if !exe.is_file() {
            return Err(if is_zh {
                format!("所选目录中未找到 {GAME_EXE_NAME}，请选择 GTA VI 游戏本体根目录")
            } else {
                format!("{GAME_EXE_NAME} not found in selected folder. Choose the GTA VI root folder.")
            });
        }
        let clean = dir.to_string_lossy().to_string();
        let mut written_any = false;
        for inst in &self.backends {
            let file = self.game_dir_file_for(inst);
            if let Some(parent) = file.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fs::write(&file, format!("{clean}\r\n")).map_err(|e| {
                if is_zh {
                    format!("写入 game-dir.txt 失败: {e}")
                } else {
                    format!("Failed to write game-dir.txt: {e}")
                }
            })?;
            written_any = true;
        }
        if !written_any {
            return Err("No runtime backend directory available".to_string());
        }
        Ok(clean)
    }

    /// Resolves effective UI locale (`"zh-CN"` | `"en-US"`) using:
    /// Launcher explicit pref -> `larp-phone.json` explicit pref -> active backend `settings.ini` -> OS language.
    pub fn resolve_locale(&self, st: &LauncherState) -> &'static str {
        let pref = st.normalized_locale_pref();
        if pref != LOCALE_AUTO {
            return pref;
        }
        if let Ok(raw) = fs::read_to_string(&self.phone_config_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(phone_loc) = val.get("locale").and_then(|v| v.as_str()) {
                    let norm = normalize_locale_pref(phone_loc);
                    if norm != LOCALE_AUTO {
                        return norm;
                    }
                }
            }
        }
        let active = self.active_backend(&st.backend);
        resolve_effective_locale(LOCALE_AUTO, None, Some(&active.dir))
    }

    /// Mirrors Launcher locale preference into `larp-phone.json` (creating it if needed so first-run selection persists).
    pub fn sync_locale_to_phone_config(&self, locale_pref: &str) {
        let norm = normalize_locale_pref(locale_pref);
        self.ensure_phone_config();
        let mut val = fs::read_to_string(&self.phone_config_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("locale".to_string(), serde_json::Value::String(norm.to_string()));
            if let Ok(out) = serde_json::to_string_pretty(&val) {
                let _ = fs::write(&self.phone_config_path, format!("{out}\n"));
            }
        }
    }

    pub fn is_valid_game_dir(raw: &str) -> bool {
        let trimmed = raw.trim();
        !trimmed.is_empty() && Path::new(trimmed).join(GAME_EXE_NAME).is_file()
    }

    pub fn load_state(&self) -> LauncherState {
        let mut st = fs::read_to_string(self.state_file())
            .ok()
            .and_then(|raw| serde_json::from_str::<LauncherState>(&raw).ok())
            .unwrap_or_default();
        let active = self.active_backend(&st.backend);
        st.backend = active.backend.id().to_string();
        st
    }

    pub fn save_state(&self, st: &LauncherState) {
        if let Ok(text) = serde_json::to_string_pretty(st) {
            let _ = fs::write(self.state_file(), format!("{text}\n"));
        }
    }

    pub fn read_build_label(&self, inst: &BackendInstall) -> String {
        let bt = inst.dir.join("BUILD.txt");
        let Ok(raw) = fs::read_to_string(bt) else {
            return format!("{} · v{}", inst.backend.id(), env!("CARGO_PKG_VERSION"));
        };
        if let Some(first) = raw.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
            for line in raw.lines() {
                if let Some(v) = line.strip_prefix("UpstreamRef:") {
                    return format!("{}-{} · v{}", inst.backend.id(), v.trim(), env!("CARGO_PKG_VERSION"));
                }
            }
            if let Some(start) = first.find('(') {
                if let Some(end) = first[start + 1..].find(')') {
                    return first[start + 1..start + 1 + end].to_string();
                }
            }
            return first.to_string();
        }
        format!("{} · v{}", inst.backend.id(), env!("CARGO_PKG_VERSION"))
    }

    pub fn ensure_phone_config(&self) {
        let _ = fs::create_dir_all(&self.phone_data_dir);
        if !self.phone_config_path.is_file() && self.phone_example_config.is_file() {
            let _ = fs::copy(&self.phone_example_config, &self.phone_config_path);
        }
    }

    pub fn read_options_ini(&self, inst: &BackendInstall) -> LaunchOptions {
        let mut opt = LaunchOptions::default();
        let Ok(raw) = fs::read_to_string(inst.dir.join("options.ini")) else {
            return opt;
        };
        for line in raw.lines() {
            let clean = line
                .split([';', '#'])
                .next()
                .unwrap_or("")
                .trim();
            if clean.is_empty() {
                continue;
            }
            let Some((k, v)) = clean.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_ascii_lowercase();
            match key.as_str() {
                "frame_rate" if matches!(val.as_str(), "30" | "40" | "60") => {
                    opt.frame_rate = val;
                }
                "stream_budget"
                    if val == "default"
                        || (!val.is_empty()
                            && val.len() <= 7
                            && val.chars().all(|c| c.is_ascii_digit())
                            && !val.starts_with('0')) =>
                {
                    opt.stream_budget = val;
                }
                _ => {}
            }
        }
        opt
    }

    pub fn read_user_env(&self, inst: &BackendInstall) -> BTreeMap<String, Option<String>> {
        let mut map = BTreeMap::new();
        let Ok(raw) = fs::read_to_string(inst.dir.join("user.env")) else {
            return map;
        };
        for line in raw.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
                continue;
            }
            let Some((k, v)) = t.split_once('=') else {
                continue;
            };
            let key = k.trim();
            if key.is_empty()
                || !key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let mut val = v.trim();
            if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
                || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
            {
                val = &val[1..val.len() - 1];
            }
            if val.is_empty() {
                map.insert(key.to_string(), None);
            } else {
                map.insert(key.to_string(), Some(val.to_string()));
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_options_ini_and_ignores_comments() {
        let tmp = std::env::temp_dir().join(format!(
            "larp_launcher_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&tmp);
        fs::write(
            tmp.join("options.ini"),
            "; comment\nframe_rate = 40 # fps\nstream_budget = 2500\n",
        )
        .unwrap();
        let layout = RuntimeLayout::discover(tmp.join("Launcher.exe"));
        let opt = layout.read_options_ini(layout.active_backend(""));
        assert_eq!(opt.frame_rate, "40");
        assert_eq!(opt.stream_budget, "2500");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parses_user_env_with_quotes_and_unset() {
        let tmp = std::env::temp_dir().join(format!(
            "larp_launcher_env_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&tmp);
        fs::write(
            tmp.join("user.env"),
            "# note\nLARP_PROMPTS=\"keys\"\nLARP_PHONE=0\nLARP_FOO=\n",
        )
        .unwrap();
        let layout = RuntimeLayout::discover(tmp.join("Launcher.exe"));
        let env = layout.read_user_env(layout.active_backend(""));
        assert_eq!(env.get("LARP_PROMPTS"), Some(&Some("keys".into())));
        assert_eq!(env.get("LARP_PHONE"), Some(&Some("0".into())));
        assert_eq!(env.get("LARP_FOO"), Some(&None));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn discovers_vodka_portable_and_dual_workspace() {
        let base = std::env::temp_dir().join(format!(
            "larp_launcher_vodka_disc_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let portable = base.join("portable");
        fs::create_dir_all(portable.join("bin")).unwrap();
        fs::write(portable.join("bin").join("vodka.exe"), b"").unwrap();
        let p_layout = RuntimeLayout::discover(portable.join("Launcher.exe"));
        assert_eq!(p_layout.backends.len(), 1);
        assert_eq!(p_layout.backends[0].backend, GameBackend::Vodka);

        let ws = base.join("ws");
        fs::create_dir_all(ws.join("runtime").join("Larp").join("bin")).unwrap();
        fs::create_dir_all(ws.join("runtime").join("Vodka").join("bin")).unwrap();
        fs::write(ws.join("runtime").join("Larp").join("bin").join("larp.exe"), b"").unwrap();
        fs::write(ws.join("runtime").join("Vodka").join("bin").join("vodka.exe"), b"").unwrap();
        let w_layout = RuntimeLayout::discover(ws.join("Launcher.exe"));
        assert_eq!(w_layout.backends.len(), 2);
        assert_eq!(w_layout.load_state().backend, "vodka");
        assert_eq!(w_layout.active_backend("unknown").backend, GameBackend::Vodka);
        w_layout.save_state(&LauncherState { backend: "larp".into(), ..Default::default() });
        assert_eq!(w_layout.load_state().backend, "larp");
        assert_eq!(w_layout.active_backend("vodka").backend, GameBackend::Vodka);
        assert_eq!(w_layout.active_backend("larp").backend, GameBackend::Larp);
        let _ = fs::remove_dir_all(&base);
    }
}
