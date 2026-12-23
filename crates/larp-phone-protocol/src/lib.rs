pub mod ctrl_pipe;
pub mod frame_pipe;
pub mod shm;

pub use ctrl_pipe::{CtrlPipeClient, DEFAULT_CTRL_PIPE};
pub use frame_pipe::{
    DEFAULT_FRAME_PIPE, FramePipeClient, LPF1_FLAG_FLIP_Y, LPF1_FORMAT_BGRA8, LPF1_FORMAT_RGBA8,
    LPF1_HEADER_SIZE, LPF1_MAGIC, LPH1_HEADER_SIZE, LPH1_MAGIC, LPH1_VERSION, Lpf1FrameHeader,
    Lph1Handshake, convert_rgba_to_bgra_in_place, flip_y_in_place,
};

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const DEFAULT_WIDTH: u32 = 512;
pub const DEFAULT_HEIGHT: u32 = 1024;
pub const SHM_HEADER_SIZE: usize = 64;
pub const STATUS_SHM_SIZE: usize = 68;

pub const LPS1_MAGIC: [u8; 4] = *b"LPS1";
pub const LPS1_VERSION: u32 = 1;
pub const LPST_MAGIC: [u8; 4] = *b"LPST";
pub const LPST_VERSION: u32 = 1;
pub const PHONE_PROTOCOL_VERSION: u32 = 1;
/// Additive host feature flags advertised in `PhoneToAppMessage::Welcome`.
pub const HOST_FEATURES: &[&str] = &[
    "hud_overlay_v1",
    "notify_silent_tag",
    "input_mode_v1",
    "i18n_v1",
];

pub const LOCALE_AUTO: &str = "auto";
pub const LOCALE_ZH_CN: &str = "zh-CN";
pub const LOCALE_EN_US: &str = "en-US";

/// Normalizes a user locale preference to `"auto"`, `"zh-CN"`, or `"en-US"`.
pub fn normalize_locale_pref(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("system")
    {
        return LOCALE_AUTO;
    }
    resolve_ui_locale(trimmed)
}

/// Maps any BCP-47 / Windows language tag to a supported host UI locale (`"zh-CN"` or `"en-US"`).
pub fn resolve_ui_locale(tag: &str) -> &'static str {
    let clean = tag
        .trim()
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .replace('_', "-");
    let primary = clean.split('-').next().unwrap_or("");
    if primary.eq_ignore_ascii_case("zh") {
        LOCALE_ZH_CN
    } else {
        LOCALE_EN_US
    }
}

/// Detects the Windows OS preferred UI language via `GetUserPreferredUILanguages`.
pub fn detect_system_locale() -> &'static str {
    #[cfg(windows)]
    {
        const MUI_LANGUAGE_NAME: u32 = 0x8;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserPreferredUILanguages(
                flags: u32,
                count: *mut u32,
                buf: *mut u16,
                buf_len: *mut u32,
            ) -> i32;
        }
        let mut count = 0u32;
        let mut len = 0u32;
        let ok = unsafe {
            GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut count,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if ok != 0 && len > 0 && len <= 4096 {
            let mut buf = vec![0u16; len as usize];
            let ok2 = unsafe {
                GetUserPreferredUILanguages(
                    MUI_LANGUAGE_NAME,
                    &mut count,
                    buf.as_mut_ptr(),
                    &mut len,
                )
            };
            if ok2 != 0 {
                if let Some(first_nul) = buf.iter().position(|&c| c == 0) {
                    if first_nul > 0 {
                        let first = String::from_utf16_lossy(&buf[..first_nul]);
                        return resolve_ui_locale(&first);
                    }
                }
            }
        }
    }
    LOCALE_EN_US
}

/// Scans `<larp_dir>\data\*\settings.ini` for an explicit `language = ...` setting under `[picture]`.
/// Returns `None` if unset or set to `default` / `auto` / `system`.
pub fn detect_larp_settings_locale(larp_dir: &std::path::Path) -> Option<String> {
    let data_dir = larp_dir.join("data");
    let entries = std::fs::read_dir(data_dir).ok()?;
    let mut best: Option<(std::time::SystemTime, String)> = None;
    for entry in entries.flatten() {
        let ini_path = entry.path().join("settings.ini");
        let Ok(raw) = std::fs::read_to_string(&ini_path) else {
            continue;
        };
        if let Some(lang) = parse_larp_settings_language(&raw) {
            let mtime = std::fs::metadata(&ini_path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| mtime >= *t) {
                best = Some((mtime, lang));
            }
        }
    }
    best.map(|(_, lang)| lang)
}

fn parse_larp_settings_language(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let clean = line.split([';', '#']).next().unwrap_or("").trim();
        if clean.is_empty() || clean.starts_with('[') {
            continue;
        }
        let Some((k, v)) = clean.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("language") {
            continue;
        }
        let val = v.trim();
        if val.is_empty()
            || val.eq_ignore_ascii_case("default")
            || val.eq_ignore_ascii_case("auto")
            || val.eq_ignore_ascii_case("system")
        {
            return None;
        }
        return Some(val.to_string());
    }
    None
}

/// Resolves the effective UI locale (`"zh-CN"` or `"en-US"`) from:
/// explicit user preference -> live `LPST` game/larp locale -> `LARP_LANGUAGE` env -> `settings.ini` -> Windows OS locale.
pub fn resolve_effective_locale(
    pref: &str,
    live_game_locale: Option<&str>,
    larp_dir: Option<&std::path::Path>,
) -> &'static str {
    let norm = normalize_locale_pref(pref);
    if norm != LOCALE_AUTO {
        return norm;
    }
    if let Some(live) = live_game_locale.map(str::trim).filter(|s| !s.is_empty()) {
        return resolve_ui_locale(live);
    }
    if let Ok(env_lang) = std::env::var("LARP_LANGUAGE") {
        let trimmed = env_lang.trim();
        if !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("default")
            && !trimmed.eq_ignore_ascii_case("auto")
            && !trimmed.eq_ignore_ascii_case("system")
        {
            return resolve_ui_locale(trimmed);
        }
    }
    if let Some(dir) = larp_dir {
        if let Some(ini_lang) = detect_larp_settings_locale(dir) {
            return resolve_ui_locale(&ini_lang);
        }
    }
    detect_system_locale()
}

pub const PIXEL_FORMAT_RGBA8: u32 = 0;
pub const PIXEL_FORMAT_BGRA8: u32 = 1;

pub const FLAG_KEEP_ALIVE_ALWAYS: u32 = 1 << 0;
pub const FLAG_FLIP_Y: u32 = 1 << 1;
pub const FLAG_HIJACK_INPUT: u32 = 1 << 2;
pub const FLAG_HUB_READY: u32 = 1 << 3;
/// Single-buffer writer uses odd `frame_seq` while copying pixels and even `frame_seq` (>= 2) when stable.
pub const FLAG_SEQLOCK: u32 = 1 << 4;
/// Mapping uses a 3-slot lock-free triple buffer (`+44` slot_stride, `+48` latest_slot, `+52` reading_slot).
pub const FLAG_TRIPLE_BUFFER: u32 = 1 << 5;
/// Desktop permits physical B to reach the native phone while replacement stays active.
pub const FLAG_DESKTOP_BACK: u32 = 1 << 6;
/// Backspace/RMB requests the native cellphone cancel action on the desktop only.
pub const FLAG_KBM_CANCEL: u32 = 1 << 7;
pub const TRIPLE_BUFFER_SLOTS: usize = 3;
pub const SLOT_NONE: u32 = u32::MAX;

pub const DEFAULT_STREAM_SHM: &str = r"Local\LarpPhoneStreamFB";
pub const DEFAULT_STATUS_SHM: &str = r"Local\LarpPhoneStatus";
pub const DEFAULT_HUD_SHM: &str = r"Local\LarpPhoneHud";

pub const HUD_SHM_SIZE: usize = 4096;
pub const HUD_HEADER_SIZE: usize = 64;
pub const HUD_MAX_PAYLOAD_BYTES: usize = HUD_SHM_SIZE - HUD_HEADER_SIZE;
pub const LPHD_MAGIC: [u8; 4] = *b"LPHD";
pub const LPHD_VERSION: u32 = 1;
pub const HUD_FLAG_VISIBLE: u32 = 1 << 0;
pub const HUD_FLAG_IS_NOTIFICATION: u32 = 1 << 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudAnchor {
    #[default]
    TopCenter = 0,
    TopLeft = 1,
    TopRight = 2,
    BottomCenter = 3,
    BottomLeft = 4,
    BottomRight = 5,
}

impl HudAnchor {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::TopLeft,
            2 => Self::TopRight,
            3 => Self::BottomCenter,
            4 => Self::BottomLeft,
            5 => Self::BottomRight,
            _ => Self::TopCenter,
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "top_left" | "tl" => Self::TopLeft,
            "top_right" | "tr" => Self::TopRight,
            "bottom_center" | "bottom_middle" | "bc" => Self::BottomCenter,
            "bottom_left" | "bl" => Self::BottomLeft,
            "bottom_right" | "br" => Self::BottomRight,
            _ => Self::TopCenter,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopCenter => "top_center",
            Self::TopLeft => "top_left",
            Self::TopRight => "top_right",
            Self::BottomCenter => "bottom_center",
            Self::BottomLeft => "bottom_left",
            Self::BottomRight => "bottom_right",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudPriority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
}

impl HudPriority {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Low,
            2 => Self::High,
            _ => Self::Normal,
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "high" | "urgent" => Self::High,
            _ => Self::Normal,
        }
    }
}

/// Parses a `#RRGGBB` (or `RRGGBB`) hex string into `0x00RRGGBB`; returns `0` on invalid input.
pub fn parse_hex_rgb(hex: &str) -> u32 {
    let s = hex.trim().trim_start_matches('#');
    if s.len() != 6 {
        return 0;
    }
    u32::from_str_radix(s, 16).unwrap_or(0) & 0x00FF_FFFF
}

/// Truncates `s` to at most `max_bytes` on a valid UTF-8 character boundary.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Binary packet written into `Local\LarpPhoneHud` (`LPHD` v1) and read by `larp`'s native overlay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HudOverlayPacket {
    pub seq: u64,
    pub heartbeat_ms: u64,
    pub visible: bool,
    pub is_notification: bool,
    pub anchor: HudAnchor,
    pub priority: HudPriority,
    pub scale_pct: u16,
    pub offset_x: i32,
    pub offset_y: i32,
    pub accent_rgb: u32,
    pub tag: String,
    pub line1: String,
    pub line2: String,
}

impl HudOverlayPacket {
    pub fn encode_into(&self, dst: &mut [u8; HUD_SHM_SIZE]) {
        dst.fill(0);
        let tag = truncate_utf8_bytes(self.tag.trim(), 256);
        let line1 = truncate_utf8_bytes(self.line1.trim(), 1536);
        let remain = HUD_MAX_PAYLOAD_BYTES.saturating_sub(tag.len() + line1.len());
        let line2 = truncate_utf8_bytes(self.line2.trim(), remain.min(1536));

        let mut flags = 0u32;
        if self.visible {
            flags |= HUD_FLAG_VISIBLE;
        }
        if self.is_notification {
            flags |= HUD_FLAG_IS_NOTIFICATION;
        }

        let scale_pct = self.scale_pct.clamp(50, 250);
        let offset_x = self.offset_x.clamp(-1200, 1200);
        let offset_y = self.offset_y.clamp(-1200, 1200);

        dst[0..4].copy_from_slice(&LPHD_MAGIC);
        dst[4..8].copy_from_slice(&LPHD_VERSION.to_le_bytes());
        dst[8..16].copy_from_slice(&self.seq.to_le_bytes());
        dst[16..24].copy_from_slice(&self.heartbeat_ms.to_le_bytes());
        dst[24..28].copy_from_slice(&flags.to_le_bytes());
        dst[28] = self.anchor as u8;
        dst[29] = self.priority as u8;
        dst[30..32].copy_from_slice(&scale_pct.to_le_bytes());
        dst[32..36].copy_from_slice(&offset_x.to_le_bytes());
        dst[36..40].copy_from_slice(&offset_y.to_le_bytes());
        dst[40..44].copy_from_slice(&(self.accent_rgb & 0x00FF_FFFF).to_le_bytes());
        dst[44..48].copy_from_slice(&(line1.len() as u32).to_le_bytes());
        dst[48..52].copy_from_slice(&(line2.len() as u32).to_le_bytes());
        dst[52..56].copy_from_slice(&(tag.len() as u32).to_le_bytes());

        let mut cursor = HUD_HEADER_SIZE;
        dst[cursor..cursor + tag.len()].copy_from_slice(tag.as_bytes());
        cursor += tag.len();
        dst[cursor..cursor + line1.len()].copy_from_slice(line1.as_bytes());
        cursor += line1.len();
        dst[cursor..cursor + line2.len()].copy_from_slice(line2.as_bytes());
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < HUD_HEADER_SIZE || raw[0..4] != LPHD_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(raw[4..8].try_into().ok()?);
        if version != LPHD_VERSION {
            return None;
        }
        let seq = u64::from_le_bytes(raw[8..16].try_into().ok()?);
        let heartbeat_ms = u64::from_le_bytes(raw[16..24].try_into().ok()?);
        let flags = u32::from_le_bytes(raw[24..28].try_into().ok()?);
        let anchor = HudAnchor::from_u8(raw[28]);
        let priority = HudPriority::from_u8(raw[29]);
        let scale_pct = u16::from_le_bytes(raw[30..32].try_into().ok()?).clamp(50, 250);
        let offset_x = i32::from_le_bytes(raw[32..36].try_into().ok()?).clamp(-1200, 1200);
        let offset_y = i32::from_le_bytes(raw[36..40].try_into().ok()?).clamp(-1200, 1200);
        let accent_rgb = u32::from_le_bytes(raw[40..44].try_into().ok()?) & 0x00FF_FFFF;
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
        let tag = String::from_utf8_lossy(&raw[tag_start..l1_start]).into_owned();
        let line1 = String::from_utf8_lossy(&raw[l1_start..l2_start]).into_owned();
        let line2 = String::from_utf8_lossy(&raw[l2_start..total]).into_owned();

        Some(Self {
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
            line2,
        })
    }
}

pub const VIRTUAL_HOST_DOMAIN: &str = "larpphone.local";
pub const OS_VIRTUAL_HOST: &str = "os.larpphone.local";
pub const MANAGER_VIRTUAL_HOST: &str = "manager.larpphone.local";

/// Builds the permanent port-free VirtualHost hostname for an app (`<app_id>.larpphone.local`).
pub fn app_virtual_host(app_id: &str) -> String {
    format!("{}.{}", app_id.trim().to_ascii_lowercase(), VIRTUAL_HOST_DOMAIN)
}

/// Builds the permanent port-free Origin URL for an app (`http://<app_id>.larpphone.local`).
pub fn app_virtual_origin(app_id: &str) -> String {
    format!("http://{}", app_virtual_host(app_id))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lps1Header {
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub stride: u32,
    pub frame_seq: u64,
    pub heartbeat_ms: u64,
    pub flags: u32,
}

impl Lps1Header {
    pub fn encode(&self) -> [u8; SHM_HEADER_SIZE] {
        let mut buf = [0u8; SHM_HEADER_SIZE];
        buf[0..4].copy_from_slice(&LPS1_MAGIC);
        buf[4..8].copy_from_slice(&LPS1_VERSION.to_le_bytes());
        buf[8..12].copy_from_slice(&self.width.to_le_bytes());
        buf[12..16].copy_from_slice(&self.height.to_le_bytes());
        buf[16..20].copy_from_slice(&self.pixel_format.to_le_bytes());
        buf[20..24].copy_from_slice(&self.stride.to_le_bytes());
        buf[24..32].copy_from_slice(&self.frame_seq.to_le_bytes());
        buf[32..40].copy_from_slice(&self.heartbeat_ms.to_le_bytes());
        buf[40..44].copy_from_slice(&self.flags.to_le_bytes());
        buf
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < SHM_HEADER_SIZE || raw[0..4] != LPS1_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(raw[4..8].try_into().ok()?);
        if version != LPS1_VERSION {
            return None;
        }
        Some(Self {
            width: u32::from_le_bytes(raw[8..12].try_into().ok()?),
            height: u32::from_le_bytes(raw[12..16].try_into().ok()?),
            pixel_format: u32::from_le_bytes(raw[16..20].try_into().ok()?),
            stride: u32::from_le_bytes(raw[20..24].try_into().ok()?),
            frame_seq: u64::from_le_bytes(raw[24..32].try_into().ok()?),
            heartbeat_ms: u64::from_le_bytes(raw[32..40].try_into().ok()?),
            flags: u32::from_le_bytes(raw[40..44].try_into().ok()?),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LpstStatus {
    pub rt_hit_seq: u64,
    pub last_hit_ms: u64,
    pub width: u32,
    pub height: u32,
    pub dxgi_format: u32,
    /// Monotonic count of upward mouse-wheel ticks swallowed while Vice Phone hijack is active (`+36..40`).
    pub wheel_up_seq: u32,
    /// Monotonic count of downward mouse-wheel ticks swallowed while Vice Phone hijack is active (`+40..44`).
    pub wheel_down_seq: u32,
    /// Last active input device reported by `larp` (`0 = unknown`, `1 = kbm`, `2 = gamepad`, `+44..48`).
    pub last_input_kind: u32,
    /// Active `larp` display language tag (NUL-padded UTF-8/ASCII, e.g. `"zh-CN"`, `"en"`, `+48..64`).
    pub game_locale: [u8; 16],
    /// LPST +64..68 stores minutes since midnight plus one, or zero if unavailable.
    pub game_minutes: Option<u32>,
}

impl LpstStatus {
    pub fn game_locale_str(&self) -> Option<&str> {
        let len = self
            .game_locale
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.game_locale.len());
        let s = std::str::from_utf8(&self.game_locale[..len]).ok()?.trim();
        if s.is_empty() { None } else { Some(s) }
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < 36 || raw[0..4] != LPST_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(raw[4..8].try_into().ok()?);
        if version != LPST_VERSION {
            return None;
        }
        let (wheel_up_seq, wheel_down_seq, last_input_kind) = if raw.len() >= 48 {
            (
                u32::from_le_bytes(raw[36..40].try_into().ok()?),
                u32::from_le_bytes(raw[40..44].try_into().ok()?),
                u32::from_le_bytes(raw[44..48].try_into().ok()?),
            )
        } else {
            (0, 0, 0)
        };
        let mut game_locale = [0u8; 16];
        if raw.len() >= 64 {
            game_locale.copy_from_slice(&raw[48..64]);
        }
        Some(Self {
            rt_hit_seq: u64::from_le_bytes(raw[8..16].try_into().ok()?),
            last_hit_ms: u64::from_le_bytes(raw[16..24].try_into().ok()?),
            width: u32::from_le_bytes(raw[24..28].try_into().ok()?),
            height: u32::from_le_bytes(raw[28..32].try_into().ok()?),
            dxgi_format: u32::from_le_bytes(raw[32..36].try_into().ok()?),
            wheel_up_seq,
            wheel_down_seq,
            last_input_kind,
            game_locale,
            game_minutes: raw.get(64..68)
                .and_then(|b| u32::from_le_bytes(b.try_into().ok()?).checked_sub(1))
                .filter(|&m| m < 1440),
        })
    }
}

/// Active player input device family advertised to Vice Phone Apps for live button-prompt switching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDeviceMode {
    #[default]
    Gamepad,
    Kbm,
    #[serde(other)]
    Unknown,
}

impl InputDeviceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kbm => "kbm",
            Self::Gamepad | Self::Unknown => "gamepad",
        }
    }

    pub fn from_lpst_kind(kind: u32) -> Option<Self> {
        match kind {
            1 => Some(Self::Kbm),
            2 => Some(Self::Gamepad),
            _ => None,
        }
    }
}

/// Optional Vice Phone App capabilities declared in `app.json` or `LarpPhoneCtrl` `hello`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppCapabilities {
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub background_audio: bool,
    #[serde(default)]
    pub disable_hold_exit: bool,
    #[serde(default)]
    pub key_release: bool,
    #[serde(default)]
    pub notifications: bool,
}

impl AppCapabilities {
    pub fn wants_key_release(&self) -> bool {
        self.key_release || self.disable_hold_exit
    }

    pub fn merge_with(self, other: Self) -> Self {
        Self {
            autostart: self.autostart || other.autostart,
            background_audio: self.background_audio || other.background_audio,
            disable_hold_exit: self.disable_hold_exit || other.disable_hold_exit,
            key_release: self.key_release || other.key_release,
            notifications: self.notifications || other.notifications,
        }
    }
}

/// The 10 standardized logical keys forwarded to Vice Phone Apps (system toggle R3/H is never forwarded).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogicalKey {
    Up,
    Down,
    Left,
    Right,
    Confirm,
    Back,
    Fn1,
    Fn2,
    Lb,
    Rb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleState {
    Focus,
    Blur,
    Suspend,
    Terminate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFocusAction {
    Acquire,
    Release,
}

/// Messages sent from Vice Phone -> App over `LarpPhoneCtrl` duplex NDJSON Named Pipe.
/// Clients MUST ignore unknown `type` values and unknown JSON fields for forward compatibility.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PhoneToAppMessage {
    Welcome {
        protocol_version: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_version: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        app_id: String,
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_mode: Option<InputDeviceMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locale: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_set: Option<String>,
        #[serde(default, alias = "profile", skip_serializing_if = "Option::is_none")]
        settings: Option<serde_json::Value>,
    },
    Input {
        key: LogicalKey,
        phase: String,
        repeat: bool,
    },
    InputMode {
        mode: InputDeviceMode,
    },
    Locale {
        locale: String,
    },
    Lifecycle {
        state: LifecycleState,
    },
    ConfigUpdate {
        profile_set: String,
        settings: serde_json::Value,
    },
    Ping {
        ts: u64,
    },
}

/// Messages sent from App -> Vice Phone over `LarpPhoneCtrl` duplex NDJSON Named Pipe.
/// Host MUST ignore unknown `type` values and unknown JSON fields for forward compatibility.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppToPhoneMessage {
    Hello {
        #[serde(default = "default_proto_ver")]
        protocol_version: u32,
        app_id: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        accent: Option<String>,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        disable_hold_exit: Option<bool>,
        #[serde(default)]
        background_audio: Option<bool>,
        #[serde(default)]
        key_release: Option<bool>,
        #[serde(default)]
        capabilities: Option<AppCapabilities>,
    },
    Exit {
        #[serde(default)]
        reason: Option<String>,
    },
    AudioFocus {
        action: AudioFocusAction,
    },
    Toast {
        text: String,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    Notification {
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        badge_count: Option<u32>,
        #[serde(default)]
        priority: Option<String>,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default)]
        silent: Option<bool>,
        #[serde(default)]
        tag: Option<String>,
    },
    Pong {
        #[serde(default)]
        ts: u64,
    },
}

fn default_proto_ver() -> u32 {
    PHONE_PROTOCOL_VERSION
}

fn default_schema_version() -> u32 {
    1
}

fn default_app_version() -> String {
    "0.1.0".to_string()
}

pub fn default_accent() -> String {
    "#3b82f6".to_string()
}

pub fn default_true() -> bool {
    true
}

fn default_user_agent() -> String {
    "ios".to_string()
}

fn default_fps() -> u32 {
    30
}

fn default_login_width() -> u32 {
    520
}

fn default_login_height() -> u32 {
    900
}

fn default_ready_timeout_ms() -> u64 {
    15_000
}

/// Runtime execution model for a Vice Phone App.
/// Defaults to `WebApp`; only apps explicitly declaring `"runtime": "native"` use native direct-SHM execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppRuntime {
    #[default]
    Webapp,
    Native,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoginWindowSpec {
    #[serde(default)]
    pub title: String,
    #[serde(default = "default_login_width")]
    pub width: u32,
    #[serde(default = "default_login_height")]
    pub height: u32,
}

impl Default for LoginWindowSpec {
    fn default() -> Self {
        Self {
            title: String::new(),
            width: default_login_width(),
            height: default_login_height(),
        }
    }
}

/// Optional managed local backend launched by `larp-phone webapp-host` (Python / Node / bundled `.exe`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WebAppBackendSpec {
    #[serde(default)]
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    /// `0` (default) = allocate an ephemeral free TCP port; `> 0` = fixed port.
    #[serde(default)]
    pub port: u16,
    /// When `port > 0` is already in use, automatically fall back to an ephemeral port if true.
    #[serde(default)]
    pub port_fallback: bool,
    /// In hybrid mode (`static_dir` + `backend`), forward only requests matching this prefix (e.g. `"/api"`).
    /// Empty string forwards all paths to the backend.
    #[serde(default)]
    pub api_prefix: String,
    /// Optional HTTP readiness probe path (e.g. `"/health"`). Empty = TCP connect readiness check.
    #[serde(default)]
    pub ready_path: String,
    #[serde(default = "default_ready_timeout_ms")]
    pub ready_timeout_ms: u64,
    #[serde(default = "default_true")]
    pub start_in_login_mode: bool,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Declarative WebApp configuration inside `app.json` (used when `runtime == AppRuntime::Webapp`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebAppSpec {
    /// Entry URL (`https://...` for remote websites, or relative path like `"/phone"` / `""` for VirtualHost).
    #[serde(default)]
    pub url: String,
    /// Optional desktop login/settings window URL (remote URL or VirtualHost path).
    #[serde(default)]
    pub login_url: String,
    #[serde(default)]
    pub login_window: LoginWindowSpec,
    /// Optional relative directory inside the `.lpa` package served at `http://<app_id>.larpphone.local/`.
    #[serde(default)]
    pub static_dir: String,
    /// `"ios"` | `"android"` | `"desktop"` | custom User-Agent string.
    #[serde(default = "default_user_agent")]
    pub user_agent: String,
    #[serde(default = "default_true")]
    pub autoplay: bool,
    #[serde(default = "default_fps")]
    pub fps: u32,
    #[serde(default = "default_true")]
    pub auto_audio_focus: bool,
    #[serde(default = "default_true")]
    pub auto_mute_on_blur: bool,
    #[serde(default)]
    pub scripts: Vec<String>,
    #[serde(default)]
    pub styles: Vec<String>,
    #[serde(default)]
    pub reload_url_on_settings: Vec<String>,
    #[serde(default)]
    pub backend: Option<WebAppBackendSpec>,
}

impl Default for WebAppSpec {
    fn default() -> Self {
        Self {
            url: String::new(),
            login_url: String::new(),
            login_window: LoginWindowSpec::default(),
            static_dir: String::new(),
            user_agent: default_user_agent(),
            autoplay: true,
            fps: default_fps(),
            auto_audio_focus: true,
            auto_mute_on_blur: true,
            scripts: Vec::new(),
            styles: Vec::new(),
            reload_url_on_settings: Vec::new(),
            backend: None,
        }
    }
}

/// Process launch specification for explicit `"runtime": "native"` apps inside `app.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppEntrySpec {
    #[serde(default)]
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub login_args: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    /// Optional environment variables injected into the native process (supports `{{data_dir}}`, `{{app_dir}}`, `{{<setting>}}`).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Schema-driven setting field types rendered in the Vice Phone Manager UI.
/// Unknown future field types deserialize into `Unknown` so older hosts never reject newer manifests.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingFieldType {
    #[default]
    String,
    Number,
    Bool,
    Select,
    Path,
    Secret,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SettingSchemaField {
    pub key: String,
    pub label: String,
    #[serde(rename = "type", default)]
    pub field_type: SettingFieldType,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default: serde_json::Value,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
}

/// Static manifest stored at `apps/<id>/app.json` (and `.lpa` archive root).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    #[serde(default = "default_app_version")]
    pub version: String,
    #[serde(default = "default_proto_ver", alias = "min_hub_protocol")]
    pub min_phone_protocol: u32,
    #[serde(default)]
    pub runtime: AppRuntime,
    pub name: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub entry: AppEntrySpec,
    #[serde(default)]
    pub webapp: Option<WebAppSpec>,
    #[serde(default)]
    pub capabilities: AppCapabilities,
    #[serde(default)]
    pub settings_schema: Vec<SettingSchemaField>,
}

impl AppManifest {
    pub fn has_login(&self) -> bool {
        match self.runtime {
            AppRuntime::Webapp => self
                .webapp
                .as_ref()
                .is_some_and(|w| !w.login_url.trim().is_empty()),
            AppRuntime::Native => !self.entry.login_args.is_empty(),
        }
    }
}

/// Writable per-app user profile persisted at `profiles/<active_profile>/<id>.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppProfile {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub sort_order: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_cmd_override: Option<String>,
    #[serde(default)]
    pub settings: serde_json::Map<String, serde_json::Value>,
}

impl Default for AppProfile {
    fn default() -> Self {
        Self {
            enabled: true,
            sort_order: 0,
            name_override: None,
            subtitle_override: None,
            accent_override: None,
            launch_cmd_override: None,
            settings: serde_json::Map::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppSource {
    Installed,
    Ephemeral,
}

/// Static remote catalog entry (`registry.json` in `bramblex/vice-phone-apps`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default = "default_proto_ver")]
    pub min_phone_protocol: u32,
    #[serde(default)]
    pub runtime: AppRuntime,
    #[serde(default)]
    pub accent: String,
    pub download_url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub has_login: bool,
}

/// Expands `{{port}}`, `{{data_dir}}`, `{{app_dir}}`, and `{{<setting_key>}}` placeholders.
pub fn render_template(
    template: &str,
    settings: &serde_json::Value,
    port: Option<u16>,
    data_dir: &str,
    app_dir: &str,
) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = after_open[..end].trim();
        let val = match key {
            "port" => port.map(|p| p.to_string()).unwrap_or_default(),
            "data_dir" => data_dir.to_string(),
            "app_dir" => app_dir.to_string(),
            other => settings
                .get(other)
                .map(|v| match v {
                    serde_json::Value::String(s) => s.trim().to_string(),
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::Bool(b) => b.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default(),
        };
        out.push_str(&val);
        rest = &after_open[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Resolves a WebApp `url` or `login_url` against `http://<app_id>.larpphone.local` when relative.
pub fn resolve_webapp_url(
    raw_template: &str,
    app_id: &str,
    settings: &serde_json::Value,
    port: Option<u16>,
    data_dir: &str,
    app_dir: &str,
) -> String {
    let rendered = render_template(raw_template, settings, port, data_dir, app_dir);
    let trimmed = rendered.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    let origin = app_virtual_origin(app_id);
    if trimmed.is_empty() || trimmed == "/" {
        return format!("{origin}/");
    }
    if trimmed.starts_with('/') {
        format!("{origin}{trimmed}")
    } else {
        format!("{origin}/{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lps1_roundtrip() {
        let hdr = Lps1Header {
            width: 512,
            height: 1024,
            pixel_format: PIXEL_FORMAT_BGRA8,
            stride: 2048,
            frame_seq: 42,
            heartbeat_ms: 123456,
            flags: FLAG_HIJACK_INPUT | FLAG_HUB_READY | FLAG_TRIPLE_BUFFER,
        };
        let raw = hdr.encode();
        assert_eq!(Lps1Header::decode(&raw), Some(hdr));
    }

    #[test]
    fn manifest_defaults_to_webapp_runtime() {
        let json = r#"{
            "id": "demo-web",
            "name": "Demo Web",
            "webapp": {
                "url": "/phone",
                "backend": { "cmd": "python", "args": ["server.py", "--port", "{{port}}"] }
            }
        }"#;
        let mf: AppManifest = serde_json::from_str(json).expect("parse manifest");
        assert_eq!(mf.runtime, AppRuntime::Webapp);
        assert!(!mf.has_login());
    }

    #[test]
    fn manifest_explicit_native_runtime() {
        let json = r#"{
            "id": "gba-emu",
            "runtime": "native",
            "name": "GBA",
            "entry": { "cmd": "gba.exe", "args": ["--gta6-phone"] }
        }"#;
        let mf: AppManifest = serde_json::from_str(json).expect("parse manifest");
        assert_eq!(mf.runtime, AppRuntime::Native);
    }

    #[test]
    fn template_and_virtual_host_resolution() {
        let settings = serde_json::json!({ "room_id": "165717", "volume": 60 });
        assert_eq!(
            resolve_webapp_url("https://live.bilibili.com/h5/{{room_id}}", "bili-live", &settings, None, "", ""),
            "https://live.bilibili.com/h5/165717"
        );
        assert_eq!(
            resolve_webapp_url("/phone", "my-app", &settings, Some(45678), "", ""),
            "http://my-app.larpphone.local/phone"
        );
        assert_eq!(
            resolve_webapp_url("", "notes", &settings, None, "", ""),
            "http://notes.larpphone.local/"
        );
        assert_eq!(
            render_template("--port {{port}} --data {{data_dir}}", &settings, Some(8088), "C:\\data", "C:\\app"),
            "--port 8088 --data C:\\data"
        );
    }

    #[test]
    fn ws_message_serde_roundtrip() {
        let msg = PhoneToAppMessage::Input {
            key: LogicalKey::Rb,
            phase: "press".into(),
            repeat: false,
        };
        let text = serde_json::to_string(&msg).unwrap();
        assert!(text.contains(r#""type":"input""#));
        assert!(text.contains(r#""key":"rb""#));
        let back: PhoneToAppMessage = serde_json::from_str(&text).unwrap();
        match back {
            PhoneToAppMessage::Input { key, phase, repeat } => {
                assert_eq!(key, LogicalKey::Rb);
                assert_eq!(phase, "press");
                assert!(!repeat);
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn hud_overlay_packet_roundtrip_and_utf8_truncation() {
        let pkt = HudOverlayPacket {
            seq: 42,
            heartbeat_ms: 123_456,
            visible: true,
            is_notification: true,
            anchor: HudAnchor::TopCenter,
            priority: HudPriority::High,
            scale_pct: 125,
            offset_x: -40,
            offset_y: 24,
            accent_rgb: parse_hex_rgb("#ff2e93"),
            tag: "红果短剧".into(),
            line1: "新剧更新通知".into(),
            line2: "第 12 集已上线".into(),
        };
        let mut buf = [0u8; HUD_SHM_SIZE];
        pkt.encode_into(&mut buf);
        let back = HudOverlayPacket::decode(&buf).expect("decode hud packet");
        assert_eq!(back, pkt);
        assert_eq!(back.accent_rgb, 0x00ff_2e93);

        let long_cn = "歌词测试".repeat(600);
        let trunc = truncate_utf8_bytes(&long_cn, 100);
        assert!(trunc.len() <= 100);
        assert!(std::str::from_utf8(trunc.as_bytes()).is_ok());
    }

    #[test]
    fn forward_compat_unknown_setting_type_welcome_settings_and_lpf1_lps1_format_parity() {
        assert_eq!(LPF1_FORMAT_RGBA8 as u32, PIXEL_FORMAT_RGBA8);
        assert_eq!(LPF1_FORMAT_BGRA8 as u32, PIXEL_FORMAT_BGRA8);

        let mf_json = r##"{
            "schema_version": 1,
            "id": "future-app",
            "name": "Future",
            "webapp": { "url": "/index.html" },
            "settings_schema": [
                { "key": "accent", "label": "Color", "type": "color_picker", "default": "#ff00ff" }
            ],
            "future_extra_field": { "nested": true }
        }"##;
        let mf: AppManifest = serde_json::from_str(mf_json).expect("older host must tolerate unknown setting type");
        assert_eq!(mf.settings_schema[0].field_type, SettingFieldType::Unknown);

        let welcome_new = PhoneToAppMessage::Welcome {
            protocol_version: PHONE_PROTOCOL_VERSION,
            host_version: Some("1.0.0-alpha.1".into()),
            features: HOST_FEATURES.iter().map(|s| s.to_string()).collect(),
            app_id: "demo".into(),
            active: true,
            input_mode: Some(InputDeviceMode::Kbm),
            locale: Some(LOCALE_ZH_CN.into()),
            profile_set: Some("default".into()),
            settings: Some(serde_json::json!({ "volume": 50 })),
        };
        let encoded = serde_json::to_string(&welcome_new).unwrap();
        assert!(encoded.contains(r#""settings":{"volume":50}"#));
        assert!(encoded.contains(r#""host_version":"1.0.0-alpha.1""#));
        assert!(encoded.contains(r#""input_mode":"kbm""#));
        assert!(encoded.contains(r#""locale":"zh-CN""#));
        assert!(HOST_FEATURES.contains(&"i18n_v1"));

        let locale_msg = PhoneToAppMessage::Locale {
            locale: LOCALE_EN_US.into(),
        };
        let locale_txt = serde_json::to_string(&locale_msg).unwrap();
        assert_eq!(locale_txt, r#"{"type":"locale","locale":"en-US"}"#);
        let parsed_locale: PhoneToAppMessage = serde_json::from_str(&locale_txt).unwrap();
        assert!(matches!(
            parsed_locale,
            PhoneToAppMessage::Locale { ref locale } if locale == LOCALE_EN_US
        ));

        let mode_msg = PhoneToAppMessage::InputMode {
            mode: InputDeviceMode::Kbm,
        };
        let mode_txt = serde_json::to_string(&mode_msg).unwrap();
        assert_eq!(mode_txt, r#"{"type":"input_mode","mode":"kbm"}"#);
        let parsed_mode: PhoneToAppMessage = serde_json::from_str(&mode_txt).unwrap();
        assert!(matches!(
            parsed_mode,
            PhoneToAppMessage::InputMode {
                mode: InputDeviceMode::Kbm
            }
        ));

        let mut lpst = [0u8; STATUS_SHM_SIZE];
        lpst[0..4].copy_from_slice(&LPST_MAGIC);
        lpst[4..8].copy_from_slice(&LPST_VERSION.to_le_bytes());
        lpst[8..16].copy_from_slice(&9u64.to_le_bytes());
        lpst[36..40].copy_from_slice(&3u32.to_le_bytes());
        lpst[40..44].copy_from_slice(&7u32.to_le_bytes());
        lpst[44..48].copy_from_slice(&1u32.to_le_bytes());
        lpst[48..53].copy_from_slice(b"zh-CN");
        let st = LpstStatus::decode(&lpst).expect("decode extended lpst");
        assert_eq!((st.wheel_up_seq, st.wheel_down_seq, st.last_input_kind), (3, 7, 1));
        assert_eq!(st.game_locale_str(), Some("zh-CN"));
        assert_eq!(st.game_minutes, None);
        assert_eq!(LpstStatus::decode(&lpst[..64]).unwrap().game_minutes, None);
        for (wire, expected) in [(1u32, Some(0)), (1440, Some(1439)), (1441, None), (0, None)] {
            lpst[64..68].copy_from_slice(&wire.to_le_bytes());
            assert_eq!(LpstStatus::decode(&lpst).unwrap().game_minutes, expected);
        }
        assert_eq!(InputDeviceMode::from_lpst_kind(st.last_input_kind), Some(InputDeviceMode::Kbm));

        assert_eq!(normalize_locale_pref(""), LOCALE_AUTO);
        assert_eq!(normalize_locale_pref("auto"), LOCALE_AUTO);
        assert_eq!(normalize_locale_pref("zh-TW"), LOCALE_ZH_CN);
        assert_eq!(normalize_locale_pref("en"), LOCALE_EN_US);
        assert_eq!(resolve_ui_locale("zh-Hans"), LOCALE_ZH_CN);
        assert_eq!(resolve_ui_locale("de-DE"), LOCALE_EN_US);
        assert_eq!(resolve_effective_locale("auto", Some("zh-TW"), None), LOCALE_ZH_CN);
        assert_eq!(resolve_effective_locale("auto", Some("en"), None), LOCALE_EN_US);
        assert_eq!(resolve_effective_locale("en-US", Some("zh-CN"), None), LOCALE_EN_US);
        assert_eq!(
            parse_larp_settings_language("[picture]\n; comment\nlanguage = zh-CN\n"),
            Some("zh-CN".into())
        );
        assert_eq!(
            parse_larp_settings_language("[picture]\nlanguage = default\n"),
            None
        );

        let legacy_welcome = r#"{"type":"welcome","protocol_version":1,"app_id":"demo","active":true,"profile":{"volume":30}}"#;
        let parsed: PhoneToAppMessage = serde_json::from_str(legacy_welcome).unwrap();
        match parsed {
            PhoneToAppMessage::Welcome { settings, .. } => {
                assert_eq!(settings, Some(serde_json::json!({ "volume": 30 })));
            }
            _ => panic!("expected Welcome"),
        }
    }
}
