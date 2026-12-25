use std::fs::{self, OpenOptions};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use larp_phone_protocol::LOCALE_ZH_CN;

use crate::layout::{GAME_EXE_NAME, GameBackend, LauncherState, RuntimeLayout};
use crate::win_shell::is_process_running;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn is_any_game_running() -> Option<&'static str> {
    if is_process_running("larp.exe") {
        Some("larp.exe")
    } else if is_process_running("vodka.exe") {
        Some("vodka.exe")
    } else {
        None
    }
}

/// Launches the selected backend (`larp.exe` or `vodka.exe`, zero console window)
/// and attaches `larp-phone.exe --watch-pid <pid>`.
pub fn launch_game(layout: &RuntimeLayout, req: &LauncherState, locale: &str) -> Result<u32, String> {
    let is_zh = locale == LOCALE_ZH_CN;
    if let Some(running) = is_any_game_running() {
        return Err(if is_zh {
            format!("GTA VI ({running}) 已在运行中，请勿重复启动")
        } else {
            format!("GTA VI ({running}) is already running")
        });
    }

    let inst = layout.active_backend(&req.backend);
    let exe_name = inst.backend.exe_name();
    if !inst.exe.is_file() {
        return Err(if is_zh {
            format!("未找到核心程序 {exe_name}（预期位置：{}）", inst.exe.display())
        } else {
            format!("{exe_name} not found (expected at {})", inst.exe.display())
        });
    }

    let game_dir_raw = layout.read_game_dir(inst);
    if !RuntimeLayout::is_valid_game_dir(&game_dir_raw) {
        return Err(if is_zh {
            format!("请先选择包含 {GAME_EXE_NAME} 的 GTA VI 游戏目录")
        } else {
            format!("Select the GTA VI game folder containing {GAME_EXE_NAME} first")
        });
    }
    let game_exe = Path::new(&game_dir_raw).join(GAME_EXE_NAME);

    layout.save_state(req);

    let bin_dir = inst
        .exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| inst.dir.join("bin"));
    let cache_dir = inst.dir.join("cache");
    let data_dir = inst.dir.join("data");
    let logs_dir = inst.dir.join("logs");
    let _ = fs::create_dir_all(&cache_dir);
    let _ = fs::create_dir_all(&data_dir);
    let _ = fs::create_dir_all(&logs_dir);

    let opt = layout.read_options_ini(inst);
    let user_env = layout.read_user_env(inst);

    let mut cmd = Command::new(&inst.exe);
    cmd.current_dir(&inst.dir);

    // Clear inherited LARP_* variables for clean reproducible runs
    for (k, _) in std::env::vars() {
        if k.to_ascii_uppercase().starts_with("LARP_") {
            cmd.env_remove(&k);
        }
    }

    cmd.env("LARP_CACHE_DIR", &cache_dir)
        .env("LARP_DATA_DIR", &data_dir)
        .env("LARP_FRAME_RATE", &opt.frame_rate)
        .env("LARP_DLSS_PATH", bin_dir.join("dlss"))
        .env("LARP_FSR_PATH", bin_dir.join("fsr"))
        .env("LARP_DS_TRIGGERS", "1")
        .env("LARP_PROMPTS", "auto")
        .env("LARP_TRAINER", "1")
        .env("LARP_DISPLAY_MODE", "borderless")
        .env("LARP_DESCRIPTOR_STRIPES", "1")
        .env("LARP_PHONE", if req.enable_phone { "1" } else { "0" });

    if inst.backend == GameBackend::Vodka {
        let streamline_dir = bin_dir.join("streamline");
        if streamline_dir.is_dir() {
            cmd.env("LARP_STREAMLINE_DIR", &streamline_dir);
        }
        let mfg_dll = bin_dir.join("mfg").join("MFGUnlocker.dll");
        if mfg_dll.is_file() {
            cmd.env("LARP_MFG_UNLOCKER", &mfg_dll);
        }
    }

    let mut phone_enabled = req.enable_phone;
    for (k, v) in &user_env {
        match v {
            Some(val) => {
                if k.eq_ignore_ascii_case("LARP_PHONE") {
                    phone_enabled = val != "0";
                }
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }

    let preset = req.normalized_preset();
    cmd.arg("run").arg(&game_exe).arg("--execute");
    if preset == "series-s" {
        cmd.args(["--console", "series-s"]);
    }
    if opt.stream_budget != "default" {
        cmd.args(["--stream-budget", &opt.stream_budget]);
    }
    cmd.arg("--");
    if req.skip_intro {
        cmd.arg("-skipToIIS");
    }

    let log_path = logs_dir.join("play.log");
    if let Ok(log_file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
    {
        if let Ok(err_file) = log_file.try_clone() {
            cmd.stdout(Stdio::from(log_file)).stderr(Stdio::from(err_file));
        }
    }

    cmd.creation_flags(CREATE_NO_WINDOW);
    let child = cmd.spawn().map_err(|e| {
        if is_zh {
            format!("启动 {exe_name} 失败: {e}")
        } else {
            format!("Failed to launch {exe_name}: {e}")
        }
    })?;
    let host_pid = child.id();

    if phone_enabled && layout.phone_exe.is_file() {
        layout.ensure_phone_config();
        let mut phone_cmd = Command::new(&layout.phone_exe);
        phone_cmd
            .current_dir(&layout.phone_data_dir)
            .arg("--config")
            .arg(&layout.phone_config_path)
            .arg("--watch-pid")
            .arg(host_pid.to_string())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = phone_cmd.spawn();
    }

    Ok(host_pid)
}

/// Opens Vice Phone's built-in WebView2 Manager window (zero console window).
pub fn open_phone_manager(layout: &RuntimeLayout, locale: &str) -> Result<(), String> {
    let is_zh = locale == LOCALE_ZH_CN;
    if !layout.phone_exe.is_file() {
        return Err(if is_zh {
            format!("未找到 larp-phone.exe（预期位置：{}）", layout.phone_exe.display())
        } else {
            format!("larp-phone.exe not found (expected at {})", layout.phone_exe.display())
        });
    }
    layout.ensure_phone_config();
    let mut cmd = Command::new(&layout.phone_exe);
    cmd.current_dir(&layout.phone_data_dir)
        .arg("manager")
        .arg("--config")
        .arg(&layout.phone_config_path)
        .creation_flags(CREATE_NO_WINDOW);
    cmd.spawn().map_err(|e| {
        if is_zh {
            format!("打开 Vice Phone 管理窗口失败: {e}")
        } else {
            format!("Failed to open Vice Phone Manager: {e}")
        }
    })?;
    Ok(())
}
