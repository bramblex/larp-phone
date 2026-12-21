use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::config::{
    HubConfig, PluginManifest, PluginProfile, PluginSource, ResolvedPlugin, SettingSchemaField,
};
use crate::protocol::{HUB_PROTOCOL_VERSION, PluginCapabilities};

/// Live connection metadata passed from the hub loop when resolving dynamic plugins.
#[derive(Clone, Debug, Default)]
pub struct EphemeralPluginMeta {
    pub display_name: Option<String>,
    pub subtitle: Option<String>,
    pub accent: Option<String>,
    pub shm_name: Option<String>,
    pub capabilities: PluginCapabilities,
}

/// Optional remote static catalog entry (`registry.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub accent: String,
    pub download_url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub has_login: bool,
}

pub fn validate_safe_slug(raw: &str, label: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 64 {
        return Err(format!("{label} 不能为空且长度需 <= 64"));
    }
    if s == "." || s == ".." || s == "music" {
        return Err(format!("{label} 不能使用保留名称 '{s}'"));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("{label} 仅允许字母、数字、'-' 与 '_'"));
    }
    Ok(s.to_string())
}

pub fn validate_profile_set(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 48 {
        return Err("profile 名称不能为空且长度需 <= 48".into());
    }
    if s == "." || s == ".." {
        return Err("非法 profile 名称".into());
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("profile 名称仅允许字母、数字、'-' 与 '_'".into());
    }
    Ok(s.to_string())
}

/// Computes a lightweight fingerprint of `plugins/*/plugin.json` and `profiles/<set>/*.json`
/// without holding OS directory watch handles (so Windows folder replacement never fails).
pub fn compute_workspace_fingerprint(plugins_dir: &Path, profiles_dir: &Path, active_profile: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    active_profile.hash(&mut hasher);

    let mut plugin_entries = Vec::new();
    if let Ok(rd) = fs::read_dir(plugins_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let mf = p.join("plugin.json");
                if let Ok(meta) = fs::metadata(&mf) {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    plugin_entries.push((
                        entry.file_name().to_string_lossy().to_string(),
                        meta.len(),
                        mtime,
                    ));
                }
            }
        }
    }
    plugin_entries.sort();
    plugin_entries.hash(&mut hasher);

    let mut profile_entries = Vec::new();
    let prof_dir = profiles_dir.join(active_profile);
    if let Ok(rd) = fs::read_dir(&prof_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Ok(meta) = fs::metadata(&p) {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    profile_entries.push((
                        entry.file_name().to_string_lossy().to_string(),
                        meta.len(),
                        mtime,
                    ));
                }
            }
        }
    }
    profile_entries.sort();
    profile_entries.hash(&mut hasher);

    hasher.finish()
}

/// Scans `plugins/*/plugin.json` and returns valid manifests paired with their plugin directory.
pub fn scan_installed_manifests(plugins_dir: &Path) -> Vec<(PathBuf, PluginManifest)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(plugins_dir) else {
        return out;
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    dirs.sort();

    for dir in dirs {
        let mf_path = dir.join("plugin.json");
        let Ok(raw) = fs::read_to_string(&mf_path) else {
            continue;
        };
        match serde_json::from_str::<PluginManifest>(&raw) {
            Ok(mut mf) => {
                mf.id = mf.id.trim().to_string();
                if validate_safe_slug(&mf.id, "plugin id").is_err() {
                    tracing::warn!("skipping invalid plugin manifest id in {:?}", mf_path);
                    continue;
                }
                if mf.name.trim().is_empty() {
                    mf.name = mf.id.clone();
                }
                out.push((dir, mf));
            }
            Err(err) => {
                tracing::warn!("failed to parse {:?}: {}", mf_path, err);
            }
        }
    }
    out
}

pub fn list_profile_sets(profiles_dir: &Path, active_profile: &str) -> Vec<String> {
    let mut set = HashSet::new();
    set.insert("default".to_string());
    if !active_profile.trim().is_empty() {
        set.insert(active_profile.trim().to_string());
    }
    if let Ok(rd) = fs::read_dir(profiles_dir) {
        for entry in rd.flatten() {
            if entry.path().is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    if validate_profile_set(name).is_ok() {
                        set.insert(name.to_string());
                    }
                }
            }
        }
    }
    let mut list: Vec<String> = set.into_iter().collect();
    list.sort();
    list
}

pub fn profile_file_path(profiles_dir: &Path, profile_set: &str, app_id: &str) -> PathBuf {
    profiles_dir.join(profile_set).join(format!("{app_id}.json"))
}

pub fn load_plugin_profile(profiles_dir: &Path, profile_set: &str, app_id: &str) -> Option<PluginProfile> {
    let path = profile_file_path(profiles_dir, profile_set, app_id);
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<PluginProfile>(&raw).ok()
}

pub fn save_plugin_profile(
    profiles_dir: &Path,
    profile_set: &str,
    app_id: &str,
    profile: &PluginProfile,
) -> std::io::Result<PathBuf> {
    let dir = profiles_dir.join(profile_set);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{app_id}.json"));
    let body = serde_json::to_string_pretty(profile)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, format!("{body}\n"))?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn merge_settings(
    schema: &[SettingSchemaField],
    overrides: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for field in schema {
        if !field.default.is_null() {
            map.insert(field.key.clone(), field.default.clone());
        }
    }
    for (k, v) in overrides {
        map.insert(k.clone(), v.clone());
    }
    serde_json::Value::Object(map)
}

fn resolve_rel_path(base: &Path, rel: &str) -> String {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        trimmed.to_string()
    } else {
        base.join(p).to_string_lossy().to_string()
    }
}

fn resolve_entry_cmd(plugin_dir: &Path, cmd: &str) -> String {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return trimmed.to_string();
    }
    let candidate = plugin_dir.join(p);
    if candidate.exists() {
        candidate.to_string_lossy().to_string()
    } else {
        trimmed.to_string()
    }
}

/// Resolves all visible plugins across three sources:
/// 1. Installed `plugins/<id>/plugin.json` (highest priority)
/// 2. Legacy `phone-hub.json` `plugins[]` entries
/// 3. Ephemeral live WebSocket plugins connected without local registration
pub fn resolve_all_plugins(
    cfg: &HubConfig,
    config_path: &Path,
    live_meta: &HashMap<String, EphemeralPluginMeta>,
    badges: &HashMap<String, u32>,
) -> Vec<ResolvedPlugin> {
    let plugins_dir = cfg.resolve_plugins_dir(config_path);
    let profiles_dir = cfg.resolve_profiles_dir(config_path);
    let active_profile = cfg.effective_active_profile();

    let mut by_id: BTreeMap<String, ResolvedPlugin> = BTreeMap::new();

    // 1. Installed manifests in `plugins/`
    for (dir, mf) in scan_installed_manifests(&plugins_dir) {
        let saved_profile = load_plugin_profile(&profiles_dir, &active_profile, &mf.id);
        let profile = saved_profile.unwrap_or_default();
        let prof_path = profile_file_path(&profiles_dir, &active_profile, &mf.id);

        let live = live_meta.get(&mf.id);
        let caps = live
            .map(|l| mf.capabilities.merge_with(l.capabilities))
            .unwrap_or(mf.capabilities);
        let effective_settings = merge_settings(&mf.settings_schema, &profile.settings);

        let name = profile
            .name_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&mf.name)
            .to_string();
        let subtitle = profile
            .subtitle_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&mf.subtitle)
            .to_string();
        let accent = profile
            .accent_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&mf.accent)
            .to_string();

        let (launch_cmd, launch_args, launch_cwd) = if let Some(ov) = profile
            .launch_cmd_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            (ov.trim().to_string(), Vec::new(), dir.to_string_lossy().to_string())
        } else {
            let cmd = resolve_entry_cmd(&dir, &mf.entry.cmd);
            let cwd = if mf.entry.cwd.trim().is_empty() || mf.entry.cwd.trim() == "." {
                dir.to_string_lossy().to_string()
            } else {
                resolve_rel_path(&dir, &mf.entry.cwd)
            };
            (cmd, mf.entry.args.clone(), cwd)
        };

        let icon_path = resolve_rel_path(&dir, &mf.icon);
        let shm_name = live
            .and_then(|l| l.shm_name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| mf.effective_shm_name());

        by_id.insert(
            mf.id.clone(),
            ResolvedPlugin {
                id: mf.id.clone(),
                source: PluginSource::Installed,
                version: mf.version.clone(),
                name,
                subtitle,
                accent,
                icon_path,
                shm_name,
                launch_cmd,
                launch_args,
                launch_login_args: mf.entry.login_args.clone(),
                launch_cwd,
                plugin_dir: Some(dir.to_string_lossy().to_string()),
                profile_path: Some(prof_path.to_string_lossy().to_string()),
                enabled: profile.enabled,
                sort_order: profile.sort_order,
                capabilities: caps,
                settings_schema: mf.settings_schema.clone(),
                profile,
                effective_settings,
                connected: live.is_some(),
                badge_count: badges.get(&mf.id).copied().unwrap_or(0),
            },
        );
    }

    // 2. Legacy `phone-hub.json` inline entries (only if not superseded by `plugins/<id>/`)
    for (idx, p) in cfg.plugins.iter().enumerate() {
        let id = p.id.trim();
        if id.is_empty() || id == "music" || by_id.contains_key(id) {
            continue;
        }
        let saved_profile = load_plugin_profile(&profiles_dir, &active_profile, id);
        let profile = saved_profile.unwrap_or_else(|| PluginProfile {
            enabled: p.enabled,
            sort_order: idx as i32,
            ..PluginProfile::default()
        });
        let prof_path = profile_file_path(&profiles_dir, &active_profile, id);
        let live = live_meta.get(id);
        let caps = live.map(|l| l.capabilities).unwrap_or_default();
        let effective_settings = serde_json::Value::Object(profile.settings.clone());

        let name = profile
            .name_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&p.name)
            .to_string();
        let subtitle = profile
            .subtitle_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&p.subtitle)
            .to_string();
        let accent = profile
            .accent_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&p.accent)
            .to_string();
        let launch_cmd = profile
            .launch_cmd_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&p.launch_cmd)
            .to_string();
        let shm_name = live
            .and_then(|l| l.shm_name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| p.effective_shm_name());

        by_id.insert(
            id.to_string(),
            ResolvedPlugin {
                id: id.to_string(),
                source: PluginSource::LegacyConfig,
                version: "legacy".into(),
                name,
                subtitle,
                accent,
                icon_path: p.icon_path.clone(),
                shm_name,
                launch_cmd,
                launch_args: Vec::new(),
                launch_login_args: Vec::new(),
                launch_cwd: String::new(),
                plugin_dir: None,
                profile_path: Some(prof_path.to_string_lossy().to_string()),
                enabled: profile.enabled,
                sort_order: profile.sort_order,
                capabilities: caps,
                settings_schema: Vec::new(),
                profile,
                effective_settings,
                connected: live.is_some(),
                badge_count: badges.get(id).copied().unwrap_or(0),
            },
        );
    }

    // 3. Ephemeral live WebSocket plugins (zero-registration dynamic attach)
    for (id, live) in live_meta {
        if id == "music" || by_id.contains_key(id) {
            continue;
        }
        let name = live
            .display_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| id.clone());
        let subtitle = live
            .subtitle
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "动态直连插件".into());
        let accent = live
            .accent
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "#06b6d4".into());
        let shm_name = live
            .shm_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!(r"Local\LarpPhoneApp_{id}"));

        by_id.insert(
            id.clone(),
            ResolvedPlugin {
                id: id.clone(),
                source: PluginSource::Ephemeral,
                version: "live".into(),
                name,
                subtitle,
                accent,
                icon_path: String::new(),
                shm_name,
                launch_cmd: String::new(),
                launch_args: Vec::new(),
                launch_login_args: Vec::new(),
                launch_cwd: String::new(),
                plugin_dir: None,
                profile_path: None,
                enabled: true,
                sort_order: 900,
                capabilities: live.capabilities,
                settings_schema: Vec::new(),
                profile: PluginProfile::default(),
                effective_settings: serde_json::json!({}),
                connected: true,
                badge_count: badges.get(id).copied().unwrap_or(0),
            },
        );
    }

    let mut list: Vec<ResolvedPlugin> = by_id.into_values().collect();
    list.sort_by(|a, b| a.sort_order.cmp(&b.sort_order).then_with(|| a.id.cmp(&b.id)));
    list
}

/// Installs or upgrades a `.lpp` (standard ZIP) plugin archive into `plugins/<id>/`.
/// Existing user profiles under `profiles/` are strictly preserved.
pub fn install_lpp_bytes(
    bytes: &[u8],
    plugins_dir: &Path,
    profiles_dir: &Path,
    active_profile: &str,
) -> Result<PluginManifest, String> {
    let cursor = Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|e| format!("无法打开 .lpp 压缩包: {e}"))?;

    // Locate plugin.json (either at root or inside a single top-level directory)
    let mut manifest_entry_idx: Option<usize> = None;
    let mut strip_prefix: Option<PathBuf> = None;

    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| format!("读取压缩条目失败: {e}"))?;
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!("压缩包包含非法路径: {}", entry.name()));
        };
        let comps: Vec<Component<'_>> = rel.components().collect();
        if comps.len() == 1 && rel.file_name().and_then(|s| s.to_str()) == Some("plugin.json") {
            manifest_entry_idx = Some(i);
            strip_prefix = None;
            break;
        }
        if comps.len() == 2 && rel.file_name().and_then(|s| s.to_str()) == Some("plugin.json") {
            if manifest_entry_idx.is_none() {
                manifest_entry_idx = Some(i);
                strip_prefix = rel.parent().map(|p| p.to_path_buf());
            }
        }
    }

    let mf_idx = manifest_entry_idx.ok_or_else(|| "压缩包根目录缺少 plugin.json 清单".to_string())?;
    let mut manifest: PluginManifest = {
        let mut mf_file = archive.by_index(mf_idx).map_err(|e| format!("读取 plugin.json 失败: {e}"))?;
        let mut raw = String::new();
        mf_file
            .read_to_string(&mut raw)
            .map_err(|e| format!("读取 plugin.json 文本失败: {e}"))?;
        serde_json::from_str(&raw).map_err(|e| format!("解析 plugin.json 失败: {e}"))?
    };

    manifest.id = validate_safe_slug(&manifest.id, "plugin.json id")?;
    if manifest.min_hub_protocol > HUB_PROTOCOL_VERSION {
        return Err(format!(
            "插件要求 Hub 协议版本 v{}，当前 Hub 版本为 v{}",
            manifest.min_hub_protocol, HUB_PROTOCOL_VERSION
        ));
    }
    if manifest.name.trim().is_empty() {
        manifest.name = manifest.id.clone();
    }

    fs::create_dir_all(plugins_dir).map_err(|e| format!("创建 plugins 目录失败: {e}"))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let staging_dir = plugins_dir.join(format!(".staging_{}_{}", manifest.id, nonce));
    fs::create_dir_all(&staging_dir).map_err(|e| format!("创建临时解压目录失败: {e}"))?;

    let extract_res = (|| -> Result<(), String> {
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| format!("解压条目失败: {e}"))?;
            let Some(enclosed) = entry.enclosed_name() else {
                return Err(format!("拒绝危险路径（Zip-Slip）: {}", entry.name()));
            };
            let rel_path = if let Some(ref prefix) = strip_prefix {
                match enclosed.strip_prefix(prefix) {
                    Ok(stripped) => stripped.to_path_buf(),
                    Err(_) => continue,
                }
            } else {
                enclosed
            };
            if rel_path.as_os_str().is_empty() {
                continue;
            }
            let out_path = staging_dir.join(&rel_path);
            if entry.is_dir() {
                fs::create_dir_all(&out_path).map_err(|e| format!("创建目录失败 {:?}: {e}", out_path))?;
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("创建父目录失败 {:?}: {e}", parent))?;
                }
                let mut out_file =
                    fs::File::create(&out_path).map_err(|e| format!("写入文件失败 {:?}: {e}", out_path))?;
                let mut buf = Vec::new();
                entry
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("读取条目数据失败: {e}"))?;
                out_file
                    .write_all(&buf)
                    .map_err(|e| format!("写盘失败 {:?}: {e}", out_path))?;
            }
        }
        Ok(())
    })();

    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    let final_dir = plugins_dir.join(&manifest.id);
    let backup_dir = plugins_dir.join(format!(".backup_{}_{}", manifest.id, nonce));
    let had_existing = final_dir.exists();
    if had_existing {
        fs::rename(&final_dir, &backup_dir)
            .map_err(|e| format!("备份旧版插件目录失败（请先关闭正在运行的该插件）: {e}"))?;
    }

    if let Err(err) = fs::rename(&staging_dir, &final_dir) {
        if had_existing {
            let _ = fs::rename(&backup_dir, &final_dir);
        }
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(format!("替换插件目录失败: {err}"));
    }
    if had_existing {
        // Preserve plugin-local runtime user directories (`data/`, `roms/`, including symlinks/junctions)
        // across `.lpp` upgrades so self-contained plugin data is never wiped.
        for preserved in ["data", "roms"] {
            let old_sub = backup_dir.join(preserved);
            if fs::symlink_metadata(&old_sub).is_ok() {
                let new_sub = final_dir.join(preserved);
                if let Ok(meta) = fs::symlink_metadata(&new_sub) {
                    if meta.file_type().is_symlink() {
                        let _ = fs::remove_dir(&new_sub).or_else(|_| fs::remove_file(&new_sub));
                    } else if meta.is_dir() {
                        let _ = fs::remove_dir_all(&new_sub);
                    } else {
                        let _ = fs::remove_file(&new_sub);
                    }
                }
                if let Err(err) = fs::rename(&old_sub, &new_sub) {
                    tracing::warn!(
                        "failed to preserve plugin subdir {:?} -> {:?}: {}",
                        old_sub,
                        new_sub,
                        err
                    );
                }
            }
        }
        let _ = fs::remove_dir_all(&backup_dir);
    }

    // Create default profile file only if none exists yet (preserve user settings on upgrade)
    let prof_path = profile_file_path(profiles_dir, active_profile, &manifest.id);
    if !prof_path.exists() {
        let _ = save_plugin_profile(profiles_dir, active_profile, &manifest.id, &PluginProfile::default());
    }

    Ok(manifest)
}

/// Installs a `.lpp` package from a local file path or `http(s)://` URL (with optional SHA-256 verification).
pub fn install_lpp_from_path_or_url(
    source: &str,
    plugins_dir: &Path,
    profiles_dir: &Path,
    active_profile: &str,
    expected_sha256: Option<&str>,
) -> Result<PluginManifest, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("安装源路径或 URL 不能为空".into());
    }

    let bytes = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        download_url_bytes(trimmed)?
    } else {
        fs::read(trimmed).map_err(|e| format!("读取本地安装包失败 ({trimmed}): {e}"))?
    };

    if let Some(exp) = expected_sha256.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(exp) {
            return Err(format!("SHA-256 校验失败: 期望 {exp}，实际 {actual}"));
        }
    }

    install_lpp_bytes(&bytes, plugins_dir, profiles_dir, active_profile)
}

/// Registers an external desktop app as a manifest-only Link plugin under `plugins/<id>/plugin.json`.
pub fn create_link_plugin(
    plugins_dir: &Path,
    profiles_dir: &Path,
    active_profile: &str,
    mut manifest: PluginManifest,
) -> Result<PluginManifest, String> {
    manifest.id = validate_safe_slug(&manifest.id, "plugin id")?;
    if manifest.name.trim().is_empty() {
        manifest.name = manifest.id.clone();
    }
    let dir = plugins_dir.join(&manifest.id);
    fs::create_dir_all(&dir).map_err(|e| format!("创建插件目录失败: {e}"))?;
    let body = serde_json::to_string_pretty(&manifest).map_err(|e| format!("序列化清单失败: {e}"))?;
    let mf_path = dir.join("plugin.json");
    let tmp = mf_path.with_extension("json.tmp");
    fs::write(&tmp, format!("{body}\n")).map_err(|e| format!("写入 plugin.json 失败: {e}"))?;
    fs::rename(&tmp, &mf_path).map_err(|e| format!("保存 plugin.json 失败: {e}"))?;

    let prof_path = profile_file_path(profiles_dir, active_profile, &manifest.id);
    if !prof_path.exists() {
        let _ = save_plugin_profile(profiles_dir, active_profile, &manifest.id, &PluginProfile::default());
    }
    Ok(manifest)
}

/// Removes an installed plugin directory under `plugins/<id>/` while preserving user profiles.
pub fn remove_installed_plugin(plugins_dir: &Path, id: &str) -> Result<(), String> {
    let clean_id = validate_safe_slug(id, "plugin id")?;
    let dir = plugins_dir.join(&clean_id);
    if !dir.exists() {
        return Err(format!("未找到已安装的插件目录: {clean_id}"));
    }
    fs::remove_dir_all(&dir).map_err(|e| format!("删除插件目录失败（请先关闭运行中的插件）: {e}"))
}

/// Fetches a static remote (or local file) `registry.json` catalog.
pub fn fetch_registry(url: &str) -> Result<Vec<RegistryEntry>, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        download_url_bytes(trimmed)?
    } else {
        fs::read(trimmed).map_err(|e| format!("读取本地插件目录文件失败 ({trimmed}): {e}"))?
    };
    serde_json::from_slice::<Vec<RegistryEntry>>(&bytes)
        .map_err(|e| format!("解析插件目录 registry.json 失败: {e}"))
}

fn download_url_bytes(url: &str) -> Result<Vec<u8>, String> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = std::env::temp_dir().join(format!("phone_hub_dl_{nonce}.tmp"));
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-fsSL",
        "--max-time",
        "60",
        "-o",
        &tmp_path.to_string_lossy(),
        url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output().map_err(|e| format!("调用 curl.exe 下载失败: {e}"))?;
    if !output.status.success() {
        let _ = fs::remove_file(&tmp_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("下载失败 ({url}): {}", stderr.trim()));
    }
    let bytes = fs::read(&tmp_path).map_err(|e| format!("读取下载缓存失败: {e}"))?;
    let _ = fs::remove_file(&tmp_path);
    Ok(bytes)
}

/// Pure-Rust SHA-256 implementation (zero extra crate dependencies) for `.lpp` package verification.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn make_test_lpp(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default();
            for (name, data) in files {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn sha256_matches_standard_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn lpp_install_upgrade_preserves_user_profile_and_merges_schema() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("phone_hub_test_{nonce}"));
        let cfg_path = root.join("phone-hub.json");
        let plugins_dir = root.join("plugins");
        let profiles_dir = root.join("profiles");

        let manifest_v1 = serde_json::json!({
            "schema_version": 1,
            "id": "gb-emu",
            "version": "1.0.0",
            "name": "GB Emulator",
            "subtitle": "Handheld",
            "accent": "#8b5cf6",
            "capabilities": { "disable_hold_exit": true },
            "settings_schema": [
                { "key": "rom_dir", "label": "ROMs", "type": "path", "default": "C:\\ROMs" },
                { "key": "volume", "label": "Volume", "type": "number", "default": 80 }
            ]
        });
        let lpp_v1 = make_test_lpp(&[
            ("plugin.json", manifest_v1.to_string().as_bytes()),
            ("README.txt", b"v1"),
        ]);

        let installed = install_lpp_bytes(&lpp_v1, &plugins_dir, &profiles_dir, "default").unwrap();
        assert_eq!(installed.id, "gb-emu");
        assert_eq!(installed.version, "1.0.0");

        // User edits profile and creates plugin-local runtime data & roms
        let mut user_prof = PluginProfile::default();
        user_prof.settings.insert("volume".into(), serde_json::json!(45));
        save_plugin_profile(&profiles_dir, "default", "gb-emu", &user_prof).unwrap();
        let data_dir = plugins_dir.join("gb-emu").join("data");
        let roms_dir = plugins_dir.join("gb-emu").join("roms");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&roms_dir).unwrap();
        fs::write(data_dir.join("state.bin"), b"user-state").unwrap();
        fs::write(roms_dir.join("emerald.gba"), b"rom-bytes").unwrap();

        // Upgrade plugin to v2.0.0 -> user profile AND plugin-local data/roms must remain intact
        let manifest_v2 = serde_json::json!({
            "schema_version": 1,
            "id": "gb-emu",
            "version": "2.0.0",
            "name": "GB Emulator Pro",
            "capabilities": { "disable_hold_exit": true },
            "settings_schema": [
                { "key": "rom_dir", "label": "ROMs", "type": "path", "default": "C:\\ROMs" },
                { "key": "volume", "label": "Volume", "type": "number", "default": 80 }
            ]
        });
        let lpp_v2 = make_test_lpp(&[
            ("gb-emu-pkg/plugin.json", manifest_v2.to_string().as_bytes()),
            ("gb-emu-pkg/README.txt", b"v2"),
            ("gb-emu-pkg/roms/PUT_GBA_ROMS_HERE.txt", b"placeholder"),
        ]);
        let upgraded = install_lpp_bytes(&lpp_v2, &plugins_dir, &profiles_dir, "default").unwrap();
        assert_eq!(upgraded.version, "2.0.0");
        assert_eq!(fs::read_to_string(plugins_dir.join("gb-emu").join("README.txt")).unwrap(), "v2");
        assert_eq!(fs::read(plugins_dir.join("gb-emu").join("data").join("state.bin")).unwrap(), b"user-state");
        assert_eq!(fs::read(plugins_dir.join("gb-emu").join("roms").join("emerald.gba")).unwrap(), b"rom-bytes");

        // Resolve all plugins including an ephemeral WS plugin
        let cfg = HubConfig::default();
        let mut live = HashMap::new();
        live.insert(
            "ephem".to_string(),
            EphemeralPluginMeta {
                display_name: Some("Live Dev".into()),
                subtitle: Some("Hot Attach".into()),
                accent: Some("#10b981".into()),
                shm_name: None,
                capabilities: PluginCapabilities {
                    background_audio: true,
                    ..Default::default()
                },
            },
        );
        let resolved = resolve_all_plugins(&cfg, &cfg_path, &live, &HashMap::new());
        assert_eq!(resolved.len(), 2);

        let gb = resolved.iter().find(|p| p.id == "gb-emu").unwrap();
        assert_eq!(gb.source, PluginSource::Installed);
        assert_eq!(gb.version, "2.0.0");
        assert_eq!(gb.effective_settings["rom_dir"], "C:\\ROMs");
        assert_eq!(gb.effective_settings["volume"], 45);
        assert!(gb.capabilities.disable_hold_exit);

        let ep = resolved.iter().find(|p| p.id == "ephem").unwrap();
        assert_eq!(ep.source, PluginSource::Ephemeral);
        assert!(ep.connected);
        assert!(ep.capabilities.background_audio);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_zip_slip_archive() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("phone_hub_zipslip_{nonce}"));
        let lpp = make_test_lpp(&[
            ("plugin.json", br#"{"id":"evil","name":"Evil"}"#),
            ("../escape.txt", b"nope"),
        ]);
        let res = install_lpp_bytes(&lpp, &root.join("plugins"), &root.join("profiles"), "default");
        assert!(res.is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
