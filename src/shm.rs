use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MapViewOfFile,
    OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile, VirtualQuery,
};

use crate::protocol::{
    FLAG_SEQLOCK, FLAG_TRIPLE_BUFFER, Lps1Header, LpstStatus, PIXEL_FORMAT_BGRA8, PIXEL_FORMAT_RGBA8,
    SHM_HEADER_SIZE, SLOT_NONE, STATUS_SHM_SIZE, TRIPLE_BUFFER_SLOTS,
};

fn to_wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Exclusive writer for the master `Local\LarpPhoneStreamFB` (`LPS1`) shared memory mapping.
///
/// Uses a standard **lock-free triple buffer** (`FLAG_TRIPLE_BUFFER`, 3 frame slots):
/// - Immutable header fields (`+0..+24`: magic, version, width, height, pixel_format, stride,
///   and `+44..+48`: `slot_stride`) are written once on creation and never overwritten.
/// - `+24` (`frame_seq: AtomicU64`): `0` = idle, `>= 1` = monotonic published frame number.
/// - `+32` (`heartbeat_ms: AtomicU64`) and `+40` (`flags: AtomicU32`): updated atomically.
/// - `+48` (`latest_slot: AtomicU32`): index `0..3` of the most recently completed frame slot.
/// - `+52` (`reading_slot: AtomicU32`): index `0..3` currently pinned by the reader (or `SLOT_NONE`).
///
/// On every frame, the writer picks the unique slot `s != latest_slot && s != reading_slot`,
/// writes pixels directly into that exclusively owned slot, then atomically flips `latest_slot`
/// and `frame_seq`. Zero mutexes, zero blocking, zero extra copies, zero tearing.
pub struct ShmWriter {
    handle: HANDLE,
    ptr: *mut u8,
    payload_bytes: usize,
    slot_stride: usize,
    latest_slot: u32,
    frame_seq: u64,
}

unsafe impl Send for ShmWriter {}

impl ShmWriter {
    pub fn create(name: &str, width: u32, height: u32) -> std::io::Result<Self> {
        let stride = width * 4;
        let payload_bytes = (stride as usize) * (height as usize);
        let slot_stride = (payload_bytes + 63) & !63;
        let total_bytes = SHM_HEADER_SIZE + slot_stride * TRIPLE_BUFFER_SLOTS;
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

        // Initialize immutable header fields once (+0..+24 and +44..+48), plus initial atomic control words.
        let mut hdr_bytes = Lps1Header {
            width,
            height,
            pixel_format: PIXEL_FORMAT_BGRA8,
            stride,
            frame_seq: 0,
            heartbeat_ms: 0,
            flags: FLAG_TRIPLE_BUFFER,
        }
        .encode();
        hdr_bytes[44..48].copy_from_slice(&(slot_stride as u32).to_le_bytes());
        hdr_bytes[48..52].copy_from_slice(&0u32.to_le_bytes());
        hdr_bytes[52..56].copy_from_slice(&SLOT_NONE.to_le_bytes());
        unsafe {
            ptr::copy_nonoverlapping(hdr_bytes.as_ptr(), ptr, SHM_HEADER_SIZE);
        }
        fence(Ordering::Release);

        Ok(Self {
            handle,
            ptr,
            payload_bytes,
            slot_stride,
            latest_slot: 0,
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

    #[inline]
    fn latest_slot_atomic(&self) -> &AtomicU32 {
        // SAFETY: offset 48 is 4-byte aligned within the 64B header.
        unsafe { &*self.ptr.add(48).cast::<AtomicU32>() }
    }

    #[inline]
    fn reading_slot_atomic(&self) -> &AtomicU32 {
        // SAFETY: offset 52 is 4-byte aligned within the 64B header.
        unsafe { &*self.ptr.add(52).cast::<AtomicU32>() }
    }

    /// Picks a free slot in `0..3` that is neither `latest_slot` nor `reading_slot`.
    #[inline]
    fn pick_write_slot(&self) -> u32 {
        fence(Ordering::SeqCst);
        let reading = self.reading_slot_atomic().load(Ordering::Acquire);
        for candidate in 0..(TRIPLE_BUFFER_SLOTS as u32) {
            if candidate != self.latest_slot && candidate != reading {
                return candidate;
            }
        }
        // Unreachable by pigeonhole principle (3 slots, at most 2 occupied).
        (self.latest_slot + 1) % (TRIPLE_BUFFER_SLOTS as u32)
    }

    /// Publishes an inactive/standby header (`frame_seq = 0`) with current heartbeat and flags.
    pub fn publish_idle(&mut self, heartbeat_ms: u64, flags: u32) {
        self.flags_atomic().store(flags | FLAG_TRIPLE_BUFFER, Ordering::Relaxed);
        self.heartbeat_atomic().store(heartbeat_ms, Ordering::Relaxed);
        self.seq_atomic().store(0, Ordering::Release);
    }

    /// Publishes a BGRA8 frame (`width * height * 4` bytes) into an idle triple-buffer slot
    /// and atomically flips `latest_slot` + `frame_seq`.
    pub fn publish_bgra(&mut self, pixels: &[u8], heartbeat_ms: u64, flags: u32) {
        if pixels.len() != self.payload_bytes {
            return;
        }
        let write_slot = self.pick_write_slot();
        let slot_offset = SHM_HEADER_SIZE + (write_slot as usize) * self.slot_stride;

        // 1. Copy pixels into the exclusively owned free slot.
        unsafe {
            ptr::copy_nonoverlapping(pixels.as_ptr(), self.ptr.add(slot_offset), self.payload_bytes);
        }

        // 2. Publish slot index and monotonic frame sequence with Release ordering.
        let next_seq = self.frame_seq.wrapping_add(1).max(1);
        self.flags_atomic().store(flags | FLAG_TRIPLE_BUFFER, Ordering::Relaxed);
        self.heartbeat_atomic().store(heartbeat_ms, Ordering::Relaxed);
        self.latest_slot_atomic().store(write_slot, Ordering::Release);
        self.seq_atomic().store(next_seq, Ordering::Release);
        self.latest_slot = write_slot;
        self.frame_seq = next_seq;
    }

    /// Updates only the heartbeat and flags atomically without touching pixels or immutable header fields.
    pub fn refresh_heartbeat(&mut self, heartbeat_ms: u64, flags: u32, active: bool) {
        self.flags_atomic().store(flags | FLAG_TRIPLE_BUFFER, Ordering::Relaxed);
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

/// Reader for a plugin's dedicated `LPS1` shared memory mapping (`Local\LarpPhoneApp_<id>`).
/// Supports both lock-free triple-buffered mappings (`FLAG_TRIPLE_BUFFER`, when opened read-write)
/// and legacy single-buffer mappings (staged in an internal scratch buffer so torn reads never
/// corrupt the caller's last valid frame buffer).
pub struct PluginShmReader {
    name: String,
    handle: HANDLE,
    ptr: *mut u8,
    writable: bool,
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
            ptr: ptr::null_mut(),
            writable: false,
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
                    Value: self.ptr.cast::<c_void>(),
                });
            }
            self.ptr = ptr::null_mut();
        }
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
            self.handle = ptr::null_mut();
        }
        self.writable = false;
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
        let mut writable = true;
        let mut handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr()) };
        if handle.is_null() {
            writable = false;
            handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
        }
        if handle.is_null() {
            return false;
        }
        let access = if writable { FILE_MAP_ALL_ACCESS } else { FILE_MAP_READ };
        let mapped = unsafe { MapViewOfFile(handle, access, 0, 0, 0) };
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
        self.writable = writable;
        self.size = mbi.RegionSize;
        self.last_seq = 0;
        true
    }

    /// Reads the latest frame into `dst_bgra` (`target_w * target_h * 4` BGRA8).
    /// Returns `Ok(true)` if a new verified frame was copied, `Ok(false)` if unchanged/mid-write/inactive,
    /// `Err(())` if closed/unmapped.
    pub fn read_frame(&mut self, dst_bgra: &mut [u8], target_w: u32, target_h: u32) -> Result<bool, ()> {
        if !self.ensure_open() {
            return Err(());
        }
        let mut hdr_raw = [0u8; SHM_HEADER_SIZE];
        unsafe {
            ptr::copy_nonoverlapping(self.ptr, hdr_raw.as_mut_ptr(), 24);
            let seq = (&*self.ptr.add(24).cast::<AtomicU64>()).load(Ordering::Acquire);
            let hb = (&*self.ptr.add(32).cast::<AtomicU64>()).load(Ordering::Acquire);
            let flags = (&*self.ptr.add(40).cast::<AtomicU32>()).load(Ordering::Acquire);
            hdr_raw[24..32].copy_from_slice(&seq.to_le_bytes());
            hdr_raw[32..40].copy_from_slice(&hb.to_le_bytes());
            hdr_raw[40..44].copy_from_slice(&flags.to_le_bytes());
        }

        let Some(hdr) = Lps1Header::decode(&hdr_raw) else {
            return Ok(false);
        };
        if hdr.frame_seq == 0 {
            self.last_seq = 0;
            return Ok(false);
        }

        let stride = if hdr.stride > 0 { hdr.stride } else { hdr.width.saturating_mul(4) };
        let payload_len = (stride as usize).saturating_mul(hdr.height as usize);
        let expected_dst_len = (target_w as usize) * (target_h as usize) * 4;
        if hdr.width != target_w || hdr.height != target_h || dst_bgra.len() != expected_dst_len {
            return Ok(false);
        }

        let row_bytes = (target_w as usize) * 4;
        let flip_y = (hdr.flags & crate::protocol::FLAG_FLIP_Y) != 0;

        // Lock-free triple-buffer path: pin `latest_slot` via `reading_slot`, read directly, unpin.
        if (hdr.flags & FLAG_TRIPLE_BUFFER) != 0 && self.writable {
            let slot_stride = unsafe { ptr::read_volatile(self.ptr.add(44).cast::<u32>()) } as usize;
            let needed = SHM_HEADER_SIZE.saturating_add(slot_stride.saturating_mul(TRIPLE_BUFFER_SLOTS));
            if slot_stride < payload_len || needed > self.size {
                return Ok(false);
            }
            let latest_atomic = unsafe { &*self.ptr.add(48).cast::<AtomicU32>() };
            let reading_atomic = unsafe { &*self.ptr.add(52).cast::<AtomicU32>() };
            let seq_atomic = unsafe { &*self.ptr.add(24).cast::<AtomicU64>() };

            let mut pinned_slot = SLOT_NONE;
            for _ in 0..4 {
                let cand = latest_atomic.load(Ordering::Acquire);
                if cand >= TRIPLE_BUFFER_SLOTS as u32 {
                    reading_atomic.store(SLOT_NONE, Ordering::Release);
                    return Ok(false);
                }
                reading_atomic.store(cand, Ordering::SeqCst);
                if latest_atomic.load(Ordering::Acquire) == cand {
                    pinned_slot = cand;
                    break;
                }
            }
            if pinned_slot == SLOT_NONE {
                reading_atomic.store(SLOT_NONE, Ordering::Release);
                return Ok(false);
            }
            let seq_pinned = seq_atomic.load(Ordering::Acquire);
            if seq_pinned == 0 || seq_pinned == self.last_seq {
                reading_atomic.store(SLOT_NONE, Ordering::Release);
                if seq_pinned == 0 {
                    self.last_seq = 0;
                }
                return Ok(false);
            }

            let src_base = unsafe { self.ptr.add(SHM_HEADER_SIZE + (pinned_slot as usize) * slot_stride) };
            let ok = copy_frame_pixels(
                src_base,
                dst_bgra,
                target_w as usize,
                target_h as usize,
                stride as usize,
                row_bytes,
                hdr.pixel_format,
                flip_y,
            );
            reading_atomic.store(SLOT_NONE, Ordering::Release);
            if ok {
                self.last_seq = seq_pinned;
            }
            return Ok(ok);
        }

        // Legacy single-buffer path (used by external plugins): stage in `scratch` and verify `frame_seq`.
        if (hdr.flags & FLAG_SEQLOCK) != 0 && (hdr.frame_seq & 1) != 0 {
            return Ok(false);
        }
        if hdr.frame_seq == self.last_seq || SHM_HEADER_SIZE.saturating_add(payload_len) > self.size {
            return Ok(false);
        }

        self.scratch.resize(expected_dst_len, 0);
        let src_base = unsafe { self.ptr.add(SHM_HEADER_SIZE) };
        if !copy_frame_pixels(
            src_base,
            &mut self.scratch,
            target_w as usize,
            target_h as usize,
            stride as usize,
            row_bytes,
            hdr.pixel_format,
            flip_y,
        ) {
            return Ok(false);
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

#[allow(clippy::too_many_arguments)]
fn copy_frame_pixels(
    src_base: *const u8,
    dst_bgra: &mut [u8],
    w: usize,
    h: usize,
    stride: usize,
    row_bytes: usize,
    pixel_format: u32,
    flip_y: bool,
) -> bool {
    for y in 0..h {
        let src_y = if flip_y { h - 1 - y } else { y };
        let src_row = unsafe { std::slice::from_raw_parts(src_base.add(src_y * stride), row_bytes) };
        let dst_row = &mut dst_bgra[y * row_bytes..(y + 1) * row_bytes];
        if pixel_format == PIXEL_FORMAT_BGRA8 {
            dst_row.copy_from_slice(src_row);
        } else if pixel_format == PIXEL_FORMAT_RGBA8 {
            for px in 0..w {
                let i = px * 4;
                dst_row[i] = src_row[i + 2];
                dst_row[i + 1] = src_row[i + 1];
                dst_row[i + 2] = src_row[i];
                dst_row[i + 3] = src_row[i + 3];
            }
        } else {
            return false;
        }
    }
    true
}

impl Drop for PluginShmReader {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn triple_buffer_writer_flips_slots_without_touching_pinned_reading_slot() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let name = format!(r"Local\LarpPhoneTripleBufUnit_{nonce}");
        let mut writer = ShmWriter::create(&name, 8, 8).expect("create shm writer");
        let mut reader = PluginShmReader::new();
        reader.set_target(&name);

        let frame1 = vec![0x11u8; 8 * 8 * 4];
        writer.publish_bgra(&frame1, 100, 0);
        let slot1 = writer.latest_slot;

        // Simulate reader holding slot1 pinned while writer publishes two more frames.
        writer.reading_slot_atomic().store(slot1, Ordering::SeqCst);
        let frame2 = vec![0x22u8; 8 * 8 * 4];
        writer.publish_bgra(&frame2, 200, 0);
        assert_ne!(writer.latest_slot, slot1);
        let slot2 = writer.latest_slot;

        let frame3 = vec![0x33u8; 8 * 8 * 4];
        writer.publish_bgra(&frame3, 300, 0);
        assert_ne!(writer.latest_slot, slot1);
        assert_ne!(writer.latest_slot, slot2);

        // Slot1 bytes must remain 100% untouched while pinned by reader.
        let slot1_bytes = unsafe {
            std::slice::from_raw_parts(
                writer.ptr.add(SHM_HEADER_SIZE + (slot1 as usize) * writer.slot_stride),
                8 * 8 * 4,
            )
        };
        assert!(slot1_bytes.iter().all(|&b| b == 0x11));

        // Release pin and verify reader sees latest frame3 cleanly.
        writer.reading_slot_atomic().store(SLOT_NONE, Ordering::Release);
        let mut dst = vec![0u8; 8 * 8 * 4];
        assert_eq!(reader.read_frame(&mut dst, 8, 8), Ok(true));
        assert_eq!(dst, frame3);
    }

    #[test]
    fn triple_buffer_concurrent_stress_has_zero_tearing() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let name = format!(r"Local\LarpPhoneTripleBufStress_{nonce}");
        let w = 64u32;
        let h = 64u32;
        let len = (w * h * 4) as usize;

        let mut writer = ShmWriter::create(&name, w, h).expect("create shm writer");
        let done = Arc::new(AtomicBool::new(false));
        let done_r = Arc::clone(&done);
        let name_r = name.clone();

        let reader_thread = std::thread::spawn(move || {
            let mut reader = PluginShmReader::new();
            reader.set_target(&name_r);
            let mut dst = vec![0u8; len];
            let mut frames_verified = 0usize;
            while !done_r.load(Ordering::Acquire) {
                if let Ok(true) = reader.read_frame(&mut dst, w, h) {
                    let first = dst[0];
                    assert!(first != 0, "unexpected zero frame");
                    assert!(
                        dst.iter().all(|&b| b == first),
                        "tearing detected: mixed byte values in single triple-buffered frame!"
                    );
                    frames_verified += 1;
                }
            }
            frames_verified
        });

        let mut src = vec![0u8; len];
        for i in 0..1_500u64 {
            let fill = ((i % 250) + 1) as u8;
            src.fill(fill);
            writer.publish_bgra(&src, i + 1, 0);
        }
        done.store(true, Ordering::Release);
        let verified = reader_thread.join().expect("reader thread");
        assert!(verified > 0, "stress reader should have verified live frames");
    }
}
