use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Pipes::PeekNamedPipe;

/// Single-endpoint multi-instance duplex Windows Named Pipe for all Vice Phone App control messages (NDJSON).
pub const DEFAULT_CTRL_PIPE: &str = r"\\.\pipe\LarpPhoneCtrl";

const WIN32_ERROR_PIPE_BUSY: i32 = 231;

/// Deadlock-free single-thread duplex NDJSON client for `\\.\pipe\LarpPhoneCtrl`.
/// Uses `PeekNamedPipe` before `ReadFile` so outbound writes and inbound reads never deadlock
/// on a synchronous Windows Named Pipe handle.
pub struct CtrlPipeClient {
    pipe_name: String,
    file: Option<File>,
    read_buf: Vec<u8>,
}

impl CtrlPipeClient {
    pub fn new(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
            file: None,
            read_buf: Vec::with_capacity(4096),
        }
    }

    pub fn from_env() -> Self {
        let pipe_name = std::env::var("LARP_PHONE_CTRL_PIPE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CTRL_PIPE.to_string());
        Self::new(pipe_name)
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn is_connected(&self) -> bool {
        self.file.is_some()
    }

    pub fn close(&mut self) {
        self.file = None;
        self.read_buf.clear();
    }

    /// Connects to `\\.\pipe\LarpPhoneCtrl` (retrying transient `ERROR_PIPE_BUSY`).
    pub fn connect(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_millis(600);
        let mut last_err = None;
        let f = loop {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.pipe_name)
            {
                Ok(file) => break file,
                Err(err) => {
                    let busy = err.raw_os_error() == Some(WIN32_ERROR_PIPE_BUSY)
                        || err.kind() == io::ErrorKind::WouldBlock;
                    if busy && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(25));
                        last_err = Some(err);
                        continue;
                    }
                    return Err(last_err.unwrap_or(err));
                }
            }
        };
        self.read_buf.clear();
        self.file = Some(f);
        Ok(())
    }

    /// Writes one newline-delimited JSON message (strips embedded newlines for framing safety).
    pub fn send_line(&mut self, json_line: &str) -> io::Result<()> {
        let Some(ref mut f) = self.file else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "ctrl pipe not connected"));
        };
        let clean = json_line.trim_end_matches(['\r', '\n']);
        let mut payload = Vec::with_capacity(clean.len() + 1);
        payload.extend_from_slice(clean.as_bytes());
        payload.push(b'\n');
        if let Err(err) = f.write_all(&payload) {
            self.close();
            return Err(err);
        }
        Ok(())
    }

    /// Non-blocking poll for all complete `\n`-delimited lines currently buffered in the kernel pipe.
    /// Returns `Err(BrokenPipe)` immediately if the server closed the connection.
    pub fn poll_lines(&mut self) -> io::Result<Vec<String>> {
        let Some(ref mut f) = self.file else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "ctrl pipe not connected"));
        };
        let handle = f.as_raw_handle() as HANDLE;
        let mut avail: u32 = 0;
        let ok = unsafe {
            PeekNamedPipe(
                handle,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut avail,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            self.close();
            return Err(err);
        }

        while avail > 0 {
            let to_read = (avail as usize).min(8192);
            let mut tmp = [0u8; 8192];
            match f.read(&mut tmp[..to_read]) {
                Ok(0) => {
                    self.close();
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "ctrl pipe EOF"));
                }
                Ok(n) => {
                    self.read_buf.extend_from_slice(&tmp[..n]);
                    avail = avail.saturating_sub(n as u32);
                }
                Err(err) => {
                    self.close();
                    return Err(err);
                }
            }
        }

        let mut lines = Vec::new();
        while let Some(pos) = self.read_buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.read_buf.drain(..=pos).collect();
            if let Ok(s) = std::str::from_utf8(&raw) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    lines.push(trimmed.to_string());
                }
            }
        }
        Ok(lines)
    }
}
