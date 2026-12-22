use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use larp_phone_protocol::{WebAppBackendSpec, app_virtual_origin, render_template};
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

        let raw_cmd = spec.cmd.trim();
        if raw_cmd.is_empty() {
            return Err("webapp.backend.cmd 不能为空".into());
        }

        // Resolve relative executable inside app_dir if it exists; otherwise invoke from PATH (e.g. `python`, `node`).
        let cmd_exe = {
            let p = Path::new(raw_cmd);
            if p.is_absolute() {
                raw_cmd.to_string()
            } else {
                let cand = app_dir.join(p);
                if cand.is_file() {
                    cand.to_string_lossy().to_string()
                } else {
                    raw_cmd.to_string()
                }
            }
        };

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
            format!("启动后端命令 `{cmd_exe}` 失败: {e}（日志: {}）", log_path.display())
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
        let deadline = Instant::now() + timeout;
        let path = ready_path.trim();
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(format!(
                    "后端进程提前退出 ({status})，详见 {}",
                    self.log_path.display()
                ));
            }
            if probe_port_ready(self.port, path) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        Err(format!(
            "后端在 {} ms 内未就绪 (127.0.0.1:{})，详见 {}",
            timeout.as_millis(),
            self.port,
            self.log_path.display()
        ))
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
    if requested == 0 {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("无法分配空闲本地端口: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("读取端口失败: {e}"))?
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
        Err(e) => Err(format!(
            "指定后端端口 {requested} 已被占用 ({e})；可改用 port=0 或设置 port_fallback=true"
        )),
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
}
