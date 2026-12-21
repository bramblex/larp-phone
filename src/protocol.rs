use serde::{Deserialize, Serialize};

pub const DEFAULT_WIDTH: u32 = 512;
pub const DEFAULT_HEIGHT: u32 = 1024;
pub const SHM_HEADER_SIZE: usize = 64;
pub const STATUS_SHM_SIZE: usize = 64;

pub const LPS1_MAGIC: [u8; 4] = *b"LPS1";
pub const LPS1_VERSION: u32 = 1;
pub const LPST_MAGIC: [u8; 4] = *b"LPST";
pub const LPST_VERSION: u32 = 1;

pub const PIXEL_FORMAT_RGBA8: u32 = 0;
pub const PIXEL_FORMAT_BGRA8: u32 = 1;

#[allow(dead_code)]
pub const FLAG_KEEP_ALIVE_ALWAYS: u32 = 1 << 0;
pub const FLAG_FLIP_Y: u32 = 1 << 1;
pub const FLAG_HIJACK_INPUT: u32 = 1 << 2;
pub const FLAG_HUB_READY: u32 = 1 << 3;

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

/// The 8 standardized logical keys forwarded to plugins (system keys are never forwarded).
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
    },
    Input {
        key: LogicalKey,
        phase: String,
        repeat: bool,
    },
    Lifecycle {
        state: LifecycleState,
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
        shm_name: Option<String>,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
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
    Pong {
        #[serde(default)]
        ts: u64,
    },
}

fn default_proto_ver() -> u32 {
    1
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
            PluginToHubMessage::Hello { app_id, protocol_version, shm_name, .. } => {
                assert_eq!(app_id, "hghub");
                assert_eq!(protocol_version, 1);
                assert_eq!(shm_name.as_deref(), Some(r"Local\LarpPhoneApp_hghub"));
            }
            _ => panic!("expected Hello"),
        }
    }
}
