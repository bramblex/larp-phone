//! Runtime in-game phone Render Target probe and Shared Memory video stream receiver.
//!
//! Modeled after `larp-hle`'s `radio_probe` hot-reload pattern and the `Pocket-iOS-GTA6`
//! 512x1024 D3D12 phone Render Target injection concept:
//! - Reads `phone-stream.ini` (`LARP_PHONE_STREAM_CONFIG` or beside/above the executable),
//!   hot-reloading at most once every 500 ms.
//! - Observes title Enhanced Barriers (`RENDER_TARGET -> SHADER_RESOURCE / READ / COMMON`)
//!   on 2D single-sample textures inside `barriers::title_groups`.
//! - When `probe_log = 1`, periodically logs all candidate `RT -> Read` 2D textures
//!   (width, height, DXGI_FORMAT, transition count) to `phone-stream-probe.log`.
//! - When `mode = shm` (or `mode = test`), uploads the latest pushed frame from Windows
//!   Shared Memory (`LPS1` binary protocol, default `Local\LarpPhoneStreamFB`) into a
//!   ring of persistently-mapped D3D12 upload buffers and blits it onto the matched
//!   phone Render Target via Enhanced Barriers + `CopyTextureRegion`.
//! - When the external pusher stops (`frame_seq == 0`) or goes stale (`stale_timeout_ms`),
//!   automatically falls back to the original in-game phone UI with zero visual artifacts.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_GROUP, D3D12_BARRIER_GROUP_0, D3D12_BARRIER_TYPE_TEXTURE, D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD, D3D12_MEMORY_POOL_UNKNOWN,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_SUBRESOURCE_FOOTPRINT, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Device, ID3D12GraphicsCommandList7, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
    DXGI_FORMAT_R10G10B10A2_TYPELESS, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R16G16B16A16_TYPELESS, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use crate::barriers::{
    ACCESS_COPY_DEST, LAYOUT_COMMON, LAYOUT_COPY_DEST, LAYOUT_GENERIC_READ, LAYOUT_RENDER_TARGET,
    LAYOUT_SHADER_RESOURCE, SYNC_ALL, SYNC_COPY, Texture,
};

/// `D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_GENERIC_READ` (19); kept local for cross-release compatibility.
const LAYOUT_DIRECT_GENERIC_READ: u32 = 19;

const RELOAD_INTERVAL_MS: u64 = 500;
const MISSING_RECHECK_MS: u64 = 3_000;
const SHM_RETRY_INTERVAL_MS: u64 = 500;
const DEFAULT_PROBE_LOG_INTERVAL_MS: u64 = 2_000;
const MIN_PROBE_LOG_INTERVAL_MS: u64 = 200;
const MAX_PROBE_LOG_INTERVAL_MS: u64 = 60_000;
const DEFAULT_STALE_TIMEOUT_MS: u64 = 3_000;
const DEFAULT_SHM_NAME: &str = r"Local\LarpPhoneStreamFB";
const DEFAULT_STATUS_SHM_NAME: &str = r"Local\LarpPhoneStatus";
const DEFAULT_HUD_SHM_NAME: &str = r"Local\LarpPhoneHud";
const HUD_SHM_SIZE: usize = 4096;
const HUD_HEADER_SIZE: usize = 64;
const HUD_MAGIC: [u8; 4] = *b"LPHD";
const HUD_VERSION: u32 = 1;
const HUD_FLAG_VISIBLE: u32 = 1 << 0;
const HUD_FLAG_IS_NOTIFICATION: u32 = 1 << 1;
const HUD_POLL_INTERVAL_MS: u64 = 40;
const HUD_REOPEN_INTERVAL_MS: u64 = 1_000;
const HUD_STALE_TIMEOUT_MS: u64 = 3_500;
const DEFAULT_TARGET_WIDTH: u32 = 512;
const DEFAULT_TARGET_HEIGHT: u32 = 1024;
const UPLOAD_RING_SLOTS: usize = 8;

/// `LPS1` binary shared memory header size in bytes.
pub const SHM_HEADER_SIZE: usize = 64;
const SHM_MAGIC: [u8; 4] = *b"LPS1";
const SHM_VERSION: u32 = 1;
/// `LPST` status telemetry shared memory size in bytes.
const STATUS_SHM_SIZE: usize = 68;
const STATUS_MAGIC: [u8; 4] = *b"LPST";
const STATUS_VERSION: u32 = 1;
const MAX_FRAME_DIM: u32 = 4096;
const FLAG_KEEP_ALIVE_ALWAYS: u32 = 1 << 0;
const FLAG_FLIP_Y: u32 = 1 << 1;
const FLAG_HIJACK_INPUT: u32 = 1 << 2;
const FLAG_HUB_READY: u32 = 1 << 3;
/// Writer marks odd `frame_seq` during pixel copy and even `frame_seq` (>= 2) when stable.
const FLAG_SEQLOCK: u32 = 1 << 4;
/// Mapping uses a 3-slot lock-free triple buffer (`+44` slot_stride, `+48` latest_slot, `+52` reading_slot).
const FLAG_TRIPLE_BUFFER: u32 = 1 << 5;
const FLAG_DESKTOP_BACK: u32 = 1 << 6;
const FLAG_KBM_CANCEL: u32 = 1 << 7;
const TRIPLE_BUFFER_SLOTS: usize = 3;
const SLOT_NONE: u32 = u32::MAX;
// Last-resort expiry if Present stops entirely. Every normal Present consumes one grant.
const HIJACK_LEASE_MS: u64 = 300;
const INPUT_HEARTBEAT_LIMIT: Duration = Duration::from_millis(200);
// Set only at the title boundary. A late swap-chain callback cannot grant
// input after a subsequent title frame without a native phone target.
static PHONE_COPY_PENDING: AtomicBool = AtomicBool::new(false);

/// Fast-path gate checked on every `title_groups` call.
/// Starts `true` so the first call initializes config from disk; drops to `false`
/// whenever `enabled == false` or (`mode == Off && !probe_log`).
static FAST_ACTIVE: AtomicBool = AtomicBool::new(true);
/// Monotonic milliseconds since process start when config was last checked.
static LAST_CONFIG_CHECK_MS: AtomicU64 = AtomicU64::new(0);
static LAST_HUD_POLL_MS: AtomicU64 = AtomicU64::new(0);
static START_INSTANT: OnceLock<Instant> = OnceLock::new();
static STATE: OnceLock<Mutex<PhoneStreamState>> = OnceLock::new();
static HUD_STATE: OnceLock<Mutex<HudOverlayState>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StreamMode {
    #[default]
    Off,
    Shm,
    Test,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScaleMode {
    #[default]
    Fit,
    Fill,
    Stretch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SrcPixelFormat {
    Rgba8,
    Bgra8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DstFormatKind {
    Rgba8,
    Bgra8,
    Rgb10A2,
    Rgba16F,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Config {
    enabled: bool,
    probe_log: bool,
    probe_log_interval_ms: u64,
    probe_log_path: Option<PathBuf>,
    mode: StreamMode,
    target_width: u32,
    target_height: u32,
    target_format: u32,
    shm_name: String,
    stale_timeout_ms: u64,
    scale_mode: ScaleMode,
    flip_y: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            probe_log: false,
            probe_log_interval_ms: DEFAULT_PROBE_LOG_INTERVAL_MS,
            probe_log_path: None,
            mode: StreamMode::Off,
            target_width: DEFAULT_TARGET_WIDTH,
            target_height: DEFAULT_TARGET_HEIGHT,
            target_format: 0,
            shm_name: DEFAULT_SHM_NAME.to_owned(),
            stale_timeout_ms: DEFAULT_STALE_TIMEOUT_MS,
            scale_mode: ScaleMode::Fit,
            flip_y: false,
        }
    }
}

impl Config {
    fn is_active(&self) -> bool {
        self.enabled && (self.mode != StreamMode::Off || self.probe_log)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShmHeader {
    width: u32,
    height: u32,
    pixel_format: SrcPixelFormat,
    stride: u32,
    frame_seq: u64,
    heartbeat_ms: u64,
    flags: u32,
    slot_stride: u32,
}

enum ActiveShmFrame {
    /// Zero-copy pinned triple-buffer slot inside `self.shm`.
    /// Caller MUST call `release_triple_slot()` once pixels have been packed into D3D12 upload memory.
    TriplePinned {
        offset: usize,
        len: usize,
        width: u32,
        height: u32,
        stride: u32,
        pixel_format: SrcPixelFormat,
        flags: u32,
    },
    /// Legacy single-buffer fallback (reads from `self.cached`).
    LegacyCached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ProbeKey {
    width: u32,
    height: u32,
    format: u32,
    after_layout: u32,
}

struct UploadSlot {
    resource: ID3D12Resource,
    mapped: *mut u8,
    capacity: usize,
}

// SAFETY: `UploadSlot` is only accessed while holding the global `STATE` mutex,
// and `ID3D12Resource` + mapped upload memory pointers are thread-safe to transfer
// across threads under mutual exclusion.
unsafe impl Send for UploadSlot {}

impl Drop for UploadSlot {
    fn drop(&mut self) {
        if !self.mapped.is_null() {
            // SAFETY: `resource` was persistently mapped at subresource 0 when created.
            unsafe { self.resource.Unmap(0, None) };
            self.mapped = std::ptr::null_mut();
        }
    }
}

struct ShmMapping {
    handle: windows_sys::Win32::Foundation::HANDLE,
    ptr: *mut u8,
    size: usize,
    writable: bool,
}

// SAFETY: `ShmMapping` is only accessed while holding `STATE` mutex.
unsafe impl Send for ShmMapping {}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            if self.writable && self.size >= SHM_HEADER_SIZE {
                // Ensure we never leave a stale `reading_slot` pinned on unmap.
                unsafe {
                    (&*self.ptr.add(52).cast::<AtomicU32>()).store(SLOT_NONE, Ordering::Release);
                }
            }
            // SAFETY: `ptr` came from `MapViewOfFile`.
            unsafe {
                windows_sys::Win32::System::Memory::UnmapViewOfFile(
                    windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.ptr.cast::<core::ffi::c_void>(),
                    },
                );
            }
            self.ptr = std::ptr::null_mut();
        }
        if !self.handle.is_null() {
            // SAFETY: `handle` came from `OpenFileMappingW`.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

struct StatusMapping {
    handle: windows_sys::Win32::Foundation::HANDLE,
    ptr: *mut u8,
}

// SAFETY: `StatusMapping` is only accessed while holding `STATE` mutex.
unsafe impl Send for StatusMapping {}

impl Drop for StatusMapping {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `ptr` came from `MapViewOfFile`.
            unsafe {
                windows_sys::Win32::System::Memory::UnmapViewOfFile(
                    windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.ptr as *mut core::ffi::c_void,
                    },
                );
            }
            self.ptr = std::ptr::null_mut();
        }
        if !self.handle.is_null() {
            // SAFETY: `handle` came from `CreateFileMappingW`.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

struct CachedFrame {
    width: u32,
    height: u32,
    pixel_format: SrcPixelFormat,
    stride: u32,
    flags: u32,
    pixels: Vec<u8>,
}

#[derive(Clone, Copy)]
struct NativePhoneFrame {
    width: u32,
    height: u32,
    format: u32,
    replaced: bool,
}

struct PhoneStreamState {
    native_frame: Option<NativePhoneFrame>,
    native_open: bool,
    gap_since: Option<u64>,
    config: Config,
    config_path: Option<PathBuf>,
    config_mtime: Option<(SystemTime, u64)>,
    next_missing_recheck_ms: u64,

    // Probe logging state
    probe_counts: BTreeMap<ProbeKey, u64>,
    last_probe_flush_ms: u64,
    matched_blits_since_log: u64,

    // Shared memory reader state
    shm: Option<ShmMapping>,
    last_shm_open_try_ms: u64,
    last_frame_seq: u64,
    last_heartbeat_ms: u64,
    last_activity: Option<Instant>,
    cached: Option<CachedFrame>,
    scratch_pixels: Vec<u8>,

    // Phone RT status telemetry (`Local\LarpPhoneStatus`)
    status_shm: Option<StatusMapping>,
    status_init_attempted: bool,
    rt_hit_seq: u64,
    last_published_locale: &'static str,

    // Test pattern counter
    test_frame_counter: u64,

    // D3D12 upload ring
    upload_ring: Vec<UploadSlot>,
    upload_cursor: usize,
}

impl Default for PhoneStreamState {
    fn default() -> Self {
        Self {
            native_frame: None,
            native_open: false,
            gap_since: None,
            config: Config::default(),
            config_path: None,
            config_mtime: None,
            next_missing_recheck_ms: 0,
            probe_counts: BTreeMap::new(),
            last_probe_flush_ms: 0,
            matched_blits_since_log: 0,
            shm: None,
            last_shm_open_try_ms: 0,
            last_frame_seq: 0,
            last_heartbeat_ms: 0,
            last_activity: None,
            cached: None,
            scratch_pixels: Vec::new(),
            status_shm: None,
            status_init_attempted: false,
            rt_hit_seq: 0,
            last_published_locale: "",
            test_frame_counter: 0,
            upload_ring: Vec::new(),
            upload_cursor: 0,
        }
    }
}

fn elapsed_ms() -> u64 {
    START_INSTANT.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn state_mutex() -> &'static Mutex<PhoneStreamState> {
    STATE.get_or_init(|| Mutex::new(PhoneStreamState::default()))
}

pub(crate) fn end_title_frame() {
    PHONE_COPY_PENDING.store(false, Ordering::Release);
    let Some(state) = STATE.get() else { return };
    let Ok(mut s) = state.lock() else {
        larp_core::set_phone_input(larp_core::PhoneInput::Game, 0);
        return;
    };
    let pending = s.consume_native_frame(elapsed_ms());
    PHONE_COPY_PENDING.store(pending, Ordering::Release);
}

// Consume at most one copy per successful swap-chain Present. Do not block the
// presenter on a command recording thread, and recheck idle/exit after upload.
pub(crate) fn on_present(accepted: bool) {
    let copied = PHONE_COPY_PENDING.swap(false, Ordering::AcqRel);
    if !copied { return; }
    let Some(state) = STATE.get() else { return };
    // Contention is not a handoff. Leave BOTH the existing lease and its ack
    // untouched; without an accepted present neither can be renewed.
    let Ok(s) = state.try_lock() else { return };
    let visible = accepted && {
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, IsWindowVisible};
        let hwnd = windows::Win32::Foundation::HWND(crate::host::presentation_hwnd());
        // SAFETY: these Win32 queries do not retain the window handle.
        !hwnd.0.is_null() && unsafe {
            GetForegroundWindow() == hwnd && IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool()
        }
    };
    s.finish_present(visible, copied);
}

/// Called from `barriers::title_groups` immediately after recording a title barrier batch.
pub(crate) fn after_title_barriers(list7: &ID3D12GraphicsCommandList7, textures: &[Texture], mut before_copy: impl FnMut()) {
    let now = elapsed_ms();
    let last_check = LAST_CONFIG_CHECK_MS.load(Ordering::Relaxed);
    let need_reload = now == 0 || now.saturating_sub(last_check) >= RELOAD_INTERVAL_MS;

    if !FAST_ACTIVE.load(Ordering::Relaxed) && !need_reload {
        return;
    }

    if need_reload
        && LAST_CONFIG_CHECK_MS
            .compare_exchange(last_check, now.max(1), Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        if let Ok(mut guard) = state_mutex().try_lock() {
            guard.maybe_reload_config(now);
            FAST_ACTIVE.store(guard.config.is_active(), Ordering::Relaxed);
        }
    }

    if !FAST_ACTIVE.load(Ordering::Relaxed) || textures.is_empty() {
        return;
    }

    // Quick pre-scan without taking the mutex: only lock if at least one barrier transitions
    // from RENDER_TARGET to a readable layout.
    let has_candidate = textures.iter().any(|t| {
        !t.resource.is_null() && t.layout[0] == LAYOUT_RENDER_TARGET && is_readable_after_layout(t.layout[1])
    });
    if !has_candidate {
        return;
    }

    let Ok(mut state) = state_mutex().lock() else {
        return;
    };
    if !state.config.is_active() {
        return;
    }

    let cfg = state.config.clone();
    // A bed or cutscene can continue drawing the phone offscreen.
    let interactive = larp_core::phone_context_active();
    if cfg.mode == StreamMode::Shm && !interactive && !cfg.probe_log {
        return;
    }

    for t in textures {
        if t.resource.is_null() || t.layout[0] != LAYOUT_RENDER_TARGET || !is_readable_after_layout(t.layout[1]) {
            continue;
        }
        // SAFETY: `t.resource` is borrowed from `read.copies` inside `title_groups`,
        // guaranteed alive for the duration of this call.
        let Some(resource) = (unsafe { ID3D12Resource::from_raw_borrowed(&t.resource) }) else {
            continue;
        };
        // SAFETY: plain query on a live `ID3D12Resource`.
        let desc = unsafe { resource.GetDesc() };
        if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.SampleDesc.Count != 1 {
            continue;
        }

        let width = desc.Width as u32;
        let height = desc.Height;
        let format_raw = desc.Format.0 as u32;

        if cfg.probe_log {
            let key = ProbeKey { width, height, format: format_raw, after_layout: t.layout[1] };
            *state.probe_counts.entry(key).or_insert(0) += 1;
        }

        if cfg.target_width != 0 && width != cfg.target_width {
            continue;
        }
        if cfg.target_height != 0 && height != cfg.target_height {
            continue;
        }
        if cfg.target_format != 0 && format_raw != cfg.target_format {
            continue;
        }

        let copied = (cfg.mode == StreamMode::Test || interactive) && cfg.mode != StreamMode::Off
            && resolve_dst_format(desc.Format).is_some_and(|(fmt, kind)| {
                state.inject_frame(list7, resource, &desc, *t, fmt, kind, &cfg, now, &mut before_copy)
            });
        if copied {
            state.matched_blits_since_log += 1;
        }
        let replaced = copied && cfg.mode == StreamMode::Shm && state.input_flags().is_some();
        state.native_frame = Some(NativePhoneFrame { width, height, format: format_raw, replaced });
        if !replaced {
            PHONE_COPY_PENDING.store(false, Ordering::Release);
            if state.input_flags().is_none() { state.release_input(); }
        }
    }

    if cfg.probe_log && now.saturating_sub(state.last_probe_flush_ms) >= cfg.probe_log_interval_ms {
        state.flush_probe_log(now);
    }
}

fn is_readable_after_layout(layout: u32) -> bool {
    matches!(layout, LAYOUT_SHADER_RESOURCE | LAYOUT_GENERIC_READ | LAYOUT_DIRECT_GENERIC_READ | LAYOUT_COMMON)
}

fn resolve_dst_format(fmt: DXGI_FORMAT) -> Option<(DXGI_FORMAT, DstFormatKind)> {
    match fmt {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB | DXGI_FORMAT_R8G8B8A8_TYPELESS => {
            Some((DXGI_FORMAT_R8G8B8A8_UNORM, DstFormatKind::Rgba8))
        }
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB | DXGI_FORMAT_B8G8R8A8_TYPELESS => {
            Some((DXGI_FORMAT_B8G8R8A8_UNORM, DstFormatKind::Bgra8))
        }
        DXGI_FORMAT_R10G10B10A2_UNORM | DXGI_FORMAT_R10G10B10A2_TYPELESS => {
            Some((DXGI_FORMAT_R10G10B10A2_UNORM, DstFormatKind::Rgb10A2))
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_TYPELESS => {
            Some((DXGI_FORMAT_R16G16B16A16_FLOAT, DstFormatKind::Rgba16F))
        }
        _ => None,
    }
}

impl PhoneStreamState {
    fn maybe_reload_config(&mut self, now_ms: u64) {
        if self.config_path.is_none() && now_ms < self.next_missing_recheck_ms {
            return;
        }
        let path = discover_config_path();
        let Some(path) = path else {
            self.config_path = None;
            self.config_mtime = None;
            self.config = Config::default();
            self.next_missing_recheck_ms = now_ms.saturating_add(MISSING_RECHECK_MS);
            return;
        };

        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                self.config_path = None;
                self.config_mtime = None;
                self.config = Config::default();
                self.next_missing_recheck_ms = now_ms.saturating_add(MISSING_RECHECK_MS);
                return;
            }
        };
        let stamp = (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len());
        if self.config_path.as_ref() == Some(&path) && self.config_mtime == Some(stamp) {
            return;
        }

        if let Ok(text) = fs::read_to_string(&path) {
            let new_cfg = parse_config(&text);
            if new_cfg.shm_name != self.config.shm_name {
                self.shm = None;
                self.cached = None;
                self.last_frame_seq = 0;
                self.last_heartbeat_ms = 0;
                self.last_activity = None;
            }
            self.config = new_cfg;
            self.config_path = Some(path);
            self.config_mtime = Some(stamp);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn inject_frame(
        &mut self,
        list7: &ID3D12GraphicsCommandList7,
        dst_resource: &ID3D12Resource,
        dst_desc: &D3D12_RESOURCE_DESC,
        entry: Texture,
        footprint_format: DXGI_FORMAT,
        dst_kind: DstFormatKind,
        cfg: &Config,
        now_ms: u64,
        before_copy: &mut impl FnMut(),
    ) -> bool {
        let Some(host) = crate::host::host() else {
            return false;
        };

        let dst_w = dst_desc.Width as u32;
        let dst_h = dst_desc.Height;
        if dst_w == 0 || dst_h == 0 {
            return false;
        }

        // Prepare concrete non-typeless desc for GetCopyableFootprints.
        let mut query_desc = *dst_desc;
        query_desc.Format = footprint_format;
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total_bytes = 0u64;
        // SAFETY: plain device query for subresource 0 layout.
        unsafe {
            host.device.GetCopyableFootprints(
                &query_desc,
                0,
                1,
                0,
                Some(&mut footprint),
                None,
                None,
                Some(&mut total_bytes),
            );
        }
        let total_bytes = total_bytes as usize;
        let dst_row_pitch = footprint.Footprint.RowPitch as usize;
        if total_bytes == 0 || dst_row_pitch == 0 {
            return false;
        }

        // Pull / refresh frame source before touching GPU upload ring.
        let active_shm = match cfg.mode {
            StreamMode::Off => return false,
            StreamMode::Shm => match self.poll_shm(cfg, now_ms) {
                Some(f) => Some(f),
                None => return false,
            },
            StreamMode::Test => {
                self.test_frame_counter = self.test_frame_counter.wrapping_add(1);
                None
            }
        };

        let Some(slot_idx) = self.acquire_upload_slot(&host.device, total_bytes) else {
            if matches!(active_shm, Some(ActiveShmFrame::TriplePinned { .. })) {
                self.release_triple_slot();
            }
            return false;
        };

        // Write pixels directly into mapped D3D12 upload slot (zero intermediate CPU copy for triple-buffer).
        {
            let slot = &self.upload_ring[slot_idx];
            // SAFETY: `slot.mapped` is valid for `slot.capacity >= total_bytes` bytes.
            let dst_buf = unsafe { std::slice::from_raw_parts_mut(slot.mapped, total_bytes) };
            match cfg.mode {
                StreamMode::Test => {
                    write_test_pattern(dst_buf, dst_w, dst_h, dst_row_pitch, dst_kind, self.test_frame_counter);
                }
                StreamMode::Shm => match active_shm {
                    Some(ActiveShmFrame::TriplePinned {
                        offset,
                        len,
                        width,
                        height,
                        stride,
                        pixel_format,
                        flags,
                    }) => {
                        let Some(mapping) = self.shm.as_ref() else {
                            return false;
                        };
                        let flip_y = cfg.flip_y ^ ((flags & FLAG_FLIP_Y) != 0);
                        // SAFETY: slot is exclusively pinned via `reading_slot`, and `offset + len <= mapping.size` was validated.
                        let src_pixels = unsafe { std::slice::from_raw_parts(mapping.ptr.add(offset), len) };
                        pack_frame(
                            src_pixels,
                            width,
                            height,
                            stride as usize,
                            pixel_format,
                            dst_buf,
                            dst_w,
                            dst_h,
                            dst_row_pitch,
                            dst_kind,
                            cfg.scale_mode,
                            flip_y,
                        );
                        self.release_triple_slot();
                    }
                    Some(ActiveShmFrame::LegacyCached) => {
                        let Some(frame) = self.cached.as_ref() else {
                            return false;
                        };
                        let flip_y = cfg.flip_y ^ ((frame.flags & FLAG_FLIP_Y) != 0);
                        pack_frame(
                            &frame.pixels,
                            frame.width,
                            frame.height,
                            frame.stride as usize,
                            frame.pixel_format,
                            dst_buf,
                            dst_w,
                            dst_h,
                            dst_row_pitch,
                            dst_kind,
                            cfg.scale_mode,
                            flip_y,
                        );
                    }
                    None => return false,
                },
                StreamMode::Off => return false,
            }
        }

        // Only now is the upload ready. Let deferred backends drain their
        // pending barriers and mark this list as containing real GPU work.
        before_copy();
        // Record Enhanced Barrier -> CopyTextureRegion -> Enhanced Barrier.
        let sub0 = [0u32, 0, 0, 0, 0, 0];
        let to_copy = Texture {
            sync: [SYNC_ALL, SYNC_COPY],
            access: [entry.access[1], ACCESS_COPY_DEST],
            layout: [entry.layout[1], LAYOUT_COPY_DEST],
            resource: entry.resource,
            sub: sub0,
            flags: 0,
        };
        let back = Texture {
            sync: [SYNC_COPY, entry.sync[1]],
            access: [ACCESS_COPY_DEST, entry.access[1]],
            layout: [LAYOUT_COPY_DEST, entry.layout[1]],
            resource: entry.resource,
            sub: sub0,
            flags: 0,
        };

        record_one_texture_barrier(list7, &to_copy);

        let upload_res = &self.upload_ring[slot_idx].resource;
        let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed pointer never released by `D3D12_TEXTURE_COPY_LOCATION`.
            pResource: unsafe { std::mem::transmute_copy(dst_resource) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let src_loc = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed pointer never released by `D3D12_TEXTURE_COPY_LOCATION`.
            pResource: unsafe { std::mem::transmute_copy(upload_res) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: footprint_format,
                        Width: dst_w,
                        Height: dst_h,
                        Depth: 1,
                        RowPitch: footprint.Footprint.RowPitch,
                    },
                },
            },
        };

        // SAFETY: `list7` is an open direct command list; `dst_resource` is in `COPY_DEST`
        // and alive for the batch; `upload_res` is kept alive in `self.upload_ring`.
        unsafe { list7.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };

        record_one_texture_barrier(list7, &back);
        true
    }

    fn acquire_upload_slot(&mut self, device: &ID3D12Device, min_bytes: usize) -> Option<usize> {
        let aligned_bytes = (min_bytes.max(65_536) + 0xFFFF) & !0xFFFF;
        if self.upload_ring.len() < UPLOAD_RING_SLOTS {
            let slot = create_upload_slot(device, aligned_bytes)?;
            self.upload_ring.push(slot);
            return Some(self.upload_ring.len() - 1);
        }
        let idx = self.upload_cursor % UPLOAD_RING_SLOTS;
        self.upload_cursor = self.upload_cursor.wrapping_add(1);
        if self.upload_ring[idx].capacity < min_bytes {
            self.upload_ring[idx] = create_upload_slot(device, aligned_bytes)?;
        }
        Some(idx)
    }

    fn release_triple_slot(&self) {
        if let Some(mapping) = self.shm.as_ref() {
            if mapping.writable && mapping.size >= SHM_HEADER_SIZE {
                // SAFETY: offset 52 is 4-byte aligned within the 64-byte header.
                unsafe {
                    (&*mapping.ptr.add(52).cast::<AtomicU32>()).store(SLOT_NONE, Ordering::Release);
                }
            }
        }
    }

    // Native phone: reserve just the system toggle while a live host is listening.
    fn reserve_toggle(&self) {
        let ready = self.native_open && larp_core::phone_context_active() && self.config.enabled && self.config.mode == StreamMode::Shm
            && self.last_activity.is_some_and(|t| t.elapsed() < INPUT_HEARTBEAT_LIMIT)
            && self.shm.as_ref().and_then(|m| read_shm_header(m.ptr, m.size))
                .is_some_and(|h| h.flags & FLAG_HUB_READY != 0);
        larp_core::reserve_phone_toggle(ready);
    }

    fn release_input(&self) {
        larp_core::set_phone_input(larp_core::PhoneInput::Game, 0);
        self.acknowledge_input(false);
    }

    // Missing title work may interrupt a live session, never start or extend one.
    // Match the host's phone-close debounce. Explicit idle, stale writers and
    // refused presents still revoke immediately.
    fn consume_native_frame(&mut self, now_ms: u64) -> bool {
        if !larp_core::phone_context_active() {
            self.native_frame = None;
            self.native_open = false;
            self.gap_since = None;
            larp_core::reserve_phone_toggle(false);
            self.release_input();
            if let Some(mapping) = &self.status_shm {
                // LPST (seq=0, last_hit_ms=0) explicitly closes the session.
                // A missed RT alone clears only seq and retains last_hit_ms.
                unsafe {
                    (&*mapping.ptr.add(16).cast::<AtomicU64>()).store(0, Ordering::Release);
                    (&*mapping.ptr.add(8).cast::<AtomicU64>()).store(0, Ordering::Release);
                }
            }
            return false;
        }
        let frame = self.native_frame.take()
            .filter(|_| self.config.enabled && self.config.mode == StreamMode::Shm);
        self.native_open = frame.is_some();
        self.reserve_toggle();
        if let Some(rt) = frame {
            self.publish_rt_hit(now_ms, rt.width, rt.height, rt.format);
            if rt.replaced && self.input_flags().is_some() {
                self.gap_since = None;
                return true;
            }
        } else if let Some(mapping) = &self.status_shm {
            // LPST +8 is aligned. Keep the internal counter monotonic across reopen.
            unsafe { (&*mapping.ptr.add(8).cast::<AtomicU64>()).store(0, Ordering::Release) };
        }
        let since = *self.gap_since.get_or_insert(now_ms);
        if self.input_flags().is_none() || now_ms.saturating_sub(since) >= 100 {
            self.release_input();
        }
        false
    }

    fn finish_present(&self, accepted: bool, copied: bool) {
        use larp_core::PhoneInput;
        let mode = match self.input_flags().filter(|_| self.native_open && accepted && copied && larp_core::phone_context_active()) {
            None => PhoneInput::Game,
            Some(f) if f & FLAG_DESKTOP_BACK == 0 => PhoneInput::Hub,
            Some(f) if f & FLAG_KBM_CANCEL != 0 => PhoneInput::DesktopCancel,
            Some(_) => PhoneInput::Desktop,
        };
        larp_core::set_phone_input(mode, HIJACK_LEASE_MS);
        self.acknowledge_input(mode != PhoneInput::Game);
    }

    fn acknowledge_input(&self, allow: bool) {
        if let Some(m) = &self.shm {
            if m.writable && m.size >= SHM_HEADER_SIZE {
                // LPS1 +56: echo the writer clock only for accepted phone presents.
                // SAFETY: the mapping has an aligned, writable 64-byte header.
                let ack = unsafe { &*m.ptr.add(56).cast::<AtomicU64>() };
                ack.store(if allow { self.last_heartbeat_ms } else { 0 }, Ordering::Release);
            }
        }
    }

    fn input_flags(&self) -> Option<u32> {
        if !self.config.enabled || self.config.mode != StreamMode::Shm
            || !self.last_activity.is_some_and(|t| t.elapsed() < INPUT_HEARTBEAT_LIMIT) {
            return None;
        }
        self.shm.as_ref().and_then(|m| read_shm_header(m.ptr, m.size)).filter(|h| {
            h.frame_seq != 0 && h.flags & FLAG_HIJACK_INPUT != 0
                && h.flags & FLAG_HUB_READY != 0
                && (h.flags & FLAG_SEQLOCK == 0 || h.frame_seq & 1 == 0)
        }).map(|h| h.flags)
    }

    fn poll_shm(&mut self, cfg: &Config, now_ms: u64) -> Option<ActiveShmFrame> {
        if self.shm.is_none() {
            if now_ms.saturating_sub(self.last_shm_open_try_ms) < SHM_RETRY_INTERVAL_MS {
                return None;
            }
            self.last_shm_open_try_ms = now_ms;
            self.shm = open_shm_mapping(&cfg.shm_name);
        }

        let mapping = self.shm.as_ref()?;

        let Some(hdr1) = read_shm_header(mapping.ptr, mapping.size) else {
            // Invalid header; if stale for a while, drop handle so a recreated mapping is picked up.
            self.maybe_drop_stale_mapping(cfg);
            return None;
        };

        if hdr1.heartbeat_ms != self.last_heartbeat_ms {
            self.last_heartbeat_ms = hdr1.heartbeat_ms;
            self.last_activity = Some(Instant::now());
        }

        if hdr1.frame_seq == 0 {
            self.last_frame_seq = 0;
            return None;
        }

        // Fast zero-copy lock-free triple-buffer path.
        if (hdr1.flags & FLAG_TRIPLE_BUFFER) != 0 && mapping.writable {
            let payload_len = (hdr1.stride as usize).saturating_mul(hdr1.height as usize);
            let slot_stride = hdr1.slot_stride as usize;
            let needed = SHM_HEADER_SIZE.saturating_add(slot_stride.saturating_mul(TRIPLE_BUFFER_SLOTS));
            if slot_stride < payload_len || needed > mapping.size {
                return None;
            }

            // Acquire-Verify loop: pin `latest_slot` into `reading_slot` with SeqCst ordering.
            // SAFETY: offsets 48 and 52 are 4-byte aligned within the 64-byte header.
            let latest_atomic = unsafe { &*mapping.ptr.add(48).cast::<AtomicU32>() };
            let reading_atomic = unsafe { &*mapping.ptr.add(52).cast::<AtomicU32>() };
            let mut pinned = SLOT_NONE;
            for _ in 0..4 {
                let cand = latest_atomic.load(Ordering::Acquire);
                if cand >= TRIPLE_BUFFER_SLOTS as u32 {
                    reading_atomic.store(SLOT_NONE, Ordering::Release);
                    return None;
                }
                reading_atomic.store(cand, Ordering::SeqCst);
                if latest_atomic.load(Ordering::Acquire) == cand {
                    pinned = cand;
                    break;
                }
            }
            if pinned == SLOT_NONE {
                reading_atomic.store(SLOT_NONE, Ordering::Release);
                return None;
            }

            let seq_now = read_shm_frame_seq(mapping.ptr);
            if seq_now == 0 {
                reading_atomic.store(SLOT_NONE, Ordering::Release);
                self.last_frame_seq = 0;
                return None;
            }
            if seq_now != self.last_frame_seq {
                self.last_frame_seq = seq_now;
                self.last_activity = Some(Instant::now());
            }

            if cfg.stale_timeout_ms > 0 && (hdr1.flags & FLAG_KEEP_ALIVE_ALWAYS) == 0 {
                let stale = self
                    .last_activity
                    .map(|t| t.elapsed() > Duration::from_millis(cfg.stale_timeout_ms))
                    .unwrap_or(true);
                if stale {
                    reading_atomic.store(SLOT_NONE, Ordering::Release);
                    self.maybe_drop_stale_mapping(cfg);
                    return None;
                }
            }

            return Some(ActiveShmFrame::TriplePinned {
                offset: SHM_HEADER_SIZE + (pinned as usize) * slot_stride,
                len: payload_len,
                width: hdr1.width,
                height: hdr1.height,
                stride: hdr1.stride,
                pixel_format: hdr1.pixel_format,
                flags: hdr1.flags,
            });
        }

        // Legacy single-buffer compatibility path (with scratch buffer + seqlock support).
        let writer_in_progress = (hdr1.flags & FLAG_SEQLOCK) != 0 && (hdr1.frame_seq & 1) != 0;
        if !writer_in_progress && hdr1.frame_seq != self.last_frame_seq {
            let payload_len = (hdr1.stride as usize).saturating_mul(hdr1.height as usize);
            if SHM_HEADER_SIZE.saturating_add(payload_len) <= mapping.size {
                self.scratch_pixels.resize(payload_len, 0);
                // SAFETY: bounds checked against `mapping.size` from `VirtualQuery`.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        mapping.ptr.add(SHM_HEADER_SIZE),
                        self.scratch_pixels.as_mut_ptr(),
                        payload_len,
                    );
                }
                std::sync::atomic::fence(Ordering::Acquire);
                let seq_after = read_shm_frame_seq(mapping.ptr);
                if seq_after == hdr1.frame_seq {
                    self.last_frame_seq = hdr1.frame_seq;
                    self.last_activity = Some(Instant::now());
                    let mut next_pixels = self.cached.take().map(|c| c.pixels).unwrap_or_default();
                    std::mem::swap(&mut next_pixels, &mut self.scratch_pixels);
                    self.cached = Some(CachedFrame {
                        width: hdr1.width,
                        height: hdr1.height,
                        pixel_format: hdr1.pixel_format,
                        stride: hdr1.stride,
                        flags: hdr1.flags,
                        pixels: next_pixels,
                    });
                }
            }
        }

        if self.cached.is_none() {
            return None;
        }

        if cfg.stale_timeout_ms > 0 && (hdr1.flags & FLAG_KEEP_ALIVE_ALWAYS) == 0 {
            let stale = self
                .last_activity
                .map(|t| t.elapsed() > Duration::from_millis(cfg.stale_timeout_ms))
                .unwrap_or(true);
            if stale {
                self.maybe_drop_stale_mapping(cfg);
                return None;
            }
        }

        Some(ActiveShmFrame::LegacyCached)
    }

    fn maybe_drop_stale_mapping(&mut self, cfg: &Config) {
        let drop_after = Duration::from_millis(cfg.stale_timeout_ms.max(5_000));
        let should_drop = self.last_activity.map(|t| t.elapsed() > drop_after).unwrap_or(true);
        if should_drop {
            self.shm = None;
            self.last_frame_seq = 0;
            self.last_heartbeat_ms = 0;
        }
    }

    fn publish_rt_hit(&mut self, now_ms: u64, width: u32, height: u32, format: u32) {
        if self.status_shm.is_none() && !self.status_init_attempted {
            self.status_init_attempted = true;
            self.status_shm = create_status_mapping(DEFAULT_STATUS_SHM_NAME);
        }
        let Some(mapping) = self.status_shm.as_ref() else {
            return;
        };
        self.rt_hit_seq = self.rt_hit_seq.wrapping_add(1).max(1);
        let (wheel_up_seq, wheel_down_seq) = larp_core::phone_wheel_seqs();
        let last_input_kind = larp_core::phone_last_input_kind();
        let locale = larp_core::i18n::language();
        self.last_published_locale = locale;
        let buf = encode_status_block_with_input(
            self.rt_hit_seq,
            now_ms,
            width,
            height,
            format,
            wheel_up_seq,
            wheel_down_seq,
            last_input_kind,
            locale,
        );
        // LPST +64: minutes since midnight plus one. Zero means unavailable.
        let clock = larp_core::PHONE_CLOCK.get().and_then(|read| read()).map_or(0, |m| m + 1);
        // Publish the native frame sequence last so a reader cannot see a new
        // frame number before the accompanying input and locale fields.
        unsafe {
            std::ptr::copy_nonoverlapping(buf.as_ptr(), mapping.ptr, 8);
            std::ptr::copy_nonoverlapping(buf.as_ptr().add(16), mapping.ptr.add(16), 64 - 16);
            (&*mapping.ptr.add(64).cast::<AtomicU32>()).store(clock, Ordering::Release);
            (&*mapping.ptr.add(8).cast::<AtomicU64>()).store(self.rt_hit_seq, Ordering::Release);
        }
    }

    /// Publishes `larp_core::i18n::language()` into `LPST` `+48..64` even while the phone is closed,
    /// so Vice Phone stays in sync with F10 language switches without waiting for the phone RT.
    fn sync_status_locale(&mut self) {
        let locale = larp_core::i18n::language();
        if self.status_shm.is_none() && !self.status_init_attempted {
            self.status_init_attempted = true;
            self.status_shm = create_status_mapping(DEFAULT_STATUS_SHM_NAME);
            if let Some(mapping) = self.status_shm.as_ref() {
                let buf = encode_status_block_with_input(0, 0, 0, 0, 0, 0, 0, 0, locale);
                // SAFETY: `mapping.ptr` is writable for `STATUS_SHM_SIZE` bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(buf.as_ptr(), mapping.ptr, 64);
                    (&*mapping.ptr.add(64).cast::<AtomicU32>()).store(0, Ordering::Release);
                }
                self.last_published_locale = locale;
                return;
            }
        }
        if locale == self.last_published_locale {
            return;
        }
        let Some(mapping) = self.status_shm.as_ref() else {
            return;
        };
        let mut slot = [0u8; 16];
        let bytes = locale.as_bytes();
        let len = bytes.len().min(slot.len());
        slot[..len].copy_from_slice(&bytes[..len]);
        // SAFETY: `mapping.ptr` is writable for `STATUS_SHM_SIZE` (68) bytes; `+48..64` is `game_locale`.
        unsafe {
            std::ptr::copy_nonoverlapping(slot.as_ptr(), mapping.ptr.add(48), slot.len());
        }
        self.last_published_locale = locale;
    }

    fn flush_probe_log(&mut self, now_ms: u64) {
        self.last_probe_flush_ms = now_ms;
        let path = self.resolve_probe_log_path();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "[phone-stream t={:.1}s mode={:?} target={}x{} fmt={} blits={}]",
            now_ms as f64 / 1000.0,
            self.config.mode,
            self.config.target_width,
            self.config.target_height,
            self.config.target_format,
            self.matched_blits_since_log,
        );
        self.matched_blits_since_log = 0;

        if self.probe_counts.is_empty() {
            let _ = writeln!(out, "  (no RT->Read 2D textures observed)");
        } else {
            for (k, count) in &self.probe_counts {
                let _ = writeln!(
                    out,
                    "  {}x{}  fmt={} ({})  after_layout={}  hits={}",
                    k.width,
                    k.height,
                    k.format,
                    format_name(k.format),
                    k.after_layout,
                    count
                );
            }
            self.probe_counts.clear();
        }

        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(out.as_bytes());
        }
    }

    fn resolve_probe_log_path(&self) -> PathBuf {
        if let Some(p) = &self.config.probe_log_path {
            return p.clone();
        }
        if let Some(dir) = self.config_path.as_ref().and_then(|p| p.parent()) {
            return dir.join("phone-stream-probe.log");
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            return dir.join("phone-stream-probe.log");
        }
        PathBuf::from("phone-stream-probe.log")
    }
}

fn record_one_texture_barrier(list7: &ID3D12GraphicsCommandList7, barrier: &Texture) {
    let group = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_TEXTURE,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: std::ptr::from_ref(barrier).cast() },
    };
    // SAFETY: `Texture` has `D3D12_TEXTURE_BARRIER`'s exact layout (`barriers.rs`),
    // `list7` is open, and `barrier.resource` is alive for the batch.
    unsafe { list7.Barrier(&[group]) };
}

fn create_upload_slot(device: &ID3D12Device, capacity: usize) -> Option<UploadSlot> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
        MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: capacity as u64,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };

    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: valid D3D12 upload buffer creation on a live device.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut resource,
            )
            .ok()?;
    }
    let resource = resource?;
    let mut mapped: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: persistently mapping an upload buffer at subresource 0.
    unsafe {
        resource.Map(0, None, Some(&mut mapped)).ok()?;
    }
    if mapped.is_null() {
        return None;
    }
    Some(UploadSlot { resource, mapped: mapped.cast(), capacity })
}

fn create_status_mapping(name: &str) -> Option<StatusMapping> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
    };

    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: valid pagefile-backed named file mapping creation.
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            STATUS_SHM_SIZE as u32,
            wide.as_ptr(),
        )
    };
    if handle.is_null() {
        return None;
    }
    // SAFETY: valid handle returned by `CreateFileMappingW`.
    let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, STATUS_SHM_SIZE) };
    if view.Value.is_null() {
        // SAFETY: cleaning up handle on map failure.
        unsafe { CloseHandle(handle) };
        return None;
    }
    Some(StatusMapping { handle, ptr: view.Value.cast() })
}

fn encode_status_block_with_input(
    rt_hit_seq: u64,
    uptime_ms: u64,
    width: u32,
    height: u32,
    format: u32,
    wheel_up_seq: u32,
    wheel_down_seq: u32,
    last_input_kind: u32,
    locale: &str,
) -> [u8; STATUS_SHM_SIZE] {
    let mut buf = [0u8; STATUS_SHM_SIZE];
    buf[0..4].copy_from_slice(&STATUS_MAGIC);
    buf[4..8].copy_from_slice(&STATUS_VERSION.to_le_bytes());
    buf[8..16].copy_from_slice(&rt_hit_seq.to_le_bytes());
    buf[16..24].copy_from_slice(&uptime_ms.to_le_bytes());
    buf[24..28].copy_from_slice(&width.to_le_bytes());
    buf[28..32].copy_from_slice(&height.to_le_bytes());
    buf[32..36].copy_from_slice(&format.to_le_bytes());
    buf[36..40].copy_from_slice(&wheel_up_seq.to_le_bytes());
    buf[40..44].copy_from_slice(&wheel_down_seq.to_le_bytes());
    buf[44..48].copy_from_slice(&last_input_kind.to_le_bytes());
    let locale_bytes = locale.as_bytes();
    let locale_len = locale_bytes.len().min(16);
    buf[48..48 + locale_len].copy_from_slice(&locale_bytes[..locale_len]);
    buf
}

#[cfg(test)]
fn encode_status_block(rt_hit_seq: u64, uptime_ms: u64, width: u32, height: u32, format: u32) -> [u8; STATUS_SHM_SIZE] {
    encode_status_block_with_input(rt_hit_seq, uptime_ms, width, height, format, 0, 0, 0, "zh-CN")
}

fn open_shm_mapping(name: &str) -> Option<ShmMapping> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Memory::{
        FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MapViewOfFile, OpenFileMappingW,
        UnmapViewOfFile, VirtualQuery,
    };

    if name.is_empty() {
        return None;
    }
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // Prefer read-write mapping so lock-free triple-buffer reader can pin `reading_slot` (+52).
    let mut writable = true;
    // SAFETY: null-terminated UTF-16 name passed to `OpenFileMappingW`.
    let mut handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr()) };
    if handle.is_null() {
        writable = false;
        handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    }
    if handle.is_null() {
        return None;
    }
    let access = if writable { FILE_MAP_ALL_ACCESS } else { FILE_MAP_READ };
    // SAFETY: valid file mapping handle.
    let view = unsafe { MapViewOfFile(handle, access, 0, 0, 0) };
    if view.Value.is_null() {
        // SAFETY: closing handle on failed map.
        unsafe { CloseHandle(handle) };
        return None;
    }

    let mut mbi = std::mem::MaybeUninit::<MEMORY_BASIC_INFORMATION>::zeroed();
    // SAFETY: querying the mapped view address returned by `MapViewOfFile`.
    let queried = unsafe { VirtualQuery(view.Value, mbi.as_mut_ptr(), size_of::<MEMORY_BASIC_INFORMATION>()) };
    let size = if queried != 0 {
        // SAFETY: `VirtualQuery` initialized `mbi`.
        unsafe { mbi.assume_init().RegionSize }
    } else {
        0
    };
    if size < SHM_HEADER_SIZE {
        // SAFETY: cleaning up undersized view and handle.
        unsafe {
            UnmapViewOfFile(view);
            CloseHandle(handle);
        }
        return None;
    }

    Some(ShmMapping { handle, ptr: view.Value.cast(), size, writable })
}

fn read_shm_frame_seq(ptr: *const u8) -> u64 {
    // SAFETY: caller ensures `ptr` is valid for at least `SHM_HEADER_SIZE` bytes and 8-byte aligned;
    // offset 24 is 8-byte aligned.
    unsafe { (&*ptr.add(24).cast::<AtomicU64>()).load(Ordering::Acquire) }
}

fn read_shm_header(ptr: *const u8, mapped_size: usize) -> Option<ShmHeader> {
    if mapped_size < SHM_HEADER_SIZE {
        return None;
    }
    let mut raw = [0u8; SHM_HEADER_SIZE];
    // SAFETY: `mapped_size >= SHM_HEADER_SIZE`; static fields (+0..+24) are immutable after creation,
    // and dynamic fields (+24/+32/+40) are loaded atomically to prevent torn reads.
    unsafe {
        std::ptr::copy_nonoverlapping(ptr, raw.as_mut_ptr(), 24);
        let seq = (&*ptr.add(24).cast::<AtomicU64>()).load(Ordering::Acquire);
        let hb = (&*ptr.add(32).cast::<AtomicU64>()).load(Ordering::Acquire);
        let flags = (&*ptr.add(40).cast::<AtomicU32>()).load(Ordering::Acquire);
        let slot_stride = std::ptr::read_volatile(ptr.add(44).cast::<u32>());
        raw[24..32].copy_from_slice(&seq.to_le_bytes());
        raw[32..40].copy_from_slice(&hb.to_le_bytes());
        raw[40..44].copy_from_slice(&flags.to_le_bytes());
        raw[44..48].copy_from_slice(&slot_stride.to_le_bytes());
    }
    parse_shm_header(&raw, mapped_size)
}

fn parse_shm_header(raw: &[u8], mapped_size: usize) -> Option<ShmHeader> {
    if raw.len() < SHM_HEADER_SIZE || mapped_size < SHM_HEADER_SIZE {
        return None;
    }
    if raw[0..4] != SHM_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(raw[4..8].try_into().ok()?);
    if version != SHM_VERSION {
        return None;
    }
    let width = u32::from_le_bytes(raw[8..12].try_into().ok()?);
    let height = u32::from_le_bytes(raw[12..16].try_into().ok()?);
    if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
        return None;
    }
    let pixel_format = match u32::from_le_bytes(raw[16..20].try_into().ok()?) {
        0 => SrcPixelFormat::Rgba8,
        1 => SrcPixelFormat::Bgra8,
        _ => return None,
    };
    let raw_stride = u32::from_le_bytes(raw[20..24].try_into().ok()?);
    let min_stride = width.checked_mul(4)?;
    let stride = if raw_stride == 0 { min_stride } else { raw_stride };
    if stride < min_stride {
        return None;
    }
    let payload_bytes = (stride as usize).checked_mul(height as usize)?;
    if SHM_HEADER_SIZE.checked_add(payload_bytes)? > mapped_size {
        return None;
    }
    let frame_seq = u64::from_le_bytes(raw[24..32].try_into().ok()?);
    let heartbeat_ms = u64::from_le_bytes(raw[32..40].try_into().ok()?);
    let flags = u32::from_le_bytes(raw[40..44].try_into().ok()?);
    let slot_stride = u32::from_le_bytes(raw[44..48].try_into().ok()?);

    Some(ShmHeader { width, height, pixel_format, stride, frame_seq, heartbeat_ms, flags, slot_stride })
}

#[allow(clippy::too_many_arguments)]
fn pack_frame(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    src_fmt: SrcPixelFormat,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dst_row_pitch: usize,
    dst_kind: DstFormatKind,
    scale_mode: ScaleMode,
    flip_y: bool,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }

    // Fast path: exact dimensions, RGBA8->RGBA8 or BGRA8->BGRA8, no flip.
    let same_8bit = matches!(
        (src_fmt, dst_kind),
        (SrcPixelFormat::Rgba8, DstFormatKind::Rgba8) | (SrcPixelFormat::Bgra8, DstFormatKind::Bgra8)
    );
    if src_w == dst_w && src_h == dst_h && same_8bit && !flip_y {
        let row_bytes = (dst_w as usize) * 4;
        for y in 0..(dst_h as usize) {
            let s_off = y * src_stride;
            let d_off = y * dst_row_pitch;
            if s_off + row_bytes <= src.len() && d_off + row_bytes <= dst.len() {
                dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
            }
        }
        return;
    }

    // Compute source/destination mapping rectangle based on `scale_mode`.
    let (dst_x0, dst_y0, dst_rw, dst_rh, src_x0, src_y0, src_rw, src_rh) =
        compute_scale_rects(src_w, src_h, dst_w, dst_h, scale_mode);

    let bpp = match dst_kind {
        DstFormatKind::Rgba8 | DstFormatKind::Bgra8 | DstFormatKind::Rgb10A2 => 4usize,
        DstFormatKind::Rgba16F => 8usize,
    };

    for dy in 0..dst_h {
        let d_row_off = (dy as usize) * dst_row_pitch;
        let row_len = (dst_w as usize) * bpp;
        if d_row_off + row_len > dst.len() {
            break;
        }
        let d_row = &mut dst[d_row_off..d_row_off + row_len];

        if dy < dst_y0 || dy >= dst_y0 + dst_rh {
            fill_black_row(d_row, dst_kind);
            continue;
        }

        let rel_y = (dy - dst_y0) as u64;
        let mut sy = src_y0 + ((rel_y * (src_rh as u64)) / (dst_rh.max(1) as u64)) as u32;
        if sy >= src_h {
            sy = src_h - 1;
        }
        if flip_y {
            sy = src_h - 1 - sy;
        }
        let s_row_off = (sy as usize) * src_stride;

        if dst_x0 > 0 {
            fill_black_row(&mut d_row[..(dst_x0 as usize) * bpp], dst_kind);
        }
        let dst_x1 = dst_x0 + dst_rw;
        if dst_x1 < dst_w {
            fill_black_row(&mut d_row[(dst_x1 as usize) * bpp..], dst_kind);
        }

        for dx in dst_x0..dst_x1 {
            let rel_x = (dx - dst_x0) as u64;
            let mut sx = src_x0 + ((rel_x * (src_rw as u64)) / (dst_rw.max(1) as u64)) as u32;
            if sx >= src_w {
                sx = src_w - 1;
            }
            let s_off = s_row_off + (sx as usize) * 4;
            let (r, g, b, a) = if s_off + 4 <= src.len() {
                match src_fmt {
                    SrcPixelFormat::Rgba8 => (src[s_off], src[s_off + 1], src[s_off + 2], src[s_off + 3]),
                    SrcPixelFormat::Bgra8 => (src[s_off + 2], src[s_off + 1], src[s_off], src[s_off + 3]),
                }
            } else {
                (0, 0, 0, 255)
            };
            write_pixel(d_row, (dx as usize) * bpp, dst_kind, r, g, b, a);
        }
    }
}

fn compute_scale_rects(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    mode: ScaleMode,
) -> (u32, u32, u32, u32, u32, u32, u32, u32) {
    match mode {
        ScaleMode::Stretch => (0, 0, dst_w, dst_h, 0, 0, src_w, src_h),
        ScaleMode::Fit => {
            let lhs = (src_w as u64) * (dst_h as u64);
            let rhs = (dst_w as u64) * (src_h as u64);
            if lhs >= rhs {
                // Source is wider than destination -> fit width, letterbox top/bottom.
                let rh = (((dst_w as u64) * (src_h as u64)) / (src_w.max(1) as u64)).clamp(1, dst_h as u64) as u32;
                let y0 = (dst_h - rh) / 2;
                (0, y0, dst_w, rh, 0, 0, src_w, src_h)
            } else {
                // Source is taller -> fit height, pillarbox left/right.
                let rw = (((dst_h as u64) * (src_w as u64)) / (src_h.max(1) as u64)).clamp(1, dst_w as u64) as u32;
                let x0 = (dst_w - rw) / 2;
                (x0, 0, rw, dst_h, 0, 0, src_w, src_h)
            }
        }
        ScaleMode::Fill => {
            let lhs = (src_w as u64) * (dst_h as u64);
            let rhs = (dst_w as u64) * (src_h as u64);
            if lhs >= rhs {
                // Source is wider -> crop left/right.
                let cw = (((src_h as u64) * (dst_w as u64)) / (dst_h.max(1) as u64)).clamp(1, src_w as u64) as u32;
                let sx0 = (src_w - cw) / 2;
                (0, 0, dst_w, dst_h, sx0, 0, cw, src_h)
            } else {
                // Source is taller -> crop top/bottom.
                let ch = (((src_w as u64) * (dst_h as u64)) / (dst_w.max(1) as u64)).clamp(1, src_h as u64) as u32;
                let sy0 = (src_h - ch) / 2;
                (0, 0, dst_w, dst_h, 0, sy0, src_w, ch)
            }
        }
    }
}

fn fill_black_row(row: &mut [u8], dst_kind: DstFormatKind) {
    match dst_kind {
        DstFormatKind::Rgba8 | DstFormatKind::Bgra8 => {
            for px in row.chunks_exact_mut(4) {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
                px[3] = 255;
            }
        }
        DstFormatKind::Rgb10A2 => {
            let packed = (3u32 << 30).to_le_bytes();
            for px in row.chunks_exact_mut(4) {
                px.copy_from_slice(&packed);
            }
        }
        DstFormatKind::Rgba16F => {
            let one = f32_to_f16(1.0).to_le_bytes();
            for px in row.chunks_exact_mut(8) {
                px[0..6].fill(0);
                px[6..8].copy_from_slice(&one);
            }
        }
    }
}

#[inline]
fn write_pixel(row: &mut [u8], off: usize, dst_kind: DstFormatKind, r: u8, g: u8, b: u8, a: u8) {
    match dst_kind {
        DstFormatKind::Rgba8 => {
            row[off] = r;
            row[off + 1] = g;
            row[off + 2] = b;
            row[off + 3] = a;
        }
        DstFormatKind::Bgra8 => {
            row[off] = b;
            row[off + 1] = g;
            row[off + 2] = r;
            row[off + 3] = a;
        }
        DstFormatKind::Rgb10A2 => {
            let r10 = ((r as u32) * 1023 + 127) / 255;
            let g10 = ((g as u32) * 1023 + 127) / 255;
            let b10 = ((b as u32) * 1023 + 127) / 255;
            let a2 = ((a as u32) * 3 + 127) / 255;
            let packed = (r10 & 0x3FF) | ((g10 & 0x3FF) << 10) | ((b10 & 0x3FF) << 20) | ((a2 & 0x3) << 30);
            row[off..off + 4].copy_from_slice(&packed.to_le_bytes());
        }
        DstFormatKind::Rgba16F => {
            let rf = f32_to_f16(srgb_u8_to_linear(r));
            let gf = f32_to_f16(srgb_u8_to_linear(g));
            let bf = f32_to_f16(srgb_u8_to_linear(b));
            let af = f32_to_f16(a as f32 / 255.0);
            row[off..off + 2].copy_from_slice(&rf.to_le_bytes());
            row[off + 2..off + 4].copy_from_slice(&gf.to_le_bytes());
            row[off + 4..off + 6].copy_from_slice(&bf.to_le_bytes());
            row[off + 6..off + 8].copy_from_slice(&af.to_le_bytes());
        }
    }
}

fn srgb_u8_to_linear(v: u8) -> f32 {
    let x = v as f32 / 255.0;
    if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) }
}

/// IEEE 754 binary32 -> binary16 encoder (sufficient for normalized [0.0, 1.0] colors).
fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x007F_FFFF;

    if exp == 255 {
        return sign | 0x7C00 | if mant != 0 { 0x0200 } else { 0 };
    }
    let half_exp = exp - 127 + 15;
    if half_exp >= 31 {
        return sign | 0x7C00;
    }
    if half_exp <= 0 {
        if half_exp < -10 {
            return sign;
        }
        let m = (mant | 0x0080_0000) >> (1 - half_exp + 13);
        return sign | (m as u16);
    }
    sign | ((half_exp as u16) << 10) | ((mant >> 13) as u16)
}

fn write_test_pattern(dst: &mut [u8], w: u32, h: u32, row_pitch: usize, dst_kind: DstFormatKind, frame: u64) {
    const BARS: [(u8, u8, u8); 6] = [
        (235, 64, 52),
        (242, 153, 74),
        (242, 201, 76),
        (39, 174, 96),
        (47, 128, 237),
        (155, 81, 224),
    ];
    let bpp = match dst_kind {
        DstFormatKind::Rgba8 | DstFormatKind::Bgra8 | DstFormatKind::Rgb10A2 => 4usize,
        DstFormatKind::Rgba16F => 8usize,
    };
    let bar_h = (h / BARS.len() as u32).max(1);
    let scan_y = ((frame * 6) % (h.max(1) as u64)) as u32;
    let scan_h = (h / 32).max(6);

    for y in 0..h {
        let row_off = (y as usize) * row_pitch;
        let row_len = (w as usize) * bpp;
        if row_off + row_len > dst.len() {
            break;
        }
        let row = &mut dst[row_off..row_off + row_len];
        let in_scan = y >= scan_y && y < scan_y.saturating_add(scan_h);
        let is_border_y = y < 6 || y + 6 >= h;
        let bar_idx = ((y / bar_h) as usize).min(BARS.len() - 1);
        let (br, bg, bb) = BARS[bar_idx];

        for x in 0..w {
            let is_border_x = x < 6 || x + 6 >= w;
            let (r, g, b) = if is_border_y || is_border_x || in_scan { (255, 255, 255) } else { (br, bg, bb) };
            write_pixel(row, (x as usize) * bpp, dst_kind, r, g, b, 255);
        }
    }
}

fn discover_config_path() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("LARP_PHONE_STREAM_CONFIG") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let exe = std::env::current_exe().ok()?;
    let mut dir: Option<&Path> = exe.parent();
    for _ in 0..=3 {
        let Some(d) = dir else { break };
        let candidate = d.join("phone-stream.ini");
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = d.parent();
    }
    None
}

fn parse_config(text: &str) -> Config {
    let mut cfg = Config::default();
    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = unquote(v.trim());
        if key.eq_ignore_ascii_case("enabled") {
            if let Some(b) = parse_switch(val) {
                cfg.enabled = b;
            }
        } else if key.eq_ignore_ascii_case("probe_log") {
            if let Some(b) = parse_switch(val) {
                cfg.probe_log = b;
            }
        } else if key.eq_ignore_ascii_case("probe_log_interval_ms") {
            if let Ok(ms) = val.parse::<u64>() {
                cfg.probe_log_interval_ms = ms.clamp(MIN_PROBE_LOG_INTERVAL_MS, MAX_PROBE_LOG_INTERVAL_MS);
            }
        } else if key.eq_ignore_ascii_case("probe_log_path") {
            cfg.probe_log_path = (!val.is_empty()).then(|| PathBuf::from(val));
        } else if key.eq_ignore_ascii_case("mode") {
            if let Some(m) = parse_mode(val) {
                cfg.mode = m;
            }
        } else if key.eq_ignore_ascii_case("target_width") {
            if let Ok(w) = val.parse::<u32>() {
                cfg.target_width = w;
            }
        } else if key.eq_ignore_ascii_case("target_height") {
            if let Ok(h) = val.parse::<u32>() {
                cfg.target_height = h;
            }
        } else if key.eq_ignore_ascii_case("target_format") {
            if let Ok(f) = val.parse::<u32>() {
                cfg.target_format = f;
            }
        } else if key.eq_ignore_ascii_case("shm_name") {
            if !val.is_empty() {
                cfg.shm_name = val.to_owned();
            }
        } else if key.eq_ignore_ascii_case("stale_timeout_ms") {
            if let Ok(ms) = val.parse::<u64>() {
                cfg.stale_timeout_ms = ms;
            }
        } else if key.eq_ignore_ascii_case("scale_mode") {
            if let Some(s) = parse_scale_mode(val) {
                cfg.scale_mode = s;
            }
        } else if key.eq_ignore_ascii_case("flip_y") {
            if let Some(b) = parse_switch(val) {
                cfg.flip_y = b;
            }
        }
    }
    cfg
}

fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && (b == b'#' || b == b';') {
            return &line[..i];
        }
    }
    line
}

fn unquote(val: &str) -> &str {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') { &val[1..val.len() - 1] } else { val }
}

fn parse_switch(val: &str) -> Option<bool> {
    if val.eq_ignore_ascii_case("1") || val.eq_ignore_ascii_case("true") || val.eq_ignore_ascii_case("on") {
        Some(true)
    } else if val.eq_ignore_ascii_case("0") || val.eq_ignore_ascii_case("false") || val.eq_ignore_ascii_case("off") {
        Some(false)
    } else {
        None
    }
}

fn parse_mode(val: &str) -> Option<StreamMode> {
    if val.eq_ignore_ascii_case("off") || val.eq_ignore_ascii_case("none") {
        Some(StreamMode::Off)
    } else if val.eq_ignore_ascii_case("shm") {
        Some(StreamMode::Shm)
    } else if val.eq_ignore_ascii_case("test") {
        Some(StreamMode::Test)
    } else {
        None
    }
}

fn parse_scale_mode(val: &str) -> Option<ScaleMode> {
    if val.eq_ignore_ascii_case("fit") {
        Some(ScaleMode::Fit)
    } else if val.eq_ignore_ascii_case("fill") {
        Some(ScaleMode::Fill)
    } else if val.eq_ignore_ascii_case("stretch") {
        Some(ScaleMode::Stretch)
    } else {
        None
    }
}

fn format_name(fmt: u32) -> &'static str {
    match DXGI_FORMAT(fmt as i32) {
        DXGI_FORMAT_R8G8B8A8_UNORM => "R8G8B8A8_UNORM",
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => "R8G8B8A8_UNORM_SRGB",
        DXGI_FORMAT_R8G8B8A8_TYPELESS => "R8G8B8A8_TYPELESS",
        DXGI_FORMAT_B8G8R8A8_UNORM => "B8G8R8A8_UNORM",
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => "B8G8R8A8_UNORM_SRGB",
        DXGI_FORMAT_B8G8R8A8_TYPELESS => "B8G8R8A8_TYPELESS",
        DXGI_FORMAT_R10G10B10A2_UNORM => "R10G10B10A2_UNORM",
        DXGI_FORMAT_R10G10B10A2_TYPELESS => "R10G10B10A2_TYPELESS",
        DXGI_FORMAT_R16G16B16A16_FLOAT => "R16G16B16A16_FLOAT",
        DXGI_FORMAT_R16G16B16A16_TYPELESS => "R16G16B16A16_TYPELESS",
        _ => "OTHER",
    }
}

struct HudOverlayState {
    mapping: Option<ShmMapping>,
    next_open_ms: u64,
    last_seq: u64,
    last_heartbeat_val: u64,
    last_heartbeat_seen_ms: u64,
    shown: bool,
    scratch: Vec<u8>,
}

impl Default for HudOverlayState {
    fn default() -> Self {
        Self {
            mapping: None,
            next_open_ms: 0,
            last_seq: 0,
            last_heartbeat_val: 0,
            last_heartbeat_seen_ms: 0,
            shown: false,
            scratch: vec![0u8; HUD_SHM_SIZE],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DecodedHudPacket {
    seq: u64,
    heartbeat_ms: u64,
    visible: bool,
    is_notification: bool,
    anchor: u8,
    priority: u8,
    scale_pct: u16,
    offset_x: i32,
    offset_y: i32,
    accent_rgb: [u8; 3],
    tag: String,
    line1: String,
}

fn decode_hud_packet(raw: &[u8]) -> Option<DecodedHudPacket> {
    if raw.len() < HUD_HEADER_SIZE || raw[0..4] != HUD_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(raw[4..8].try_into().ok()?);
    if version != HUD_VERSION {
        return None;
    }
    let seq = u64::from_le_bytes(raw[8..16].try_into().ok()?);
    let heartbeat_ms = u64::from_le_bytes(raw[16..24].try_into().ok()?);
    let flags = u32::from_le_bytes(raw[24..28].try_into().ok()?);
    let anchor = raw[28];
    let priority = raw[29];
    let scale_pct = u16::from_le_bytes(raw[30..32].try_into().ok()?).clamp(50, 250);
    let offset_x = i32::from_le_bytes(raw[32..36].try_into().ok()?).clamp(-1200, 1200);
    let offset_y = i32::from_le_bytes(raw[36..40].try_into().ok()?).clamp(-1200, 1200);
    let rgb = u32::from_le_bytes(raw[40..44].try_into().ok()?);
    let accent_rgb = if rgb == 0 {
        [255, 46, 147]
    } else {
        [((rgb >> 16) & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, (rgb & 0xFF) as u8]
    };
    let line1_len = u32::from_le_bytes(raw[44..48].try_into().ok()?) as usize;
    let line2_len = u32::from_le_bytes(raw[48..52].try_into().ok()?) as usize;
    let tag_len = u32::from_le_bytes(raw[52..56].try_into().ok()?) as usize;
    let total = HUD_HEADER_SIZE
        .checked_add(tag_len)?
        .checked_add(line1_len)?
        .checked_add(line2_len)?;
    if total > raw.len() {
        return None;
    }
    let tag_start = HUD_HEADER_SIZE;
    let l1_start = tag_start + tag_len;
    let l2_start = l1_start + line1_len;
    let tag = String::from_utf8_lossy(&raw[tag_start..l1_start]).trim().to_string();
    let mut line1 = String::from_utf8_lossy(&raw[l1_start..l2_start]).trim().to_string();
    let line2_raw = String::from_utf8_lossy(&raw[l2_start..total]);
    let line2 = line2_raw.trim();
    if !line2.is_empty() {
        if line1.is_empty() {
            line1 = line2.to_string();
        } else {
            line1.push_str(" · ");
            line1.push_str(line2);
        }
    }
    Some(DecodedHudPacket {
        seq,
        heartbeat_ms,
        visible: (flags & HUD_FLAG_VISIBLE) != 0,
        is_notification: (flags & HUD_FLAG_IS_NOTIFICATION) != 0,
        anchor,
        priority,
        scale_pct,
        offset_x,
        offset_y,
        accent_rgb,
        tag,
        line1,
    })
}

fn truncate_display_cols(s: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut cols = 0usize;
    for c in s.chars() {
        let cw = larp_core::i18n::char_width(c);
        if cols + cw > max_cols {
            if max_cols >= 2 {
                out.push('…');
            }
            break;
        }
        out.push(c);
        cols += cw;
    }
    out
}

fn build_hud_overlay_panel(pkt: &DecodedHudPacket) -> crate::overlay::Panel {
    use crate::overlay::{Band, Panel, Row, Span, Tone};

    let tag_clean = truncate_display_cols(&pkt.tag, 14);
    let body_clean = truncate_display_cols(&pkt.line1, 56);
    let mut spans = Vec::with_capacity(2);
    let mut col = 0u16;

    if !tag_clean.is_empty() {
        let tag_tone = if pkt.is_notification {
            if pkt.priority >= 2 {
                Tone::Rgb([255, 184, 77])
            } else {
                Tone::Rgb(pkt.accent_rgb)
            }
        } else {
            Tone::Rgb(pkt.accent_rgb)
        };
        let tag_text = if pkt.is_notification {
            format!("[{}]", tag_clean)
        } else {
            tag_clean
        };
        let w = larp_core::i18n::display_width(&tag_text) as u16;
        spans.push(Span { column: col, text: tag_text, tone: tag_tone });
        col = col.saturating_add(w).saturating_add(1);
    }

    if !body_clean.is_empty() {
        let w = larp_core::i18n::display_width(&body_clean) as u16;
        spans.push(Span {
            column: col,
            text: body_clean,
            tone: Tone::Heading,
        });
        col = col.saturating_add(w);
    }

    Panel {
        columns: col.max(4),
        rows: vec![Row { band: Band::Plain, spans }],
    }
}

/// Polls `Local\LarpPhoneHud` (`LPHD` seqlock SHM) at most once every 40 ms and drives
/// `crate::overlay`'s dedicated `Place::PhoneHud` single-line capsule.
pub(crate) fn poll_hud_overlay() {
    let now_ms = elapsed_ms();
    let last = LAST_HUD_POLL_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last) < HUD_POLL_INTERVAL_MS {
        return;
    }
    if LAST_HUD_POLL_MS
        .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    if let Ok(mut ps) = STATE.get_or_init(|| Mutex::new(PhoneStreamState::default())).try_lock() {
        ps.sync_status_locale();
    }

    let Ok(mut st) = HUD_STATE.get_or_init(|| Mutex::new(HudOverlayState::default())).try_lock() else {
        return;
    };

    if st.mapping.is_none() {
        if now_ms < st.next_open_ms {
            return;
        }
        st.next_open_ms = now_ms.saturating_add(HUD_REOPEN_INTERVAL_MS);
        let opened = open_shm_mapping(DEFAULT_HUD_SHM_NAME);
        match opened {
            Some(m) if m.size >= HUD_SHM_SIZE => st.mapping = Some(m),
            _ => {
                if st.shown {
                    st.shown = false;
                    crate::overlay::hide_phone_hud();
                }
                return;
            }
        }
    }

    let mapping_ptr: *const u8 = match st.mapping.as_ref() {
        Some(m) if m.size >= HUD_SHM_SIZE && !m.ptr.is_null() => m.ptr,
        _ => return,
    };

    // Fast-path: check seq & heartbeat atomically before copying 4 KiB
    let (seq_now, hb_now) = unsafe {
        let s = (&*mapping_ptr.add(8).cast::<AtomicU64>()).load(Ordering::Acquire);
        let h = (&*mapping_ptr.add(16).cast::<AtomicU64>()).load(Ordering::Acquire);
        (s, h)
    };
    if hb_now != 0 && hb_now != st.last_heartbeat_val {
        st.last_heartbeat_val = hb_now;
        st.last_heartbeat_seen_ms = now_ms;
    }

    if seq_now == 0 || (seq_now & 1) != 0 {
        if st.shown && (hb_now == 0 || now_ms.saturating_sub(st.last_heartbeat_seen_ms) > HUD_STALE_TIMEOUT_MS) {
            st.shown = false;
            st.last_seq = 0;
            crate::overlay::hide_phone_hud();
        }
        return;
    }

    if seq_now == st.last_seq {
        if st.shown && (hb_now == 0 || now_ms.saturating_sub(st.last_heartbeat_seen_ms) > HUD_STALE_TIMEOUT_MS) {
            st.shown = false;
            crate::overlay::hide_phone_hud();
        }
        return;
    }

    // Seqlock read of 4 KiB packet
    let mut decoded: Option<DecodedHudPacket> = None;
    for _ in 0..4 {
        let s1 = unsafe { (&*mapping_ptr.add(8).cast::<AtomicU64>()).load(Ordering::Acquire) };
        if s1 == 0 || (s1 & 1) != 0 {
            continue;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(mapping_ptr, st.scratch.as_mut_ptr(), HUD_SHM_SIZE);
        }
        std::sync::atomic::fence(Ordering::Acquire);
        let s2 = unsafe { (&*mapping_ptr.add(8).cast::<AtomicU64>()).load(Ordering::Acquire) };
        if s1 == s2 {
            decoded = decode_hud_packet(&st.scratch);
            break;
        }
    }

    let Some(pkt) = decoded else {
        return;
    };
    st.last_seq = pkt.seq;
    if pkt.heartbeat_ms != 0 {
        st.last_heartbeat_val = pkt.heartbeat_ms;
        st.last_heartbeat_seen_ms = now_ms;
    }

    let stale = pkt.heartbeat_ms == 0 || now_ms.saturating_sub(st.last_heartbeat_seen_ms) > HUD_STALE_TIMEOUT_MS;
    if !pkt.visible || stale || (pkt.tag.is_empty() && pkt.line1.is_empty()) {
        if st.shown {
            st.shown = false;
            crate::overlay::hide_phone_hud();
        }
        return;
    }

    let panel = build_hud_overlay_panel(&pkt);
    let layout = crate::overlay::PhoneHudLayout {
        anchor: pkt.anchor,
        scale_pct: pkt.scale_pct,
        offset_x: pkt.offset_x,
        offset_y: pkt.offset_y,
        accent_rgb: pkt.accent_rgb,
    };
    crate::overlay::show_phone_hud(panel, layout);
    st.shown = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_header(
        magic: [u8; 4],
        version: u32,
        w: u32,
        h: u32,
        fmt: u32,
        stride: u32,
        seq: u64,
        hb: u64,
        flags: u32,
    ) -> [u8; SHM_HEADER_SIZE] {
        let mut raw = [0u8; SHM_HEADER_SIZE];
        raw[0..4].copy_from_slice(&magic);
        raw[4..8].copy_from_slice(&version.to_le_bytes());
        raw[8..12].copy_from_slice(&w.to_le_bytes());
        raw[12..16].copy_from_slice(&h.to_le_bytes());
        raw[16..20].copy_from_slice(&fmt.to_le_bytes());
        raw[20..24].copy_from_slice(&stride.to_le_bytes());
        raw[24..32].copy_from_slice(&seq.to_le_bytes());
        raw[32..40].copy_from_slice(&hb.to_le_bytes());
        raw[40..44].copy_from_slice(&flags.to_le_bytes());
        raw
    }

    #[test]
    fn parse_config_handles_defaults_comments_and_clamps() {
        let ini = r#"
            # top comment
            enabled = 1
            probe_log = true ; inline comment
            probe_log_interval_ms = 50
            mode = shm
            target_width = 512
            target_height = 1024
            target_format = 28
            shm_name = "Local\MyPhoneFB"
            stale_timeout_ms = 4500
            scale_mode = fill
            flip_y = on
        "#;
        let cfg = parse_config(ini);
        assert!(cfg.enabled);
        assert!(cfg.probe_log);
        assert_eq!(cfg.probe_log_interval_ms, MIN_PROBE_LOG_INTERVAL_MS);
        assert_eq!(cfg.mode, StreamMode::Shm);
        assert_eq!(cfg.target_width, 512);
        assert_eq!(cfg.target_height, 1024);
        assert_eq!(cfg.target_format, 28);
        assert_eq!(cfg.shm_name, r"Local\MyPhoneFB");
        assert_eq!(cfg.stale_timeout_ms, 4500);
        assert_eq!(cfg.scale_mode, ScaleMode::Fill);
        assert!(cfg.flip_y);
    }

    #[test]
    fn parse_shm_header_validates_bounds_and_fields() {
        let ok = make_header(SHM_MAGIC, 1, 64, 128, 0, 0, 42, 999, FLAG_FLIP_Y);
        let parsed = parse_shm_header(&ok, SHM_HEADER_SIZE + 64 * 128 * 4).expect("valid header");
        assert_eq!(parsed.width, 64);
        assert_eq!(parsed.height, 128);
        assert_eq!(parsed.stride, 256);
        assert_eq!(parsed.pixel_format, SrcPixelFormat::Rgba8);
        assert_eq!(parsed.frame_seq, 42);
        assert_eq!(parsed.heartbeat_ms, 999);
        assert_eq!(parsed.flags, FLAG_FLIP_Y);

        // Bad magic
        let bad_magic = make_header(*b"XXXX", 1, 64, 128, 0, 0, 1, 0, 0);
        assert!(parse_shm_header(&bad_magic, 1024 * 1024).is_none());

        // Bad version
        let bad_ver = make_header(SHM_MAGIC, 2, 64, 128, 0, 0, 1, 0, 0);
        assert!(parse_shm_header(&bad_ver, 1024 * 1024).is_none());

        // Stride too small
        let bad_stride = make_header(SHM_MAGIC, 1, 64, 128, 0, 100, 1, 0, 0);
        assert!(parse_shm_header(&bad_stride, 1024 * 1024).is_none());

        // Mapped region too small for payload
        assert!(parse_shm_header(&ok, SHM_HEADER_SIZE + 100).is_none());
    }

    #[test]
    fn pack_frame_swaps_rgba_to_bgra_and_flips_y() {
        // 2x2 RGBA8: row 0 = red, green; row 1 = blue, white
        let src = [
            255, 0, 0, 255, 0, 255, 0, 255, // row 0
            0, 0, 255, 255, 255, 255, 255, 255, // row 1
        ];
        let mut dst = [0u8; 16];
        pack_frame(&src, 2, 2, 8, SrcPixelFormat::Rgba8, &mut dst, 2, 2, 8, DstFormatKind::Bgra8, ScaleMode::Stretch, true);
        // After flip_y, row 0 in dst is src row 1 (blue -> [255,0,0,255] in BGRA, white -> [255,255,255,255])
        assert_eq!(&dst[0..4], &[255, 0, 0, 255]);
        assert_eq!(&dst[4..8], &[255, 255, 255, 255]);
        // Row 1 in dst is src row 0 (red -> [0,0,255,255] in BGRA, green -> [0,255,0,255])
        assert_eq!(&dst[8..12], &[0, 0, 255, 255]);
        assert_eq!(&dst[12..16], &[0, 255, 0, 255]);
    }

    #[test]
    fn pack_frame_fit_letterboxes_correctly() {
        // Source 4x2 (2:1) into dst 4x4 (1:1) -> should occupy rows 1..3, rows 0 and 3 black.
        let src = vec![200u8; 4 * 2 * 4];
        let mut dst = vec![0u8; 4 * 4 * 4];
        pack_frame(&src, 4, 2, 16, SrcPixelFormat::Rgba8, &mut dst, 4, 4, 16, DstFormatKind::Rgba8, ScaleMode::Fit, false);
        assert_eq!(&dst[0..4], &[0, 0, 0, 255]);
        assert_eq!(&dst[16..20], &[200, 200, 200, 200]);
        assert_eq!(&dst[32..36], &[200, 200, 200, 200]);
        assert_eq!(&dst[48..52], &[0, 0, 0, 255]);
    }

    #[test]
    fn pack_frame_converts_rgb10a2_and_rgba16f() {
        let src = [255u8, 0, 0, 255];
        let mut dst10 = [0u8; 4];
        pack_frame(&src, 1, 1, 4, SrcPixelFormat::Rgba8, &mut dst10, 1, 1, 4, DstFormatKind::Rgb10A2, ScaleMode::Stretch, false);
        let packed = u32::from_le_bytes(dst10);
        assert_eq!(packed & 0x3FF, 1023);
        assert_eq!((packed >> 10) & 0x3FF, 0);
        assert_eq!((packed >> 20) & 0x3FF, 0);
        assert_eq!((packed >> 30) & 0x3, 3);

        let mut dst16 = [0u8; 8];
        pack_frame(&src, 1, 1, 4, SrcPixelFormat::Rgba8, &mut dst16, 1, 1, 8, DstFormatKind::Rgba16F, ScaleMode::Stretch, false);
        // 1.0 in IEEE 754 binary16 is 0x3C00
        assert_eq!(u16::from_le_bytes([dst16[0], dst16[1]]), 0x3C00);
        assert_eq!(u16::from_le_bytes([dst16[2], dst16[3]]), 0x0000);
        assert_eq!(u16::from_le_bytes([dst16[4], dst16[5]]), 0x0000);
        assert_eq!(u16::from_le_bytes([dst16[6], dst16[7]]), 0x3C00);
    }

    #[test]
    fn encode_status_block_packs_expected_fields() {
        let blk = encode_status_block(123, 4567, 512, 1024, 28);
        assert_eq!(&blk[0..4], b"LPST");
        assert_eq!(u32::from_le_bytes(blk[4..8].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(blk[8..16].try_into().unwrap()), 123);
        assert_eq!(u64::from_le_bytes(blk[16..24].try_into().unwrap()), 4567);
        assert_eq!(u32::from_le_bytes(blk[24..28].try_into().unwrap()), 512);
        assert_eq!(u32::from_le_bytes(blk[28..32].try_into().unwrap()), 1024);
        assert_eq!(u32::from_le_bytes(blk[32..36].try_into().unwrap()), 28);
        assert_eq!(&blk[48..53], b"zh-CN");
        assert_eq!(blk[53], 0);
    }

    #[test]
    fn test_pattern_fills_border_and_scanline() {
        let mut buf = vec![0u8; 16 * 32 * 4];
        write_test_pattern(&mut buf, 16, 32, 16 * 4, DstFormatKind::Rgba8, 1);
        // Top-left corner is white border
        assert_eq!(&buf[0..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn phone_input_requires_a_fresh_copy_and_successful_present() {
        let mut storage = [0u64; 16];
        let ptr = storage.as_mut_ptr().cast::<u8>();
        let header = make_header(SHM_MAGIC, SHM_VERSION, 4, 4, 1, 16, 0, 123,
            FLAG_HUB_READY | FLAG_HIJACK_INPUT);
        unsafe { std::ptr::copy_nonoverlapping(header.as_ptr(), ptr, SHM_HEADER_SIZE); }
        let mut s = PhoneStreamState::default();
        s.config.enabled = true;
        s.config.mode = StreamMode::Shm;
        s.shm = Some(ShmMapping { handle: std::ptr::null_mut(), ptr, size: 128, writable: true });
        let cfg = s.config.clone();
        let empty = s.poll_shm(&cfg, 100).is_none();
        let check = |state: &PhoneStreamState, accepted, copied| {
            state.finish_present(accepted, copied);
            (larp_core::phone_input_hijacked(), unsafe { (*ptr.add(56).cast::<AtomicU64>()).load(Ordering::Acquire) })
        };
        let idle = check(&s, true, true);
        unsafe { (*ptr.add(24).cast::<AtomicU64>()).store(2, Ordering::Release); }
        let hidden = check(&s, true, true);
        s.status_init_attempted = true; // never touch the live LPST in tests
        let rt = NativePhoneFrame { width: 512, height: 1024, format: 28, replaced: true };
        s.native_frame = Some(rt);
        // Offscreen phone RT with a healthy writer and successful present.
        larp_core::set_phone_context(false);
        assert!(!s.consume_native_frame(90));
        assert_eq!(check(&s, true, true), (false, 0));
        assert!(!larp_core::phone_toggle_reserved());
        larp_core::set_phone_context(true);
        s.native_frame = Some(rt);
        let pending = s.consume_native_frame(100);
        let active = check(&s, true, pending);
        // Same valid pixels and heartbeat, but the next title frame has no RT.
        let absent = s.consume_native_frame(116);
        let retained = larp_core::phone_input_hijacked() && !s.native_open;
        let gap_ack = unsafe { (*ptr.add(56).cast::<AtomicU64>()).load(Ordering::Acquire) };
        assert!(!s.consume_native_frame(216));
        let released = !larp_core::phone_input_hijacked() && !s.native_open;
        let late = check(&s, true, true);
        s.native_frame = Some(NativePhoneFrame { replaced: false, ..rt });
        let native_only = s.consume_native_frame(232);
        let native_visible = s.native_open;
        s.native_frame = Some(rt);
        let reopened = s.consume_native_frame(248);
        assert_eq!(check(&s, true, reopened), (true, 123));
        unsafe { (*ptr.add(24).cast::<AtomicU64>()).store(0, Ordering::Release); }
        assert!(!s.consume_native_frame(264));
        let idle_released = !larp_core::phone_input_hijacked();
        unsafe { (*ptr.add(24).cast::<AtomicU64>()).store(3, Ordering::Release); }
        s.native_frame = Some(rt);
        assert!(s.consume_native_frame(280));
        larp_core::set_phone_context(false);
        assert_eq!(check(&s, true, true), (false, 0));
        assert!(!larp_core::phone_toggle_reserved());
        larp_core::set_phone_context(true);
        let missed = check(&s, true, false);
        let refused = check(&s, false, true);
        s.last_activity = Some(Instant::now() - Duration::from_secs(4));
        let stale = check(&s, true, true);
        std::mem::forget(s.shm.take());
        larp_core::set_phone_context(false);
        assert!(empty && idle_released);
        assert_eq!(active, (true, 123));
        assert!(pending && !absent && retained && released && !native_only && native_visible && reopened);
        assert_eq!(gap_ack, 123);
        assert_eq!([idle, hidden, late, missed, refused, stale], [(false, 0); 6]);
    }

    #[test]
    fn seqlock_odd_frame_preserves_cached_frame_without_flashing() {
        // Aligned backing buffer simulating a live LPS1 shared memory region.
        let mut backing = vec![0u64; (SHM_HEADER_SIZE + 4 * 4 * 4) / 8];
        let ptr = backing.as_mut_ptr().cast::<u8>();
        let size = backing.len() * 8;

        let hdr_even = make_header(
            SHM_MAGIC,
            SHM_VERSION,
            4,
            4,
            1,
            16,
            2,
            100,
            FLAG_HUB_READY | FLAG_HIJACK_INPUT | FLAG_SEQLOCK,
        );
        unsafe {
            std::ptr::copy_nonoverlapping(hdr_even.as_ptr(), ptr, SHM_HEADER_SIZE);
            std::ptr::write_bytes(ptr.add(SHM_HEADER_SIZE), 0xAB, 4 * 4 * 4);
        }

        let mut state = PhoneStreamState::default();
        state.shm = Some(ShmMapping { handle: std::ptr::null_mut(), ptr, size, writable: true });
        let cfg = Config { enabled: true, mode: StreamMode::Shm, ..Config::default() };

        // First stable even frame loads into `cached`.
        assert!(matches!(state.poll_shm(&cfg, 100), Some(ActiveShmFrame::LegacyCached)));
        assert_eq!(state.cached.as_ref().unwrap().pixels, vec![0xAB; 4 * 4 * 4]);

        // Writer marks odd sequence (3) and begins mutating pixels: reader must skip copy & keep 0xAB.
        unsafe {
            (&*ptr.add(24).cast::<AtomicU64>()).store(3, Ordering::Release);
            std::ptr::write_bytes(ptr.add(SHM_HEADER_SIZE), 0x11, 32);
        }
        assert!(matches!(state.poll_shm(&cfg, 120), Some(ActiveShmFrame::LegacyCached)));
        assert_eq!(state.cached.as_ref().unwrap().pixels, vec![0xAB; 4 * 4 * 4]);

        // Writer finishes frame 4: reader atomically swaps in the new frame.
        unsafe {
            std::ptr::write_bytes(ptr.add(SHM_HEADER_SIZE), 0xCD, 4 * 4 * 4);
            (&*ptr.add(24).cast::<AtomicU64>()).store(4, Ordering::Release);
        }
        assert!(matches!(state.poll_shm(&cfg, 140), Some(ActiveShmFrame::LegacyCached)));
        assert_eq!(state.cached.as_ref().unwrap().pixels, vec![0xCD; 4 * 4 * 4]);

        // Avoid UnmapViewOfFile/CloseHandle on stack-backed test pointer.
        std::mem::forget(state.shm.take());
    }

    #[test]
    fn triple_buffer_zero_copy_concurrent_stress_has_zero_tearing() {
        use std::sync::Arc;

        let w = 64u32;
        let h = 64u32;
        let stride = w * 4;
        let payload_len = (stride * h) as usize;
        let slot_stride = (payload_len + 63) & !63;
        let total_bytes = SHM_HEADER_SIZE + slot_stride * TRIPLE_BUFFER_SLOTS;

        let mut backing = vec![0u64; total_bytes.div_ceil(8)];
        let ptr = backing.as_mut_ptr().cast::<u8>();
        let size = backing.len() * 8;

        let mut hdr = make_header(
            SHM_MAGIC,
            SHM_VERSION,
            w,
            h,
            1,
            stride,
            0,
            0,
            FLAG_HUB_READY | FLAG_HIJACK_INPUT | FLAG_TRIPLE_BUFFER,
        );
        hdr[44..48].copy_from_slice(&(slot_stride as u32).to_le_bytes());
        hdr[48..52].copy_from_slice(&0u32.to_le_bytes());
        hdr[52..56].copy_from_slice(&SLOT_NONE.to_le_bytes());
        unsafe {
            std::ptr::copy_nonoverlapping(hdr.as_ptr(), ptr, SHM_HEADER_SIZE);
        }

        let ptr_addr = ptr as usize;
        let done = Arc::new(AtomicBool::new(false));
        let done_w = Arc::clone(&done);

        let writer = std::thread::spawn(move || {
            let p = ptr_addr as *mut u8;
            let mut latest = 0u32;
            for i in 1..=1_500u64 {
                std::sync::atomic::fence(Ordering::SeqCst);
                let reading = unsafe { (&*p.add(52).cast::<AtomicU32>()).load(Ordering::Acquire) };
                let write_slot = (0..TRIPLE_BUFFER_SLOTS as u32)
                    .find(|&s| s != latest && s != reading)
                    .unwrap();
                let fill = ((i % 250) + 1) as u8;
                unsafe {
                    std::ptr::write_bytes(p.add(SHM_HEADER_SIZE + (write_slot as usize) * slot_stride), fill, payload_len);
                    (&*p.add(32).cast::<AtomicU64>()).store(i, Ordering::Relaxed);
                    (&*p.add(48).cast::<AtomicU32>()).store(write_slot, Ordering::Release);
                    (&*p.add(24).cast::<AtomicU64>()).store(i, Ordering::Release);
                }
                latest = write_slot;
            }
            done_w.store(true, Ordering::Release);
        });

        let mut state = PhoneStreamState::default();
        state.shm = Some(ShmMapping { handle: std::ptr::null_mut(), ptr, size, writable: true });
        let cfg = Config { enabled: true, mode: StreamMode::Shm, ..Config::default() };

        let mut verified = 0usize;
        while !done.load(Ordering::Acquire) || verified == 0 {
            if let Some(ActiveShmFrame::TriplePinned { offset, len, .. }) = state.poll_shm(&cfg, 100) {
                let slice = unsafe { std::slice::from_raw_parts(ptr.add(offset), len) };
                let first = slice[0];
                assert!(first != 0, "unexpected zero byte in pinned triple-buffer slot");
                assert!(
                    slice.iter().all(|&b| b == first),
                    "tearing detected inside zero-copy pinned triple-buffer slot!"
                );
                state.release_triple_slot();
                verified += 1;
            }
        }
        writer.join().expect("writer thread");
        assert!(verified > 0);
        std::mem::forget(state.shm.take());
    }

    #[test]
    fn hud_packet_decode_and_single_line_panel_build() {
        let mut buf = vec![0u8; HUD_SHM_SIZE];
        let tag = "红果短剧";
        let line1 = "新剧上线 · 第 10 集";
        buf[0..4].copy_from_slice(&HUD_MAGIC);
        buf[4..8].copy_from_slice(&HUD_VERSION.to_le_bytes());
        buf[8..16].copy_from_slice(&4u64.to_le_bytes());
        buf[16..24].copy_from_slice(&12345u64.to_le_bytes());
        buf[24..28].copy_from_slice(&(HUD_FLAG_VISIBLE | HUD_FLAG_IS_NOTIFICATION).to_le_bytes());
        buf[28] = 0; // top_center
        buf[29] = 1; // normal
        buf[30..32].copy_from_slice(&110u16.to_le_bytes());
        buf[32..36].copy_from_slice(&0i32.to_le_bytes());
        buf[36..40].copy_from_slice(&16i32.to_le_bytes());
        buf[40..44].copy_from_slice(&0x00ff_2e93u32.to_le_bytes());
        buf[44..48].copy_from_slice(&(line1.len() as u32).to_le_bytes());
        buf[48..52].copy_from_slice(&0u32.to_le_bytes());
        buf[52..56].copy_from_slice(&(tag.len() as u32).to_le_bytes());
        buf[HUD_HEADER_SIZE..HUD_HEADER_SIZE + tag.len()].copy_from_slice(tag.as_bytes());
        buf[HUD_HEADER_SIZE + tag.len()..HUD_HEADER_SIZE + tag.len() + line1.len()]
            .copy_from_slice(line1.as_bytes());

        let pkt = decode_hud_packet(&buf).expect("decode hud packet");
        assert!(pkt.visible);
        assert!(pkt.is_notification);
        assert_eq!(pkt.anchor, 0);
        assert_eq!(pkt.scale_pct, 110);
        assert_eq!(pkt.offset_y, 16);
        assert_eq!(pkt.accent_rgb, [255, 46, 147]);
        assert_eq!(pkt.tag, tag);
        assert_eq!(pkt.line1, line1);

        let panel = build_hud_overlay_panel(&pkt);
        assert_eq!(panel.rows.len(), 1);
        assert_eq!(panel.rows[0].spans.len(), 2);
        assert_eq!(panel.rows[0].spans[0].text, "[红果短剧]");
        assert_eq!(panel.rows[0].spans[1].text, line1);
    }
}
