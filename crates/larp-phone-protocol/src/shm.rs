use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MapViewOfFile, OpenFileMappingW,
    PAGE_READWRITE, UnmapViewOfFile,
};

use crate::{
    FLAG_TRIPLE_BUFFER, HUD_HEADER_SIZE, HUD_SHM_SIZE, HudOverlayPacket, LPHD_MAGIC, LPHD_VERSION,
    Lps1Header, LpstStatus, PIXEL_FORMAT_BGRA8, SHM_HEADER_SIZE, SLOT_NONE, STATUS_SHM_SIZE,
    TRIPLE_BUFFER_SLOTS,
};

fn to_wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

struct ShmMapping {
    handle: HANDLE,
    ptr: *mut u8,
    payload_bytes: usize,
    slot_stride: usize,
}

unsafe impl Send for ShmMapping {}
unsafe impl Sync for ShmMapping {}

impl ShmMapping {
    #[inline]
    fn seq_atomic(&self) -> &AtomicU64 {
        unsafe { &*self.ptr.add(24).cast::<AtomicU64>() }
    }

    #[inline]
    fn heartbeat_atomic(&self) -> &AtomicU64 {
        unsafe { &*self.ptr.add(32).cast::<AtomicU64>() }
    }

    #[inline]
    fn flags_atomic(&self) -> &AtomicU32 {
        unsafe { &*self.ptr.add(40).cast::<AtomicU32>() }
    }

    #[inline]
    fn latest_slot_atomic(&self) -> &AtomicU32 {
        unsafe { &*self.ptr.add(48).cast::<AtomicU32>() }
    }

    #[inline]
    fn input_ack(&self) -> &AtomicU64 {
        // LPS1 +56, aligned and inside the 64-byte mapping header.
        unsafe { &*self.ptr.add(56).cast::<AtomicU64>() }
    }

    #[inline]
    fn reading_slot_atomic(&self) -> &AtomicU32 {
        unsafe { &*self.ptr.add(52).cast::<AtomicU32>() }
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        self.flags_atomic().store(FLAG_TRIPLE_BUFFER, Ordering::Relaxed);
        self.heartbeat_atomic().store(0, Ordering::Relaxed);
        self.seq_atomic().store(0, Ordering::Release);
        unsafe {
            UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.cast::<c_void>(),
            });
            CloseHandle(self.handle);
        }
    }
}

/// Lock-free atomic heartbeat handle derived from [`ShmWriter`].
/// Allows periodic heartbeat refreshes without contending on pixel-slot writes.
#[derive(Clone)]
pub struct ShmHeartbeat {
    mapping: Arc<ShmMapping>,
}

impl ShmHeartbeat {
    pub fn refresh(&self, heartbeat_ms: u64, flags: u32) {
        self.mapping
            .flags_atomic()
            .store(flags | FLAG_TRIPLE_BUFFER, Ordering::Relaxed);
        self.mapping
            .heartbeat_atomic()
            .store(heartbeat_ms, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    pub fn input_acknowledged(&self, now_ms: u64) -> bool {
        let ack = self.mapping.input_ack().load(Ordering::Acquire);
        // Match HIJACK_LEASE_MS in the game patch. A cleared ack still revokes immediately.
        ack != 0 && now_ms.checked_sub(ack).is_some_and(|age| age < 300) && self.has_published_frame()
    }

    pub fn has_published_frame(&self) -> bool {
        self.mapping.seq_atomic().load(Ordering::Acquire) > 0
    }
}

/// Exclusive lock-free 3-slot triple-buffer writer for `Local\LarpPhoneStreamFB` (`LPS1`).
/// Used solely on the Host <-> `larp.exe` boundary.
pub struct ShmWriter {
    mapping: Arc<ShmMapping>,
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
            mapping: Arc::new(ShmMapping {
                handle,
                ptr,
                payload_bytes,
                slot_stride,
            }),
            latest_slot: 0,
            frame_seq: 0,
        })
    }

    pub fn heartbeat_handle(&self) -> ShmHeartbeat {
        ShmHeartbeat {
            mapping: Arc::clone(&self.mapping),
        }
    }

    pub fn payload_bytes(&self) -> usize {
        self.mapping.payload_bytes
    }

    #[inline]
    fn pick_write_slot(&self) -> u32 {
        fence(Ordering::SeqCst);
        let reading = self.mapping.reading_slot_atomic().load(Ordering::Acquire);
        for candidate in 0..(TRIPLE_BUFFER_SLOTS as u32) {
            if candidate != self.latest_slot && candidate != reading {
                return candidate;
            }
        }
        (self.latest_slot + 1) % (TRIPLE_BUFFER_SLOTS as u32)
    }

    /// Returns `(slot_index, mutable_pixel_slice)` for the next free triple-buffer slot
    /// so `FramePipeServer` can `ReadFile` directly into `StreamFB` with zero extra copy.
    /// Call [`commit_write_slot`] after filling the slice to atomically flip.
    pub fn begin_write_slot(&mut self) -> (u32, &mut [u8]) {
        let write_slot = self.pick_write_slot();
        let slot_offset = SHM_HEADER_SIZE + (write_slot as usize) * self.mapping.slot_stride;
        let slice = unsafe {
            std::slice::from_raw_parts_mut(
                self.mapping.ptr.add(slot_offset),
                self.mapping.payload_bytes,
            )
        };
        (write_slot, slice)
    }

    /// Atomically publishes a previously reserved write slot (`latest_slot` + `frame_seq`).
    pub fn commit_write_slot(&mut self, write_slot: u32, heartbeat_ms: u64, flags: u32) {
        let next_seq = self.frame_seq.wrapping_add(1).max(1);
        self.mapping
            .flags_atomic()
            .store(flags | FLAG_TRIPLE_BUFFER, Ordering::Relaxed);
        self.mapping
            .heartbeat_atomic()
            .store(heartbeat_ms, Ordering::Relaxed);
        self.mapping
            .latest_slot_atomic()
            .store(write_slot, Ordering::Release);
        self.mapping.seq_atomic().store(next_seq, Ordering::Release);
        self.latest_slot = write_slot;
        self.frame_seq = next_seq;
    }

    /// Copies the currently published `latest_slot` into `dst` (used only when an OS overlay activates).
    pub fn copy_latest_slot_to(&self, dst: &mut [u8]) -> bool {
        if self.frame_seq == 0 || dst.len() != self.mapping.payload_bytes {
            return false;
        }
        let slot_offset = SHM_HEADER_SIZE + (self.latest_slot as usize) * self.mapping.slot_stride;
        unsafe {
            ptr::copy_nonoverlapping(
                self.mapping.ptr.add(slot_offset),
                dst.as_mut_ptr(),
                self.mapping.payload_bytes,
            );
        }
        true
    }

    pub fn publish_idle(&mut self, heartbeat_ms: u64, flags: u32) {
        self.mapping.input_ack().store(0, Ordering::Release);
        let flags = flags & !crate::FLAG_HIJACK_INPUT;
        self.mapping
            .flags_atomic()
            .store(flags | FLAG_TRIPLE_BUFFER, Ordering::Relaxed);
        self.mapping
            .heartbeat_atomic()
            .store(heartbeat_ms, Ordering::Relaxed);
        self.mapping.seq_atomic().store(0, Ordering::Release);
    }

    pub fn publish_bgra(&mut self, pixels: &[u8], heartbeat_ms: u64, flags: u32) {
        if pixels.len() != self.mapping.payload_bytes {
            return;
        }
        let (write_slot, dst) = self.begin_write_slot();
        dst.copy_from_slice(pixels);
        self.commit_write_slot(write_slot, heartbeat_ms, flags);
    }

    pub fn refresh_heartbeat(&mut self, heartbeat_ms: u64, flags: u32, active: bool) {
        self.mapping
            .flags_atomic()
            .store(flags | FLAG_TRIPLE_BUFFER, Ordering::Relaxed);
        self.mapping
            .heartbeat_atomic()
            .store(heartbeat_ms, Ordering::Relaxed);
        if !active {
            self.mapping.seq_atomic().store(0, Ordering::Release);
        } else {
            fence(Ordering::Release);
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
            // LPST +8 is the producer's release-published native render sequence.
            let seq = (&*self.ptr.add(8).cast::<AtomicU64>()).load(Ordering::Acquire);
            ptr::copy_nonoverlapping(self.ptr, raw.as_mut_ptr(), 8);
            raw[8..16].copy_from_slice(&seq.to_le_bytes());
            ptr::copy_nonoverlapping(self.ptr.add(16), raw.as_mut_ptr().add(16), 64 - 16);
            let clock = (&*self.ptr.add(64).cast::<AtomicU32>()).load(Ordering::Acquire);
            raw[64..68].copy_from_slice(&clock.to_le_bytes());
        }
        LpstStatus::decode(&raw)
    }
}

impl Drop for StatusReader {
    fn drop(&mut self) {
        self.close();
    }
}

/// Lock-free seqlock writer for `Local\LarpPhoneHud` (`LPHD` v1, 4 KiB).
/// Drives `larp`'s native game overlay for background lyrics and App notifications.
pub struct HudShmWriter {
    handle: HANDLE,
    ptr: *mut u8,
    seq: u64,
    staging: Box<[u8; HUD_SHM_SIZE]>,
}

unsafe impl Send for HudShmWriter {}

impl HudShmWriter {
    pub fn create(name: &str) -> std::io::Result<Self> {
        let wide = to_wide(name);
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                HUD_SHM_SIZE as u32,
                wide.as_ptr(),
            )
        };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, HUD_SHM_SIZE) };
        if mapped.Value.is_null() {
            unsafe { CloseHandle(handle) };
            return Err(std::io::Error::last_os_error());
        }
        let ptr = mapped.Value.cast::<u8>();
        unsafe {
            ptr::write_bytes(ptr, 0, HUD_SHM_SIZE);
            ptr::copy_nonoverlapping(LPHD_MAGIC.as_ptr(), ptr, 4);
            ptr::copy_nonoverlapping(LPHD_VERSION.to_le_bytes().as_ptr(), ptr.add(4), 4);
        }
        fence(Ordering::Release);
        Ok(Self {
            handle,
            ptr,
            seq: 0,
            staging: Box::new([0u8; HUD_SHM_SIZE]),
        })
    }

    #[inline]
    fn seq_atomic(&self) -> &AtomicU64 {
        unsafe { &*self.ptr.add(8).cast::<AtomicU64>() }
    }

    #[inline]
    fn heartbeat_atomic(&self) -> &AtomicU64 {
        unsafe { &*self.ptr.add(16).cast::<AtomicU64>() }
    }

    #[inline]
    fn flags_atomic(&self) -> &AtomicU32 {
        unsafe { &*self.ptr.add(24).cast::<AtomicU32>() }
    }

    /// Publishes an updated HUD packet using an even/odd seqlock protocol so readers never observe torn text.
    pub fn publish(&mut self, packet: &HudOverlayPacket) {
        let odd_seq = self.seq.wrapping_add(1) | 1;
        let even_seq = odd_seq.wrapping_add(1);
        self.seq = even_seq;

        let mut encoded = packet.clone();
        encoded.seq = even_seq;
        encoded.encode_into(&mut self.staging);

        // 1. Mark writing in progress (odd seq)
        self.seq_atomic().store(odd_seq, Ordering::Release);
        fence(Ordering::SeqCst);
        // 2. Copy everything except bytes [8..16] (seq)
        unsafe {
            ptr::copy_nonoverlapping(self.staging.as_ptr(), self.ptr, 8);
            ptr::copy_nonoverlapping(
                self.staging.as_ptr().add(16),
                self.ptr.add(16),
                HUD_SHM_SIZE - 16,
            );
        }
        // 3. Publish completed state (even seq)
        self.seq_atomic().store(even_seq, Ordering::Release);
    }

    /// Refreshes the liveness heartbeat without bumping `seq` or triggering an overlay redraw.
    pub fn refresh_heartbeat(&self, heartbeat_ms: u64) {
        self.heartbeat_atomic().store(heartbeat_ms, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    /// Hides the HUD immediately.
    pub fn hide(&mut self, heartbeat_ms: u64) {
        self.publish(&HudOverlayPacket {
            heartbeat_ms,
            visible: false,
            ..HudOverlayPacket::default()
        });
    }
}

impl Drop for HudShmWriter {
    fn drop(&mut self) {
        self.flags_atomic().store(0, Ordering::Relaxed);
        self.heartbeat_atomic().store(0, Ordering::Relaxed);
        let next = (self.seq.wrapping_add(2)) & !1;
        self.seq_atomic().store(next, Ordering::Release);
        unsafe {
            UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.cast::<c_void>(),
            });
            CloseHandle(self.handle);
        }
    }
}

/// Lock-free reader for `Local\LarpPhoneHud` (`LPHD` v1).
pub struct HudShmReader {
    name: String,
    handle: HANDLE,
    ptr: *const u8,
    scratch: Box<[u8; HUD_SHM_SIZE]>,
}

unsafe impl Send for HudShmReader {}

impl HudShmReader {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            handle: ptr::null_mut(),
            ptr: ptr::null(),
            scratch: Box::new([0u8; HUD_SHM_SIZE]),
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
        let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, HUD_SHM_SIZE) };
        if mapped.Value.is_null() {
            unsafe { CloseHandle(handle) };
            return false;
        }
        self.handle = handle;
        self.ptr = mapped.Value.cast::<u8>();
        true
    }

    pub fn read(&mut self) -> Option<HudOverlayPacket> {
        if !self.ensure_open() {
            return None;
        }
        for _ in 0..4 {
            let seq_a = unsafe { &*self.ptr.add(8).cast::<AtomicU64>() };
            let s1 = seq_a.load(Ordering::Acquire);
            if s1 == 0 || (s1 & 1) != 0 {
                continue;
            }
            unsafe {
                ptr::copy_nonoverlapping(self.ptr, self.scratch.as_mut_ptr(), HUD_SHM_SIZE);
            }
            fence(Ordering::Acquire);
            let s2 = seq_a.load(Ordering::Acquire);
            if s1 == s2 {
                let mut pkt = HudOverlayPacket::decode(&*self.scratch)?;
                pkt.seq = s1;
                return Some(pkt);
            }
        }
        let _ = HUD_HEADER_SIZE;
        None
    }
}

impl Drop for HudShmReader {
    fn drop(&mut self) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn read_triple_buf_frame(name: &str, payload_len: usize, last_seq: &mut u64, dst: &mut [u8]) -> bool {
        let wide = to_wide(name);
        let handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, 0) };
        if mapped.Value.is_null() {
            unsafe { CloseHandle(handle) };
            return false;
        }
        let ptr = mapped.Value.cast::<u8>();
        let slot_stride = unsafe { ptr::read_volatile(ptr.add(44).cast::<u32>()) } as usize;
        let latest_atomic = unsafe { &*ptr.add(48).cast::<AtomicU32>() };
        let reading_atomic = unsafe { &*ptr.add(52).cast::<AtomicU32>() };
        let seq_atomic = unsafe { &*ptr.add(24).cast::<AtomicU64>() };

        let mut pinned = SLOT_NONE;
        for _ in 0..4 {
            let cand = latest_atomic.load(Ordering::Acquire);
            if cand >= TRIPLE_BUFFER_SLOTS as u32 {
                break;
            }
            reading_atomic.store(cand, Ordering::SeqCst);
            if latest_atomic.load(Ordering::Acquire) == cand {
                pinned = cand;
                break;
            }
        }
        let mut ok = false;
        if pinned != SLOT_NONE {
            let seq = seq_atomic.load(Ordering::Acquire);
            if seq != 0 && seq != *last_seq {
                let src = unsafe {
                    std::slice::from_raw_parts(
                        ptr.add(SHM_HEADER_SIZE + (pinned as usize) * slot_stride),
                        payload_len,
                    )
                };
                dst.copy_from_slice(src);
                *last_seq = seq;
                ok = true;
            }
            reading_atomic.store(SLOT_NONE, Ordering::Release);
        }
        unsafe {
            UnmapViewOfFile(mapped);
            CloseHandle(handle);
        }
        ok
    }

    #[test]
    fn input_ack_requires_present_and_expires_on_idle_or_stall() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let mut writer = ShmWriter::create(&format!(r"Local\LarpInputTest_{nonce}"), 8, 8).unwrap();
        let hb = writer.heartbeat_handle();
        writer.publish_bgra(&[0x11; 256], 100, crate::FLAG_HIJACK_INPUT);
        assert!(!hb.input_acknowledged(100));
        writer.mapping.input_ack().store(100, Ordering::Release);
        assert!(hb.input_acknowledged(110));
        assert!(hb.input_acknowledged(230));
        assert!(hb.input_acknowledged(399));
        assert!(!hb.input_acknowledged(400));
        writer.publish_idle(120, crate::FLAG_HIJACK_INPUT);
        assert_eq!(writer.mapping.flags_atomic().load(Ordering::Acquire) & crate::FLAG_HIJACK_INPUT, 0);
        assert!(!hb.input_acknowledged(121));
        writer.publish_bgra(&[0x22; 256], 122, crate::FLAG_HIJACK_INPUT);
        assert!(!hb.input_acknowledged(123));
    }

    #[test]
    fn triple_buffer_writer_flips_slots_without_touching_pinned_reading_slot() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let name = format!(r"Local\LarpPhoneTripleBufUnit_{nonce}");
        let mut writer = ShmWriter::create(&name, 8, 8).expect("create shm writer");

        let frame1 = vec![0x11u8; 8 * 8 * 4];
        writer.publish_bgra(&frame1, 100, 0);
        let slot1 = writer.latest_slot;

        writer.mapping.reading_slot_atomic().store(slot1, Ordering::SeqCst);
        let frame2 = vec![0x22u8; 8 * 8 * 4];
        writer.publish_bgra(&frame2, 200, 0);
        assert_ne!(writer.latest_slot, slot1);
        let slot2 = writer.latest_slot;

        let (slot3, dst3) = writer.begin_write_slot();
        dst3.fill(0x33);
        writer.commit_write_slot(slot3, 300, 0);
        assert_ne!(writer.latest_slot, slot1);
        assert_ne!(writer.latest_slot, slot2);

        let slot1_bytes = unsafe {
            std::slice::from_raw_parts(
                writer.mapping.ptr.add(SHM_HEADER_SIZE + (slot1 as usize) * writer.mapping.slot_stride),
                8 * 8 * 4,
            )
        };
        assert!(slot1_bytes.iter().all(|&b| b == 0x11));

        writer.mapping.reading_slot_atomic().store(SLOT_NONE, Ordering::Release);
        let mut dst = vec![0u8; 8 * 8 * 4];
        let mut last_seq = 0;
        assert!(read_triple_buf_frame(&name, 8 * 8 * 4, &mut last_seq, &mut dst));
        assert!(dst.iter().all(|&b| b == 0x33));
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
            let mut dst = vec![0u8; len];
            let mut last_seq = 0;
            let mut frames_verified = 0usize;
            while !done_r.load(Ordering::Acquire) {
                if read_triple_buf_frame(&name_r, len, &mut last_seq, &mut dst) {
                    let first = dst[0];
                    assert!(first != 0, "unexpected zero frame");
                    assert!(
                        dst.iter().all(|&b| b == first),
                        "tearing detected in triple buffer!"
                    );
                    frames_verified += 1;
                }
            }
            frames_verified
        });

        let mut src = vec![0u8; len];
        for i in 0..1_200u64 {
            let fill = ((i % 250) + 1) as u8;
            src.fill(fill);
            writer.publish_bgra(&src, i + 1, 0);
        }
        done.store(true, Ordering::Release);
        let verified = reader_thread.join().expect("reader thread");
        assert!(verified > 0);
    }

    #[test]
    fn hud_shm_writer_and_reader_roundtrip() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let name = format!(r"Local\LarpPhoneHudTest_{nonce}");
        let mut writer = HudShmWriter::create(&name).expect("create hud shm");
        let mut reader = HudShmReader::new(&name);

        let pkt = HudOverlayPacket {
            seq: 0,
            heartbeat_ms: 99_000,
            visible: true,
            is_notification: true,
            anchor: crate::HudAnchor::TopRight,
            priority: crate::HudPriority::High,
            scale_pct: 120,
            offset_x: -16,
            offset_y: 20,
            accent_rgb: 0x00ff_2e93,
            tag: "Bleeter".into(),
            line1: "Lucia 发来消息".into(),
            line2: "Vice Beach 见".into(),
        };
        writer.publish(&pkt);

        let got = reader.read().expect("read hud shm");
        assert!(got.visible);
        assert!(got.is_notification);
        assert_eq!(got.anchor, crate::HudAnchor::TopRight);
        assert_eq!(got.priority, crate::HudPriority::High);
        assert_eq!(got.scale_pct, 120);
        assert_eq!(got.offset_x, -16);
        assert_eq!(got.offset_y, 20);
        assert_eq!(got.tag, "Bleeter");
        assert_eq!(got.line1, "Lucia 发来消息");
        assert_eq!(got.line2, "Vice Beach 见");

        writer.hide(100_000);
        let hidden = reader.read().expect("read hidden hud");
        assert!(!hidden.visible);
    }
}
