use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use larp_phone_protocol::{
    AppCapabilities, AppManifest, AppProfile, AppRuntime, AppSource, PHONE_PROTOCOL_VERSION,
    RegistryEntry, SettingSchemaField,
};
use zip::ZipArchive;

use crate::config::{PhoneConfig, ResolvedApp};

/// Live control-pipe connection metadata for ephemeral/connected Vice Phone Apps.
#[derive(Clone, Debug, Default)]
pub struct EphemeralAppMeta {
    pub display_name: Option<String>,
    pub subtitle: Option<String>,
    pub accent: Option<String>,
    pub capabilities: AppCapabilities,
}

pub fn validate_safe_slug(raw: &str, label: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 64 {
        return Err(format!("{label} 不能为空且长度需 <= 64"));
    }
    if s == "." || s == ".." || s == "music" || s == "settings" || s == "os" || s == "manager" {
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

/// Computes a lightweight fingerprint of `apps/*/app.json` and `profiles/<set>/*.json`
/// without holding Windows directory handles.
pub fn compute_workspace_fingerprint(apps_dir: &Path, profiles_dir: &Path, active_profile: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    active_profile.hash(&mut hasher);

    let mut app_entries = Vec::new();
    if let Ok(rd) = fs::read_dir(apps_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let mf = p.join("app.json");
                if let Ok(meta) = fs::metadata(&mf) {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    app_entries.push((
                        entry.file_name().to_string_lossy().to_string(),
                        meta.len(),
                        mtime,
                    ));
                }
            }
        }
    }
    app_entries.sort();
    app_entries.hash(&mut hasher);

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

/// Scans `apps/*/app.json` and returns valid manifests paired with their app directory.
pub fn scan_installed_manifests(apps_dir: &Path) -> Vec<(PathBuf, AppManifest)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(apps_dir) else {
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
        let mf_path = dir.join("app.json");
        let Ok(raw) = fs::read_to_string(&mf_path) else {
            continue;
        };
        match serde_json::from_str::<AppManifest>(&raw) {
            Ok(mut mf) => {
                mf.id = mf.id.trim().to_string();
                if validate_safe_slug(&mf.id, "app id").is_err() {
                    tracing::warn!("skipping invalid app.json id in {:?}", mf_path);
                    continue;
                }
                if mf.schema_version == 0 || mf.schema_version > 1 {
                    tracing::warn!(
                        "skipping app '{}' in {:?}: unsupported schema_version {}",
                        mf.id,
                        mf_path,
                        mf.schema_version
                    );
                    continue;
                }
                if mf.runtime == AppRuntime::Webapp && mf.webapp.is_none() {
                    tracing::warn!(
                        "skipping app '{}' in {:?}: default runtime is webapp but `webapp` block is missing (declare `\"runtime\": \"native\"` for native apps)",
                        mf.id,
                        mf_path
                    );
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

pub fn load_app_profile(profiles_dir: &Path, profile_set: &str, app_id: &str) -> Option<AppProfile> {
    let path = profile_file_path(profiles_dir, profile_set, app_id);
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<AppProfile>(&raw).ok()
}

pub fn save_app_profile(
    profiles_dir: &Path,
    profile_set: &str,
    app_id: &str,
    profile: &AppProfile,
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

/// Persists explicit desktop ordering by assigning `sort_order = (idx + 1) * 10`
/// to each app profile in the active profile set while preserving all other profile fields.
pub fn save_apps_order(
    profiles_dir: &Path,
    profile_set: &str,
    ordered_ids: &[String],
) -> Result<usize, String> {
    let mut updated = 0usize;
    let mut seen = HashSet::new();
    for raw_id in ordered_ids {
        let clean = validate_safe_slug(raw_id, "app id")?;
        if !seen.insert(clean.clone()) {
            continue;
        }
        updated += 1;
        let mut prof = load_app_profile(profiles_dir, profile_set, &clean).unwrap_or_default();
        prof.sort_order = (updated as i32) * 10;
        save_app_profile(profiles_dir, profile_set, &clean, &prof)
            .map_err(|e| format!("保存应用 {clean} 排序失败: {e}"))?;
    }
    Ok(updated)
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

fn resolve_entry_cmd(app_dir: &Path, cmd: &str) -> String {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return trimmed.to_string();
    }
    let candidate = app_dir.join(p);
    if candidate.exists() {
        candidate.to_string_lossy().to_string()
    } else {
        trimmed.to_string()
    }
}

/// Resolves all visible Vice Phone Apps across:
/// 1. Installed `apps/<id>/app.json` (default `runtime = webapp`, explicit `runtime = native`)
/// 2. Ephemeral live `LarpPhoneCtrl` apps connected without local installation
pub fn resolve_all_apps(
    cfg: &PhoneConfig,
    config_path: &Path,
    live_meta: &HashMap<String, EphemeralAppMeta>,
    badges: &HashMap<String, u32>,
) -> Vec<ResolvedApp> {
    let apps_dir = cfg.resolve_apps_dir(config_path);
    let profiles_dir = cfg.resolve_profiles_dir(config_path);
    let active_profile = cfg.effective_active_profile();
    let self_exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "larp-phone.exe".into());

    let mut by_id: BTreeMap<String, ResolvedApp> = BTreeMap::new();

    for (dir, mf) in scan_installed_manifests(&apps_dir) {
        let profile = load_app_profile(&profiles_dir, &active_profile, &mf.id).unwrap_or_default();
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

        let manifest_path_str = dir.join("app.json").to_string_lossy().to_string();
        let has_login = mf.has_login();

        let (launch_cmd, launch_args, launch_login_args, launch_cwd) = if let Some(ov) = profile
            .launch_cmd_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            (
                ov.trim().to_string(),
                Vec::new(),
                Vec::new(),
                dir.to_string_lossy().to_string(),
            )
        } else {
            match mf.runtime {
                AppRuntime::Webapp => {
                    let phone_args = vec![
                        "webapp-host".to_string(),
                        "--manifest".to_string(),
                        manifest_path_str.clone(),
                        "--mode".to_string(),
                        "phone".to_string(),
                    ];
                    let login_args = if has_login {
                        vec![
                            "webapp-host".to_string(),
                            "--manifest".to_string(),
                            manifest_path_str,
                            "--mode".to_string(),
                            "login".to_string(),
                        ]
                    } else {
                        Vec::new()
                    };
                    (
                        self_exe.clone(),
                        phone_args,
                        login_args,
                        dir.to_string_lossy().to_string(),
                    )
                }
                AppRuntime::Native => {
                    let cmd = resolve_entry_cmd(&dir, &mf.entry.cmd);
                    let cwd = if mf.entry.cwd.trim().is_empty() || mf.entry.cwd.trim() == "." {
                        dir.to_string_lossy().to_string()
                    } else {
                        resolve_rel_path(&dir, &mf.entry.cwd)
                    };
                    (cmd, mf.entry.args.clone(), mf.entry.login_args.clone(), cwd)
                }
            }
        };

        let icon_path = resolve_rel_path(&dir, &mf.icon);

        by_id.insert(
            mf.id.clone(),
            ResolvedApp {
                id: mf.id.clone(),
                source: AppSource::Installed,
                runtime: mf.runtime,
                version: mf.version.clone(),
                name,
                subtitle,
                accent,
                icon_path,
                has_login,
                launch_cmd,
                launch_args,
                launch_login_args,
                launch_cwd,
                launch_env: if mf.runtime == AppRuntime::Native {
                    mf.entry.env.clone()
                } else {
                    BTreeMap::new()
                },
                app_dir: Some(dir.to_string_lossy().to_string()),
                profile_path: Some(prof_path.to_string_lossy().to_string()),
                webapp: mf.webapp.clone(),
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
            .unwrap_or_else(|| "动态直连应用".into());
        let accent = live
            .accent
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "#06b6d4".into());

        by_id.insert(
            id.clone(),
            ResolvedApp {
                id: id.clone(),
                source: AppSource::Ephemeral,
                runtime: AppRuntime::Native,
                version: "live".into(),
                name,
                subtitle,
                accent,
                icon_path: String::new(),
                has_login: false,
                launch_cmd: String::new(),
                launch_args: Vec::new(),
                launch_login_args: Vec::new(),
                launch_cwd: String::new(),
                launch_env: BTreeMap::new(),
                app_dir: None,
                profile_path: None,
                webapp: None,
                enabled: true,
                sort_order: 900,
                capabilities: live.capabilities,
                settings_schema: Vec::new(),
                profile: AppProfile::default(),
                effective_settings: serde_json::json!({}),
                connected: true,
                badge_count: badges.get(id).copied().unwrap_or(0),
            },
        );
    }

    let mut list: Vec<ResolvedApp> = by_id.into_values().collect();
    list.sort_by(|a, b| a.sort_order.cmp(&b.sort_order).then_with(|| a.id.cmp(&b.id)));
    list
}

/// Installs or upgrades a `.lpa` (standard ZIP) app archive into `apps/<id>/`.
/// Atomically preserves `apps/<id>/data/`, `apps/<id>/roms/` (including junctions/symlinks), and `profiles/`.
pub fn install_lpa_bytes(
    bytes: &[u8],
    apps_dir: &Path,
    profiles_dir: &Path,
    active_profile: &str,
) -> Result<AppManifest, String> {
    let cursor = Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|e| format!("无法打开 .lpa 压缩包: {e}"))?;

    let mut manifest_entry_idx: Option<usize> = None;
    let mut strip_prefix: Option<PathBuf> = None;

    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| format!("读取压缩条目失败: {e}"))?;
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!("压缩包包含非法路径: {}", entry.name()));
        };
        let comps: Vec<Component<'_>> = rel.components().collect();
        if comps.len() == 1 && rel.file_name().and_then(|s| s.to_str()) == Some("app.json") {
            manifest_entry_idx = Some(i);
            strip_prefix = None;
            break;
        }
        if comps.len() == 2 && rel.file_name().and_then(|s| s.to_str()) == Some("app.json") {
            if manifest_entry_idx.is_none() {
                manifest_entry_idx = Some(i);
                strip_prefix = rel.parent().map(|p| p.to_path_buf());
            }
        }
    }

    let mf_idx = manifest_entry_idx.ok_or_else(|| "压缩包根目录缺少 app.json 清单".to_string())?;
    let mut manifest: AppManifest = {
        let mut mf_file = archive.by_index(mf_idx).map_err(|e| format!("读取 app.json 失败: {e}"))?;
        let mut raw = String::new();
        mf_file
            .read_to_string(&mut raw)
            .map_err(|e| format!("读取 app.json 文本失败: {e}"))?;
        serde_json::from_str(&raw).map_err(|e| format!("解析 app.json 失败: {e}"))?
    };

    manifest.id = validate_safe_slug(&manifest.id, "app.json id")?;
    if manifest.schema_version == 0 || manifest.schema_version > 1 {
        return Err(format!(
            "不支持的 app.json schema_version={}（当前宿主仅支持 v1）",
            manifest.schema_version
        ));
    }
    if manifest.min_phone_protocol > PHONE_PROTOCOL_VERSION {
        return Err(format!(
            "应用要求 Vice Phone 协议版本 v{}，当前宿主版本为 v{}",
            manifest.min_phone_protocol, PHONE_PROTOCOL_VERSION
        ));
    }
    if manifest.runtime == AppRuntime::Webapp && manifest.webapp.is_none() {
        return Err("默认 runtime 为 webapp，app.json 必须包含 `webapp` 配置块（原生应用请显式声明 `\"runtime\": \"native\"`）".into());
    }
    if manifest.name.trim().is_empty() {
        manifest.name = manifest.id.clone();
    }

    fs::create_dir_all(apps_dir).map_err(|e| format!("创建 apps 目录失败: {e}"))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let staging_dir = apps_dir.join(format!(".staging_{}_{}", manifest.id, nonce));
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

    let final_dir = apps_dir.join(&manifest.id);
    let backup_dir = apps_dir.join(format!(".backup_{}_{}", manifest.id, nonce));
    let had_existing = final_dir.exists();
    if had_existing {
        fs::rename(&final_dir, &backup_dir)
            .map_err(|e| format!("备份旧版应用目录失败（请先关闭正在运行的该应用）: {e}"))?;
    }

    if let Err(err) = fs::rename(&staging_dir, &final_dir) {
        if had_existing {
            let _ = fs::rename(&backup_dir, &final_dir);
        }
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(format!("替换应用目录失败: {err}"));
    }
    if had_existing {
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
                    tracing::warn!("failed to preserve app subdir {:?} -> {:?}: {}", old_sub, new_sub, err);
                }
            }
        }
        let _ = fs::remove_dir_all(&backup_dir);
    }

    let prof_path = profile_file_path(profiles_dir, active_profile, &manifest.id);
    if !prof_path.exists() {
        let _ = save_app_profile(profiles_dir, active_profile, &manifest.id, &AppProfile::default());
    }

    Ok(manifest)
}

pub fn install_lpa_from_path_or_url(
    source: &str,
    apps_dir: &Path,
    profiles_dir: &Path,
    active_profile: &str,
    expected_sha256: Option<&str>,
) -> Result<AppManifest, String> {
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

    install_lpa_bytes(&bytes, apps_dir, profiles_dir, active_profile)
}

pub fn remove_installed_app(apps_dir: &Path, id: &str) -> Result<(), String> {
    let clean_id = validate_safe_slug(id, "app id")?;
    let dir = apps_dir.join(&clean_id);
    if !dir.exists() {
        return Err(format!("未找到已安装的应用目录: {clean_id}"));
    }
    fs::remove_dir_all(&dir).map_err(|e| format!("删除应用目录失败（请先关闭运行中的应用）: {e}"))
}

pub fn fetch_registry(url: &str) -> Result<Vec<RegistryEntry>, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        download_url_bytes(trimmed)?
    } else {
        fs::read(trimmed).map_err(|e| format!("读取本地应用商店清单失败 ({trimmed}): {e}"))?
    };
    let raw_items = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes)
        .map_err(|e| format!("解析应用商店 registry.json 失败: {e}"))?;
    let mut entries = Vec::with_capacity(raw_items.len());
    for (idx, item) in raw_items.into_iter().enumerate() {
        match serde_json::from_value::<RegistryEntry>(item) {
            Ok(entry) => {
                if entry.min_phone_protocol > PHONE_PROTOCOL_VERSION {
                    tracing::info!(
                        "skipping registry entry '{}' requiring protocol v{} (host v{})",
                        entry.id,
                        entry.min_phone_protocol,
                        PHONE_PROTOCOL_VERSION
                    );
                    continue;
                }
                entries.push(entry);
            }
            Err(err) => {
                tracing::warn!("skipping incompatible registry.json entry #{}: {}", idx, err);
            }
        }
    }
    Ok(entries)
}

fn download_url_bytes(url: &str) -> Result<Vec<u8>, String> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = std::env::temp_dir().join(format!("larp_phone_dl_{nonce}.tmp"));
    let mut cmd = Command::new("curl.exe");
    cmd.args(["-fsSL", "--max-time", "60", "-o", &tmp_path.to_string_lossy(), url]);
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
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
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

    fn make_test_lpa(files: &[(&str, &[u8])]) -> Vec<u8> {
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
    fn lpa_install_upgrade_preserves_data_roms_and_resolves_default_webapp() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("larp_phone_app_test_{nonce}"));
        let cfg_path = root.join("larp-phone.json");
        let apps_dir = root.join("apps");
        let profiles_dir = root.join("profiles");

        let web_mf = serde_json::json!({
            "schema_version": 1,
            "id": "demo-web",
            "version": "1.0.0",
            "name": "Demo WebApp",
            "webapp": { "static_dir": "www", "url": "/index.html", "login_url": "/settings" },
            "settings_schema": [{ "key": "volume", "label": "Volume", "type": "number", "default": 50 }]
        });
        let lpa_v1 = make_test_lpa(&[
            ("app.json", web_mf.to_string().as_bytes()),
            ("www/index.html", b"<h1>v1</h1>"),
        ]);
        let installed = install_lpa_bytes(&lpa_v1, &apps_dir, &profiles_dir, "default").unwrap();
        assert_eq!(installed.runtime, AppRuntime::Webapp);
        assert!(installed.has_login());

        fs::create_dir_all(apps_dir.join("demo-web").join("data")).unwrap();
        fs::write(apps_dir.join("demo-web").join("data").join("session.db"), b"keep-me").unwrap();

        let web_mf_v2 = serde_json::json!({
            "schema_version": 1,
            "id": "demo-web",
            "version": "2.0.0",
            "name": "Demo WebApp v2",
            "webapp": { "static_dir": "www", "url": "/index.html" }
        });
        let lpa_v2 = make_test_lpa(&[
            ("app.json", web_mf_v2.to_string().as_bytes()),
            ("www/index.html", b"<h1>v2</h1>"),
        ]);
        let upgraded = install_lpa_bytes(&lpa_v2, &apps_dir, &profiles_dir, "default").unwrap();
        assert_eq!(upgraded.version, "2.0.0");
        assert_eq!(
            fs::read(apps_dir.join("demo-web").join("data").join("session.db")).unwrap(),
            b"keep-me"
        );

        let cfg = PhoneConfig::default();
        let resolved = resolve_all_apps(&cfg, &cfg_path, &HashMap::new(), &HashMap::new());
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].runtime, AppRuntime::Webapp);
        assert_eq!(resolved[0].launch_args[0], "webapp-host");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_default_webapp_missing_webapp_block_and_zip_slip() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("larp_phone_reject_{nonce}"));

        let bad_default = make_test_lpa(&[("app.json", br#"{"id":"broken","name":"Broken"}"#)]);
        assert!(install_lpa_bytes(&bad_default, &root.join("apps"), &root.join("profiles"), "default").is_err());

        let zip_slip = make_test_lpa(&[
            ("app.json", br#"{"id":"evil","runtime":"native","name":"Evil"}"#),
            ("../escape.txt", b"nope"),
        ]);
        assert!(install_lpa_bytes(&zip_slip, &root.join("apps"), &root.join("profiles"), "default").is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
