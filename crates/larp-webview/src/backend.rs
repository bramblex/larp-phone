use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use larp_phone_protocol::{
    LOCALE_ZH_CN, WebAppBackendSpec, app_virtual_origin, detect_system_locale, render_template,
    resolve_ui_locale,
};

fn is_zh_locale() -> bool {
    let loc = std::env::var("LARP_PHONE_LOCALE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| resolve_ui_locale(&s))
        .unwrap_or_else(detect_system_locale);
    loc == LOCALE_ZH_CN
}

fn append_backend_log(log_path: &Path, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "[larp-webview] {line}");
    }
}

fn is_usable_executable(p: &Path) -> bool {
    let Ok(meta) = fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    // Skip zero-byte WindowsApps Store redirect stubs (e.g. WindowsApps\python.exe)
    let lower = p.to_string_lossy().to_ascii_lowercase();
    if lower.contains("\\microsoft\\windowsapps\\") && meta.len() == 0 {
        return false;
    }
    true
}

fn search_in_path(cmd: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let has_ext = Path::new(cmd).extension().is_some();
    for dir in std::env::split_paths(&path_var) {
        if has_ext {
            let cand = dir.join(cmd);
            if is_usable_executable(&cand) {
                return Some(cand);
            }
        } else {
            for ext in ["exe", "cmd", "bat"] {
                let cand = dir.join(format!("{cmd}.{ext}"));
                if is_usable_executable(&cand) {
                    return Some(cand);
                }
            }
            let cand = dir.join(cmd);
            if is_usable_executable(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

fn find_newest_child_exe(parent: &Path, rel_inside_child: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(parent)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs.into_iter().rev() {
        let cand = dir.join(rel_inside_child);
        if is_usable_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn find_well_known_node() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(fnm_dir) = std::env::var("FNM_DIR") {
        candidates.push(PathBuf::from(&fnm_dir).join("aliases").join("default").join("node.exe"));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let ap = PathBuf::from(&appdata);
        candidates.push(ap.join("fnm").join("aliases").join("default").join("node.exe"));
        if let Some(p) = find_newest_child_exe(&ap.join("fnm").join("node-versions"), r"installation\node.exe") {
            candidates.push(p);
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let lp = PathBuf::from(&local);
        candidates.push(lp.join("fnm").join("aliases").join("default").join("node.exe"));
        if let Some(p) = find_newest_child_exe(&lp.join("fnm").join("node-versions"), r"installation\node.exe") {
            candidates.push(p);
        }
        candidates.push(lp.join("Volta").join("bin").join("node.exe"));
    }
    if let Ok(nvm_sym) = std::env::var("NVM_SYMLINK") {
        candidates.push(PathBuf::from(nvm_sym).join("node.exe"));
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        let hp = PathBuf::from(&home);
        candidates.push(hp.join(".fnm").join("aliases").join("default").join("node.exe"));
        if let Some(p) = find_newest_child_exe(&hp.join(".fnm").join("node-versions"), r"installation\node.exe") {
            candidates.push(p);
        }
        candidates.push(hp.join(".volta").join("bin").join("node.exe"));
        candidates.push(hp.join("scoop").join("shims").join("node.exe"));
        candidates.push(hp.join("scoop").join("apps").join("nodejs").join("current").join("node.exe"));
        candidates.push(hp.join("scoop").join("apps").join("nodejs-lts").join("current").join("node.exe"));
    }
    candidates.push(PathBuf::from(r"C:\Program Files\nodejs\node.exe"));
    candidates.push(PathBuf::from(r"C:\Program Files (x86)\nodejs\node.exe"));
    if let Ok(appdata) = std::env::var("APPDATA") {
        if let Some(p) = find_newest_child_exe(&PathBuf::from(appdata).join("nvm"), "node.exe") {
            candidates.push(p);
        }
    }
    candidates.into_iter().find(|p| is_usable_executable(p))
}

fn find_well_known_python() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let lp = PathBuf::from(&local);
        candidates.push(lp.join("Python").join("bin").join("python.exe"));
        if let Some(p) = find_newest_child_exe(&lp.join("Programs").join("Python"), "python.exe") {
            candidates.push(p);
        }
        if let Some(p) = find_newest_child_exe(&lp.join("uv").join("python"), "python.exe") {
            candidates.push(p);
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if let Some(p) = find_newest_child_exe(&PathBuf::from(appdata).join("uv").join("python"), "python.exe") {
            candidates.push(p);
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        let hp = PathBuf::from(&home);
        candidates.push(hp.join(".pyenv").join("pyenv-win").join("shims").join("python.exe"));
        candidates.push(hp.join("scoop").join("shims").join("python.exe"));
    }
    for root in [r"C:\Program Files", r"C:\"] {
        let rp = Path::new(root);
        if let Ok(rd) = fs::read_dir(rp) {
            let mut py_dirs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.to_ascii_lowercase().starts_with("python"))
                })
                .collect();
            py_dirs.sort();
            for d in py_dirs.into_iter().rev() {
                candidates.push(d.join("python.exe"));
            }
        }
    }
    candidates.into_iter().find(|p| is_usable_executable(p))
}

/// Resolves a backend command:
/// 1) absolute path, 2) relative file inside `app_dir`, 3) current `PATH`,
/// 4) common Windows version-manager / install paths for `node` & `python` (handles GUI launches without shell profile `PATH`, e.g. `fnm`/`nvm`/`volta`/`scoop`/`uv`).
pub fn resolve_backend_command(raw_cmd: &str, app_dir: &Path) -> String {
    let p = Path::new(raw_cmd);
    if p.is_absolute() {
        return raw_cmd.to_string();
    }
    let rel = app_dir.join(p);
    if is_usable_executable(&rel) {
        return rel.to_string_lossy().to_string();
    }
    if let Some(in_path) = search_in_path(raw_cmd) {
        return in_path.to_string_lossy().to_string();
    }
    let lower = raw_cmd.to_ascii_lowercase();
    let well_known = match lower.as_str() {
        "node" | "node.exe" => find_well_known_node(),
        "python" | "python3" | "python.exe" => find_well_known_python(),
        _ => None,
    };
    if let Some(found) = well_known {
        return found.to_string_lossy().to_string();
    }
    raw_cmd.to_string()
}
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct NestedJobObject {
    handle: HANDLE,
}

unsafe impl Send for NestedJobObject {}

impl NestedJobObject {
    fn new() -> Option<Self> {
        let handle = unsafe { CreateJobObjectW(None, None).ok()? };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .is_ok()
        };
        if !ok {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(Self { handle })
    }

    fn assign(&self, child: &Child) -> bool {
        let proc_handle = HANDLE(child.as_raw_handle());
        unsafe { AssignProcessToJobObject(self.handle, proc_handle).is_ok() }
    }

    fn terminate(&self) {
        unsafe {
            let _ = TerminateJobObject(self.handle, 0);
        }
    }
}

impl Drop for NestedJobObject {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = TerminateJobObject(self.handle, 0);
                let _ = CloseHandle(self.handle);
            }
            self.handle = HANDLE::default();
        }
    }
}

/// Supervises a managed local backend (`python` / `node` / bundled `.exe`) with nested Windows Job Object cleanup.
pub struct BackendSupervisor {
    port: u16,
    child: Child,
    job: Option<NestedJobObject>,
    log_path: PathBuf,
}

impl BackendSupervisor {
    pub fn start(
        spec: &WebAppBackendSpec,
        app_id: &str,
        app_dir: &Path,
        data_dir: &Path,
        profile_path: Option<&Path>,
        settings: &serde_json::Value,
        mode: &str,
    ) -> Result<Self, String> {
        let port = allocate_backend_port(spec.port, spec.port_fallback)?;
        let app_dir_str = app_dir.to_string_lossy().to_string();
        let data_dir_str = data_dir.to_string_lossy().to_string();

        let is_zh = is_zh_locale();
        let raw_cmd = spec.cmd.trim();
        if raw_cmd.is_empty() {
            return Err(if is_zh {
                "webapp.backend.cmd 不能为空"
            } else {
                "webapp.backend.cmd cannot be empty"
            }
            .into());
        }

        let cmd_exe = resolve_backend_command(raw_cmd, app_dir);

        let cwd = if spec.cwd.trim().is_empty() || spec.cwd.trim() == "." {
            app_dir.to_path_buf()
        } else {
            let p = Path::new(spec.cwd.trim());
            if p.is_absolute() { p.to_path_buf() } else { app_dir.join(p) }
        };

        let expanded_args: Vec<String> = spec
            .args
            .iter()
            .map(|a| render_template(a, settings, Some(port), &data_dir_str, &app_dir_str))
            .collect();

        let _ = fs::create_dir_all(data_dir);
        let log_path = data_dir.join("backend.log");
        let log_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
            .ok();

        let mut cmd = Command::new(&cmd_exe);
        cmd.args(&expanded_args)
            .current_dir(&cwd)
            .creation_flags(CREATE_NO_WINDOW)
            .env("LARP_BACKEND_HOST", "127.0.0.1")
            .env("LARP_BACKEND_PORT", port.to_string())
            .env("LARP_WEBAPP_ORIGIN", app_virtual_origin(app_id))
            .env("LARP_PHONE_APP_ID", app_id)
            .env("LARP_PHONE_APP_DIR", &app_dir_str)
            .env("LARP_PHONE_DATA_DIR", &data_dir_str)
            .env("LARP_PHONE_MODE", mode);

        // Prepend resolved interpreter's bin dir to child PATH so nested tools/DLLs resolve even from GUI launches.
        if let Some(bin_dir) = Path::new(&cmd_exe).parent().filter(|p| p.is_dir()) {
            let cur_path = std::env::var_os("PATH").unwrap_or_default();
            let mut dirs = vec![bin_dir.to_path_buf()];
            dirs.extend(std::env::split_paths(&cur_path));
            if let Ok(joined) = std::env::join_paths(dirs) {
                cmd.env("PATH", joined);
            }
        }

        if let Some(pp) = profile_path {
            cmd.env("LARP_PHONE_PROFILE_PATH", pp);
        }
        for (k, v) in &spec.env {
            let ev = render_template(v, settings, Some(port), &data_dir_str, &app_dir_str);
            cmd.env(k, ev);
        }

        if let Some(f) = log_file {
            if let Ok(f2) = f.try_clone() {
                cmd.stdout(Stdio::from(f));
                cmd.stderr(Stdio::from(f2));
            }
        } else {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }

        let child = cmd.spawn().map_err(|e| {
            append_backend_log(
                &log_path,
                &format!("spawn failed: cmd={cmd_exe:?} args={expanded_args:?} cwd={cwd:?} err={e}"),
            );
            if is_zh {
                format!("启动后端命令 `{cmd_exe}` 失败: {e}（日志: {}）", log_path.display())
            } else {
                format!("Failed to start backend `{cmd_exe}`: {e} (log: {})", log_path.display())
            }
        })?;

        let job = NestedJobObject::new();
        if let Some(ref j) = job {
            let _ = j.assign(&child);
        }

        let mut sup = Self {
            port,
            child,
            job,
            log_path,
        };

        let timeout = Duration::from_millis(spec.ready_timeout_ms.max(1_000));
        sup.wait_until_ready(&spec.ready_path, timeout)?;
        Ok(sup)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    fn wait_until_ready(&mut self, ready_path: &str, timeout: Duration) -> Result<(), String> {
        let is_zh = is_zh_locale();
        let deadline = Instant::now() + timeout;
        let path = ready_path.trim();
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                append_backend_log(&self.log_path, &format!("backend exited prematurely with {status}"));
                return Err(if is_zh {
                    format!("后端进程提前退出 ({status})，详见 {}", self.log_path.display())
                } else {
                    format!("Backend exited early ({status}), see {}", self.log_path.display())
                });
            }
            if probe_port_ready(self.port, path) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        append_backend_log(
            &self.log_path,
            &format!("readiness timeout after {} ms on 127.0.0.1:{}", timeout.as_millis(), self.port),
        );
        Err(if is_zh {
            format!(
                "后端在 {} ms 内未就绪 (127.0.0.1:{})，详见 {}",
                timeout.as_millis(),
                self.port,
                self.log_path.display()
            )
        } else {
            format!(
                "Backend not ready within {} ms (127.0.0.1:{}), see {}",
                timeout.as_millis(),
                self.port,
                self.log_path.display()
            )
        })
    }

    pub fn shutdown(&mut self) {
        if let Some(ref j) = self.job {
            j.terminate();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for BackendSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn allocate_backend_port(requested: u16, fallback: bool) -> Result<u16, String> {
    let is_zh = is_zh_locale();
    if requested == 0 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| {
            if is_zh { format!("无法分配空闲本地端口: {e}") } else { format!("Failed to allocate free local port: {e}") }
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| {
                if is_zh { format!("读取端口失败: {e}") } else { format!("Failed to read allocated port: {e}") }
            })?
            .port();
        drop(listener);
        return Ok(port);
    }

    match TcpListener::bind(("127.0.0.1", requested)) {
        Ok(listener) => {
            drop(listener);
            Ok(requested)
        }
        Err(_) if fallback => allocate_backend_port(0, false),
        Err(e) => Err(if is_zh {
            format!("指定后端端口 {requested} 已被占用 ({e})；可改用 port=0 或设置 port_fallback=true")
        } else {
            format!("Backend port {requested} is already in use ({e}); use port=0 or port_fallback=true")
        }),
    }
}

fn probe_port_ready(port: u16, ready_path: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().unwrap(),
        Duration::from_millis(250),
    ) else {
        return false;
    };
    if ready_path.is_empty() {
        return true;
    }
    let norm_path = if ready_path.starts_with('/') {
        ready_path.to_string()
    } else {
        format!("/{ready_path}")
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    let req = format!("GET {norm_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    matches!(stream.read(&mut buf), Ok(n) if n >= 12 && buf.starts_with(b"HTTP/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_free_port_and_handles_conflict_fallback() {
        let free = allocate_backend_port(0, false).expect("allocate free port");
        assert!(free > 0);

        let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let occ_port = occupied.local_addr().unwrap().port();
        assert!(allocate_backend_port(occ_port, false).is_err());

        let fb = allocate_backend_port(occ_port, true).expect("fallback to free port");
        assert_ne!(fb, occ_port);
        drop(occupied);
    }

    #[test]
    fn nested_job_kills_backend_child_on_drop() {
        let job = NestedJobObject::new().expect("create nested job");
        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping -n 20 127.0.0.1 >NUL"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn child");
        assert!(job.assign(&child));
        std::thread::sleep(Duration::from_millis(150));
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
        assert!(exited, "nested job must terminate backend process tree");
    }

    #[test]
    fn resolves_local_exe_and_well_known_node_without_shell_path() {
        let tmp = std::env::temp_dir().join("larp_backend_resolve_test");
        let _ = fs::create_dir_all(&tmp);
        let local_exe = tmp.join("my-backend.exe");
        fs::write(&local_exe, b"stub").unwrap();
        assert_eq!(
            resolve_backend_command("my-backend.exe", &tmp),
            local_exe.to_string_lossy()
        );
        let _ = fs::remove_dir_all(&tmp);

        if let Some(found) = find_well_known_node() {
            assert!(found.is_file(), "discovered node.exe must exist: {:?}", found);
        }
    }
}
