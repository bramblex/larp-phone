use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog,
    IFileOpenDialog, IShellItem, IShellLinkW, KF_FLAG_DEFAULT, SHCreateItemFromParsingName,
    SHGetKnownFolderPath, SIGDN_FILESYSPATH, SLGP_RAWPATH, ShellLink,
};
use windows::core::{HSTRING, Interface, PCWSTR, PWSTR};

const SHORTCUT_FILE_NAME: &str = "Grand Theft Auto VI.lnk";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutStatus {
    Missing,
    Matches,
    PointsElsewhere(String),
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

pub fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Applies Win11/Win10 dark title bar + Leonida dark caption color (`#0c0a14`) so the native frame matches WebView2.
pub fn apply_dark_window_frame(hwnd_raw: isize) {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attr: u32,
            val: *const core::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    let dark: i32 = 1;
    // COLORREF is 0x00BBGGRR for #0c0a14 -> R=0x0c, G=0x0a, B=0x14
    let caption_rgb: u32 = 0x0014_0A0C;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd_raw,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd_raw,
            DWMWA_CAPTION_COLOR,
            (&caption_rgb as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// Applies the embedded resource icon (#1, gta6.ico) to the window title bar and taskbar button.
pub fn apply_embedded_window_icon(hwnd_raw: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{
        ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, LoadImageW, SendMessageW,
        WM_SETICON,
    };
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return;
        };
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        if let Ok(big) = LoadImageW(
            Some(hinst.into()),
            PCWSTR(1usize as *const u16),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        ) {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(big.0 as isize)),
            );
        }
        if let Ok(small) = LoadImageW(
            Some(hinst.into()),
            PCWSTR(1usize as *const u16),
            IMAGE_ICON,
            16,
            16,
            LR_SHARED,
        ) {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(small.0 as isize)),
            );
        }
    }
}

/// Opens the native Windows folder picker dialog (zero console window, zero PowerShell).
pub fn pick_folder_dialog(
    owner_hwnd: isize,
    title: &str,
    initial_dir: Option<&Path>,
) -> Option<PathBuf> {
    let _com = ComGuard::init_sta();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut opts = dialog.GetOptions().ok()?;
        opts |= FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
        let _ = dialog.SetOptions(opts);
        let title_h = HSTRING::from(title);
        let _ = dialog.SetTitle(&title_h);

        if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
            let dir_h = HSTRING::from(dir.as_os_str());
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&dir_h, None) {
                let _ = dialog.SetFolder(&item);
            }
        }

        let owner = HWND(owner_hwnd as *mut core::ffi::c_void);
        if dialog.Show(Some(owner)).is_err() {
            return None;
        }
        let result: IShellItem = dialog.GetResult().ok()?;
        let pwstr: PWSTR = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path_str = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
        path_str.map(PathBuf::from)
    }
}

/// Resolves the user's real Desktop directory via `FOLDERID_Desktop` (handles moved/OneDrive Desktop).
pub fn desktop_dir() -> Option<PathBuf> {
    let _com = ComGuard::init_sta();
    unsafe {
        let pwstr = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None).ok()?;
        let path_str = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
        path_str.map(PathBuf::from)
    }
}

pub fn desktop_shortcut_path() -> Option<PathBuf> {
    desktop_dir().map(|d| d.join(SHORTCUT_FILE_NAME))
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn normalize_cmp_path(p: &Path) -> String {
    let raw = std::fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .to_string();
    raw.strip_prefix(r"\\?\")
        .unwrap_or(&raw)
        .replace('/', "\\")
        .to_ascii_lowercase()
}

/// Checks whether `<Desktop>\Grand Theft Auto VI.lnk` exists and points to `target_exe`.
pub fn check_desktop_shortcut(target_exe: &Path) -> ShortcutStatus {
    let Some(lnk_path) = desktop_shortcut_path() else {
        return ShortcutStatus::Missing;
    };
    if !lnk_path.is_file() {
        return ShortcutStatus::Missing;
    }
    let _com = ComGuard::init_sta();
    unsafe {
        let Ok(link): Result<IShellLinkW, _> =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
        else {
            return ShortcutStatus::Missing;
        };
        let Ok(pf): Result<IPersistFile, _> = link.cast() else {
            return ShortcutStatus::Missing;
        };
        let lnk_w = to_wide_null(lnk_path.as_os_str());
        if pf.Load(PCWSTR(lnk_w.as_ptr()), STGM_READ).is_err() {
            return ShortcutStatus::PointsElsewhere("(无法读取)".into());
        }
        let mut buf = [0u16; 1024];
        if link
            .GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .is_err()
        {
            return ShortcutStatus::PointsElsewhere("(空目标)".into());
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let existing = String::from_utf16_lossy(&buf[..len]);
        if existing.trim().is_empty() {
            return ShortcutStatus::PointsElsewhere("(空目标)".into());
        }
        if normalize_cmp_path(Path::new(&existing)) == normalize_cmp_path(target_exe) {
            ShortcutStatus::Matches
        } else {
            ShortcutStatus::PointsElsewhere(existing)
        }
    }
}

/// Creates or overwrites `<Desktop>\Grand Theft Auto VI.lnk` pointing directly to `Launcher.exe`
/// (zero `.vbs`, zero `.cmd`, zero console window).
pub fn create_desktop_shortcut(
    target_exe: &Path,
    work_dir: &Path,
    icon_path: &Path,
    description: &str,
    is_zh: bool,
) -> Result<PathBuf, String> {
    let lnk_path = desktop_shortcut_path().ok_or_else(|| {
        if is_zh { "无法定位系统桌面目录" } else { "Failed to locate Desktop folder" }.to_string()
    })?;
    let _com = ComGuard::init_sta();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| {
            if is_zh { format!("创建 ShellLink COM 对象失败: {e}") } else { format!("Failed to create ShellLink COM object: {e}") }
        })?;

        let target_w = to_wide_null(target_exe.as_os_str());
        link.SetPath(PCWSTR(target_w.as_ptr())).map_err(|e| {
            if is_zh { format!("设置快捷方式目标失败: {e}") } else { format!("Failed to set shortcut target: {e}") }
        })?;

        let work_w = to_wide_null(work_dir.as_os_str());
        link.SetWorkingDirectory(PCWSTR(work_w.as_ptr())).map_err(|e| {
            if is_zh { format!("设置工作目录失败: {e}") } else { format!("Failed to set working directory: {e}") }
        })?;

        let desc_h = HSTRING::from(description);
        let _ = link.SetDescription(&desc_h);

        let icon_w = to_wide_null(icon_path.as_os_str());
        let _ = link.SetIconLocation(PCWSTR(icon_w.as_ptr()), 0);

        let pf: IPersistFile = link.cast().map_err(|e| {
            if is_zh { format!("获取 IPersistFile 失败: {e}") } else { format!("Failed to query IPersistFile: {e}") }
        })?;
        let lnk_w = to_wide_null(lnk_path.as_os_str());
        pf.Save(PCWSTR(lnk_w.as_ptr()), true).map_err(|e| {
            if is_zh { format!("写入桌面快捷方式失败: {e}") } else { format!("Failed to save desktop shortcut: {e}") }
        })?;
    }
    Ok(lnk_path)
}

/// Returns true if any process with executable name `exe_name` (case-insensitive) is running.
pub fn is_process_running(exe_name: &str) -> bool {
    let needle = exe_name.to_ascii_lowercase();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_ascii_lowercase();
                if name == needle {
                    found = true;
                    break;
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}
