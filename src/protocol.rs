use serde::{Deserialize, Serialize};

pub const DEFAULT_WIDTH: u32 = 512;
pub const DEFAULT_HEIGHT: u32 = 1024;
pub const SHM_HEADER_SIZE: usize = 64;
pub const STATUS_SHM_SIZE: usize = 64;

pub const LPS1_MAGIC: [u8; 4] = *b"LPS1";
pub const LPS1_VERSION: u32 = 1;
pub const LPST_MAGIC: [u8; 4] = *b"LPST";
pub const LPST_VERSION: u32 = 1;
pub const HUB_PROTOCOL_VERSION: u32 = 1;

pub const PIXEL_FORMAT_RGBA8: u32 = 0;
pub const PIXEL_FORMAT_BGRA8: u32 = 1;

pub const FLAG_KEEP_ALIVE_ALWAYS: u32 = 1 << 0;
pub const FLAG_FLIP_Y: u32 = 1 << 1;
pub const FLAG_HIJACK_INPUT: u32 = 1 << 2;
pub const FLAG_HUB_READY: u32 = 1 << 3;
/// Writer uses odd `frame_seq` while copying pixels and even `frame_seq` (>= 2) when stable.
pub const FLAG_SEQLOCK: u32 = 1 << 4;
/// Mapping uses a 3-slot lock-free triple buffer (`+44` slot_stride, `+48` latest_slot, `+52` reading_slot).
pub const FLAG_TRIPLE_BUFFER: u32 = 1 << 5;
pub const TRIPLE_BUFFER_SLOTS: usize = 3;
pub const SLOT_NONE: u32 = u32::MAX;

pub const DEFAULT_STREAM_SHM: &str = r"Local\LarpPhoneStreamFB";
pub const DEFAULT_STATUS_SHM: &str = r"Local\LarpPhoneStatus";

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

/// Optional plugin capabilities declared via `plugin.json` manifest or WS `hello`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCapabilities {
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

impl PluginCapabilities {
    /// Returns true if this plugin expects `"release"` input phases (action games / emulators).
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

/// The 10 standardized logical keys forwarded to plugins (system toggle key R3/H is never forwarded).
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

/// Messages sent from Phone Hub -> Plugin over WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubToPluginMessage {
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

/// Messages sent from Plugin -> Phone Hub over WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginToHubMessage {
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
        shm_name: Option<String>,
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
        capabilities: Option<PluginCapabilities>,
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
    HUB_PROTOCOL_VERSION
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
            stride: 512 * 4,
            frame_seq: 42,
            heartbeat_ms: 987654,
            flags: FLAG_HIJACK_INPUT | FLAG_HUB_READY,
        };
        let encoded = hdr.encode();
        let decoded = Lps1Header::decode(&encoded).expect("valid header");
        assert_eq!(decoded, hdr);
    }

    #[test]
    fn ws_message_serde_roundtrip() {
        let input = HubToPluginMessage::Input {
            key: LogicalKey::Confirm,
            phase: "press".into(),
            repeat: false,
        };
        let text = serde_json::to_string(&input).unwrap();
        assert!(text.contains(r#""type":"input""#));
        assert!(text.contains(r#""key":"confirm""#));

        let hello_raw = r#"{"type":"hello","app_id":"hghub","shm_name":"Local\\LarpPhoneApp_hghub"}"#;
        let parsed: PluginToHubMessage = serde_json::from_str(hello_raw).unwrap();
        match parsed {
            PluginToHubMessage::Hello {
                app_id,
                protocol_version,
                shm_name,
                capabilities,
                ..
            } => {
                assert_eq!(app_id, "hghub");
                assert_eq!(protocol_version, 1);
                assert_eq!(shm_name.as_deref(), Some(r"Local\LarpPhoneApp_hghub"));
                assert!(capabilities.is_none());
            }
            _ => panic!("expected Hello"),
        }
    }

    #[test]
    fn ws_v1_1_messages_serde_roundtrip() {
        let cfg_upd = HubToPluginMessage::ConfigUpdate {
            profile_set: "default".into(),
            settings: serde_json::json!({ "volume": 80, "scale_mode": "pixel" }),
        };
        let encoded = serde_json::to_string(&cfg_upd).unwrap();
        assert!(encoded.contains(r#""type":"config_update""#));
        assert!(encoded.contains(r#""profile_set":"default""#));

        let notif_raw = r#"{"type":"notification","title":"WeChat","body":"New message","badge_count":3}"#;
        let parsed: PluginToHubMessage = serde_json::from_str(notif_raw).unwrap();
        match parsed {
            PluginToHubMessage::Notification {
                title,
                body,
                badge_count,
                ..
            } => {
                assert_eq!(title, "WeChat");
                assert_eq!(body, "New message");
                assert_eq!(badge_count, Some(3));
            }
            _ => panic!("expected Notification"),
        }

        let hello_v11 = r##"{
            "type":"hello",
            "app_id":"gb-emu",
            "name":"GB Emu",
            "subtitle":"Game Boy",
            "accent":"#8b5cf6",
            "disable_hold_exit":true,
            "capabilities":{"background_audio":false,"disable_hold_exit":true,"notifications":true}
        }"##;
        let parsed_h: PluginToHubMessage = serde_json::from_str(hello_v11).unwrap();
        match parsed_h {
            PluginToHubMessage::Hello {
                app_id,
                subtitle,
                accent,
                disable_hold_exit,
                capabilities,
                ..
            } => {
                assert_eq!(app_id, "gb-emu");
                assert_eq!(subtitle.as_deref(), Some("Game Boy"));
                assert_eq!(accent.as_deref(), Some("#8b5cf6"));
                assert_eq!(disable_hold_exit, Some(true));
                let caps = capabilities.unwrap();
                assert!(caps.disable_hold_exit);
                assert!(caps.wants_key_release());
                assert!(caps.notifications);
            }
            _ => panic!("expected Hello"),
        }
    }
}
