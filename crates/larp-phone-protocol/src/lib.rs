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
pub const STATUS_SHM_SIZE: usize = 64;

pub const LPS1_MAGIC: [u8; 4] = *b"LPS1";
pub const LPS1_VERSION: u32 = 1;
pub const LPST_MAGIC: [u8; 4] = *b"LPST";
pub const LPST_VERSION: u32 = 1;
pub const PHONE_PROTOCOL_VERSION: u32 = 1;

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
pub const TRIPLE_BUFFER_SLOTS: usize = 3;
pub const SLOT_NONE: u32 = u32::MAX;

pub const DEFAULT_STREAM_SHM: &str = r"Local\LarpPhoneStreamFB";
pub const DEFAULT_STATUS_SHM: &str = r"Local\LarpPhoneStatus";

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
}

impl LpstStatus {
    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < 36 || raw[0..4] != LPST_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(raw[4..8].try_into().ok()?);
        if version != LPST_VERSION {
            return None;
        }
        Some(Self {
            rt_hit_seq: u64::from_le_bytes(raw[8..16].try_into().ok()?),
            last_hit_ms: u64::from_le_bytes(raw[16..24].try_into().ok()?),
            width: u32::from_le_bytes(raw[24..28].try_into().ok()?),
            height: u32::from_le_bytes(raw[28..32].try_into().ok()?),
            dxgi_format: u32::from_le_bytes(raw[32..36].try_into().ok()?),
        })
    }
}

/// Optional LarpPhoneApp capabilities declared in `app.json` or WS `hello`.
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

/// The 10 standardized logical keys forwarded to LarpPhoneApps (system toggle R3/H is never forwarded).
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

/// Messages sent from LarpPhone -> App over WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PhoneToAppMessage {
    Welcome {
        protocol_version: u32,
        app_id: String,
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_set: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<serde_json::Value>,
    },
    Input {
        key: LogicalKey,
        phase: String,
        repeat: bool,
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

/// Messages sent from App -> LarpPhone over WebSocket.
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

/// Runtime execution model for a LarpPhoneApp.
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
}

/// Schema-driven setting field types rendered in the LarpPhone Manager UI.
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

/// Static remote catalog entry (`registry.json` in `bramblex/larp-phone-apps`).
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
}
