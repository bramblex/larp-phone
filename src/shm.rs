use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MapViewOfFile,
    OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile, VirtualQuery,
};

use crate::protocol::{
    FLAG_SEQLOCK, Lps1Header, LpstStatus, PIXEL_FORMAT_BGRA8, PIXEL_FORMAT_RGBA8, SHM_HEADER_SIZE,
    STATUS_SHM_SIZE,
};

fn to_wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Exclusive writer for the master `Local\LarpPhoneStreamFB` (`LPS1`) shared memory mapping.
///
/// Uses an atomic seqlock protocol (`FLAG_SEQLOCK`):
/// - Fixed header fields (`+0..+24`: magic, version, width, height, pixel_format, stride) are
///   written once on creation and never overwritten during streaming, preventing torn headers.
/// - `frame_seq` (`+24`, `AtomicU64`): `0` = idle, odd = write in progress, even (`>= 2`) = stable frame.
/// - `heartbeat_ms` (`+32`, `AtomicU64`) and `flags` (`+40`, `AtomicU32`) are updated atomically.
pub struct ShmWriter {
    handle: HANDLE,
    ptr: *mut u8,
    payload_bytes: usize,
    frame_seq: u64,
}

unsafe impl Send for ShmWriter {}

impl ShmWriter {
    pub fn create(name: &str, width: u32, height: u32) -> std::io::Result<Self> {
        let stride = width * 4;
        let payload_bytes = (stride as usize) * (height as usize);
        let total_bytes = SHM_HEADER_SIZE + payload_bytes;
        let wide = to_wide(name);
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                total_bytes as u32,
                wide.as_ptr(),
            )
        };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, total_bytes) };
        if mapped.Value.is_null() {
            unsafe { CloseHandle(handle) };
            return Err(std::io::Error::last_os_error());
        }
        let ptr = mapped.Value.cast::<u8>();
        // Initialize the immutable header fields (+0..+24) once, with frame_seq = 0.
        let init_hdr = Lps1Header {
            width,
            height,
            pixel_format: PIXEL_FORMAT_BGRA8,
            stride,
            frame_seq: 0,
            heartbeat_ms: 0,
            flags: FLAG_SEQLOCK,
        };
        let bytes = init_hdr.encode();
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, SHM_HEADER_SIZE);
        }
        fence(Ordering::Release);

        Ok(Self {
            handle,
            ptr,
            payload_bytes,
            frame_seq: 0,
        })
    }

    #[inline]
    fn seq_atomic(&self) -> &AtomicU64 {
        // SAFETY: `MapViewOfFile` is page-aligned; offset 24 is 8-byte aligned within the 64B header.
        unsafe { &*self.ptr.add(24).cast::<AtomicU64>() }
    }

    #[inline]
    fn heartbeat_atomic(&self) -> &AtomicU64 {
        // SAFETY: offset 32 is 8-byte aligned within the 64B header.
        unsafe { &*self.ptr.add(32).cast::<AtomicU64>() }
    }

    #[inline]
    fn flags_atomic(&self) -> &AtomicU32 {
        // SAFETY: offset 40 is 4-byte aligned within the 64B header.
        unsafe { &*self.ptr.add(40).cast::<AtomicU32>() }
    }

    /// Publishes an inactive/standby header (`frame_seq = 0`) with current heartbeat and flags.
    pub fn publish_idle(&mut self, heartbeat_ms: u64, flags: u32) {
        self.flags_atomic().store(flags | FLAG_SEQLOCK, Ordering::Relaxed);
        self.heartbeat_atomic().store(heartbeat_ms, Ordering::Relaxed);
        self.seq_atomic().store(0, Ordering::Release);
    }

    /// Publishes a BGRA8 frame (`width * height * 4` bytes) using atomic seqlock framing.
    pub fn publish_bgra(&mut self, pixels: &[u8], heartbeat_ms: u64, flags: u32) {
        if pixels.len() != self.payload_bytes {
            return;
        }
        let writing_seq = (self.frame_seq & !1).wrapping_add(1);
        let mut done_seq = writing_seq.wrapping_add(1);
        if done_seq == 0 {
            done_seq = 2;
        }

        // 1. Mark odd sequence before touching pixel buffer so concurrent readers keep previous frame.
        self.flags_atomic().store(flags | FLAG_SEQLOCK, Ordering::Relaxed);
        self.heartbeat_atomic().store(heartbeat_ms, Ordering::Relaxed);
        self.seq_atomic().store(writing_seq, Ordering::Release);
        fence(Ordering::SeqCst);

        // 2. Copy payload pixels.
        unsafe {
            ptr::copy_nonoverlapping(pixels.as_ptr(), self.ptr.add(SHM_HEADER_SIZE), self.payload_bytes);
        }

        // 3. Publish even sequence once pixels are complete.
        self.seq_atomic().store(done_seq, Ordering::Release);
        self.frame_seq = done_seq;
    }

    /// Updates only the heartbeat and flags atomically without touching pixels or immutable header fields.
    pub fn refresh_heartbeat(&mut self, heartbeat_ms: u64, flags: u32, active: bool) {
        self.flags_atomic().store(flags | FLAG_SEQLOCK, Ordering::Relaxed);
        self.heartbeat_atomic().store(heartbeat_ms, Ordering::Relaxed);
        if !active {
            self.seq_atomic().store(0, Ordering::Release);
        } else {
            fence(Ordering::Release);
        }
    }
}

impl Drop for ShmWriter {
    fn drop(&mut self) {
        self.publish_idle(0, 0);
        unsafe {
            UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.cast::<c_void>(),
            });
            CloseHandle(self.handle);
        }
    }
}

/// Read-only observer for `Local\LarpPhoneStatus` (`LPST`) written by `larp-gpu`.
pub struct StatusReader {
    name: String,
    handle: HANDLE,
    ptr: *const u8,
}

unsafe impl Send for StatusReader {}

impl StatusReader {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            handle: ptr::null_mut(),
            ptr: ptr::null(),
        }
    }

    fn ensure_open(&mut self) -> bool {
        if !self.ptr.is_null() {
            return true;
        }
        let wide = to_wide(&self.name);
        let handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, STATUS_SHM_SIZE) };
        if mapped.Value.is_null() {
            unsafe { CloseHandle(handle) };
            return false;
        }
        self.handle = handle;
        self.ptr = mapped.Value.cast::<u8>();
        true
    }

    pub fn close(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr as *mut c_void,
                });
            }
            self.ptr = ptr::null();
        }
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
            self.handle = ptr::null_mut();
        }
    }

    pub fn read(&mut self) -> Option<LpstStatus> {
        if !self.ensure_open() {
            return None;
        }
        let mut raw = [0u8; STATUS_SHM_SIZE];
        unsafe {
            ptr::copy_nonoverlapping(self.ptr, raw.as_mut_ptr(), STATUS_SHM_SIZE);
        }
        LpstStatus::decode(&raw)
    }
}

impl Drop for StatusReader {
    fn drop(&mut self) {
        self.close();
    }
}

/// Read-only reader for a plugin's dedicated `LPS1` shared memory mapping (`Local\LarpPhoneApp_<id>`).
/// Stages incoming frames in an internal scratch buffer so a torn read never corrupts the caller's
/// last valid frame buffer.
pub struct PluginShmReader {
    name: String,
    handle: HANDLE,
    ptr: *const u8,
    size: usize,
    last_seq: u64,
    scratch: Vec<u8>,
}

unsafe impl Send for PluginShmReader {}

impl PluginShmReader {
    pub fn new() -> Self {
        Self {
            name: String::new(),
            handle: ptr::null_mut(),
            ptr: ptr::null(),
            size: 0,
            last_seq: 0,
            scratch: Vec::new(),
        }
    }

    pub fn set_target(&mut self, shm_name: &str) {
        if self.name == shm_name {
            return;
        }
        self.close();
        self.name = shm_name.to_string();
    }

    pub fn close(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr as *mut c_void,
                });
            }
            self.ptr = ptr::null();
        }
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
            self.handle = ptr::null_mut();
        }
        self.size = 0;
        self.last_seq = 0;
    }

    fn ensure_open(&mut self) -> bool {
        if !self.ptr.is_null() {
            return true;
        }
        if self.name.is_empty() {
            return false;
        }
        let wide = to_wide(&self.name);
        let handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0) };
        if mapped.Value.is_null() {
            unsafe { CloseHandle(handle) };
            return false;
        }
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let q = unsafe {
            VirtualQuery(
                mapped.Value,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if q == 0 || mbi.RegionSize < SHM_HEADER_SIZE {
            unsafe {
                UnmapViewOfFile(mapped);
                CloseHandle(handle);
            }
            return false;
        }
        self.handle = handle;
        self.ptr = mapped.Value.cast::<u8>();
        self.size = mbi.RegionSize;
        self.last_seq = 0;
        true
    }

    /// Reads the latest frame into `dst_bgra` (`target_w * target_h * 4` BGRA8).
    /// Returns `Ok(true)` if a new verified frame was copied, `Ok(false)` if unchanged/mid-write/inactive,
    /// `Err(())` if closed/unmapped. On a torn read, `dst_bgra` is left untouched.
    pub fn read_frame(&mut self, dst_bgra: &mut [u8], target_w: u32, target_h: u32) -> Result<bool, ()> {
        if !self.ensure_open() {
            return Err(());
        }
        let mut hdr_raw = [0u8; SHM_HEADER_SIZE];
        unsafe {
            ptr::copy_nonoverlapping(self.ptr, hdr_raw.as_mut_ptr(), SHM_HEADER_SIZE);
        }
        let seq_before = unsafe { (&*self.ptr.add(24).cast::<AtomicU64>()).load(Ordering::Acquire) };
        hdr_raw[24..32].copy_from_slice(&seq_before.to_le_bytes());

        let Some(hdr) = Lps1Header::decode(&hdr_raw) else {
            return Ok(false);
        };
        if hdr.frame_seq == 0 {
            self.last_seq = 0;
            return Ok(false);
        }
        if (hdr.flags & FLAG_SEQLOCK) != 0 && (hdr.frame_seq & 1) != 0 {
            return Ok(false);
        }
        if hdr.frame_seq == self.last_seq {
            return Ok(false);
        }
        let stride = if hdr.stride > 0 { hdr.stride } else { hdr.width.saturating_mul(4) };
        let payload_len = (stride as usize).saturating_mul(hdr.height as usize);
        let expected_dst_len = (target_w as usize) * (target_h as usize) * 4;
        if hdr.width != target_w
            || hdr.height != target_h
            || dst_bgra.len() != expected_dst_len
            || SHM_HEADER_SIZE.saturating_add(payload_len) > self.size
        {
            return Ok(false);
        }

        self.scratch.resize(expected_dst_len, 0);
        let src_base = unsafe { self.ptr.add(SHM_HEADER_SIZE) };
        let row_bytes = (target_w as usize) * 4;
        let flip_y = (hdr.flags & crate::protocol::FLAG_FLIP_Y) != 0;

        for y in 0..(target_h as usize) {
            let src_y = if flip_y { (target_h as usize) - 1 - y } else { y };
            let src_row = unsafe { std::slice::from_raw_parts(src_base.add(src_y * (stride as usize)), row_bytes) };
            let dst_row = &mut self.scratch[y * row_bytes..(y + 1) * row_bytes];
            if hdr.pixel_format == PIXEL_FORMAT_BGRA8 {
                dst_row.copy_from_slice(src_row);
            } else if hdr.pixel_format == PIXEL_FORMAT_RGBA8 {
                for px in 0..(target_w as usize) {
                    let i = px * 4;
                    dst_row[i] = src_row[i + 2];
                    dst_row[i + 1] = src_row[i + 1];
                    dst_row[i + 2] = src_row[i];
                    dst_row[i + 3] = src_row[i + 3];
                }
            } else {
                return Ok(false);
            }
        }

        fence(Ordering::Acquire);
        let seq_after = unsafe { (&*self.ptr.add(24).cast::<AtomicU64>()).load(Ordering::Acquire) };
        if seq_after != hdr.frame_seq {
            return Ok(false);
        }
        dst_bgra.copy_from_slice(&self.scratch);
        self.last_seq = hdr.frame_seq;
        Ok(true)
    }

    #[allow(dead_code)]
    pub fn has_frame(&self) -> bool {
        self.last_seq > 0
    }
}

impl Drop for PluginShmReader {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn shm_writer_publishes_even_seqlock_frames_and_preserves_static_header() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let name = format!(r"Local\LarpPhoneSeqlockTest_{nonce}");
        let mut writer = ShmWriter::create(&name, 4, 4).expect("create shm writer");
        let mut reader = PluginShmReader::new();
        reader.set_target(&name);

        let frame1 = vec![0xAAu8; 4 * 4 * 4];
        writer.publish_bgra(&frame1, 100, 0);
        assert_eq!(writer.frame_seq, 2);

        let mut dst = vec![0u8; 4 * 4 * 4];
        assert_eq!(reader.read_frame(&mut dst, 4, 4), Ok(true));
        assert_eq!(dst, frame1);

        // Heartbeat refresh must not disturb pixels or sequence
        writer.refresh_heartbeat(200, 0, true);
        assert_eq!(reader.read_frame(&mut dst, 4, 4), Ok(false));

        // Second frame advances to even seq 4
        let frame2 = vec![0x55u8; 4 * 4 * 4];
        writer.publish_bgra(&frame2, 300, 0);
        assert_eq!(writer.frame_seq, 4);
        assert_eq!(reader.read_frame(&mut dst, 4, 4), Ok(true));
        assert_eq!(dst, frame2);
    }
}
