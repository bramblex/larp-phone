# Phone Hub Plugin Protocol Specification (v1)

A Phone Hub plugin consists of two lightweight channels:
1. **Control Plane (Bidirectional WebSocket)**: `ws://127.0.0.1:19880/ws` (UTF-8 JSON text frames).
2. **Data Plane (Unidirectional Shared Memory)**: Windows pagefile-backed named mapping `Local\LarpPhoneApp_<app_id>` using the `LPS1` binary layout (`512×1024`, `BGRA8` or `RGBA8`).

---

## 1. Shared Memory Binary Protocols

### 1.1 `LPS1` Video Framebuffer (`Local\LarpPhoneStreamFB` & `Local\LarpPhoneApp_<id>`)

Two wire layouts share the same 64-byte `LPS1` header:
- **Lock-Free 3-Slot Triple Buffer (`FLAG_TRIPLE_BUFFER = 0x20`, recommended)**:
  - Total mapping size: `64 + slot_stride * 3` bytes, where `slot_stride = (stride * height + 63) & !63` (for `512×1024` 32-bit pixels: `64 + 2,097,152 * 3 = 6,291,520` bytes).
  - Used exclusively by `phone-hub` (`Local\LarpPhoneStreamFB`) and `phone-shm-sink.exe`, and supported directly by `PluginShmReader`.
- **Legacy Single Buffer (`FLAG_SEQLOCK = 0x10` or plain `flags = 0`)**:
  - Total mapping size: `64 + stride * height` bytes (`2,097,216` bytes for `512×1024`).

| Offset | Size | Type | Field | Description |
|---:|---:|---|---|---|
| `0` | 4 | `[u8; 4]` | `magic` | ASCII `"LPS1"` (immutable) |
| `4` | 4 | `u32 LE` | `version` | Must be `1` (immutable) |
| `8` | 4 | `u32 LE` | `width` | Frame width in pixels (default `512`, immutable) |
| `12` | 4 | `u32 LE` | `height` | Frame height in pixels (default `1024`, immutable) |
| `16` | 4 | `u32 LE` | `pixel_format` | `0` = `RGBA8`, `1` = `BGRA8` (immutable) |
| `20` | 4 | `u32 LE` | `stride` | Row stride in bytes (`width * 4`, immutable) |
| `24` | 8 | `u64 LE` | `frame_seq` | Atomic monotonic frame counter (`0` = stream inactive/paused) |
| `32` | 8 | `u64 LE` | `heartbeat_ms` | Atomic monotonic millisecond timestamp |
| `40` | 4 | `u32 LE` | `flags` | Atomic bitmask (see below) |
| `44` | 4 | `u32 LE` | `slot_stride` | (`FLAG_TRIPLE_BUFFER`) 64B-aligned byte stride per slot |
| `48` | 4 | `u32 LE` | `latest_slot` | (`FLAG_TRIPLE_BUFFER`) Atomic slot index `0..3` of latest completed frame |
| `52` | 4 | `u32 LE` | `reading_slot` | (`FLAG_TRIPLE_BUFFER`) Atomic slot index `0..3` currently pinned by reader, or `0xFFFF_FFFF` (`SLOT_NONE`) |
| `56` | 8 | `[u8; 8]` | `reserved` | Zero-filled |
| `64` | payload | `[u8]` | `pixels` | Single-buffer: `stride * height`; Triple-buffer: 3 slots at `64 + slot * slot_stride` |

**Header `flags` bitmask:**
- `1 << 0` (`0x01`): `FLAG_KEEP_ALIVE_ALWAYS` — disable stale timeout fallback in `larp-gpu`.
- `1 << 1` (`0x02`): `FLAG_FLIP_Y` — vertical flip on upload/composite.
- `1 << 2` (`0x04`): `FLAG_HIJACK_INPUT` — (`LarpPhoneStreamFB` only, owned by Phone Hub) engage 11-key exclusive input gate in `larp-hle`.
- `1 << 3` (`0x08`): `FLAG_HUB_READY` — (`LarpPhoneStreamFB` only, owned by Phone Hub) indicates Phone Hub is alive and listening for `R3` / `H`, enabling 0-frame-leak pre-swallow in `larp-hle`.
- `1 << 4` (`0x10`): `FLAG_SEQLOCK` — single-buffer writer sets odd `frame_seq` while copying pixels and even `frame_seq` (`>= 2`) when stable.
- `1 << 5` (`0x20`): `FLAG_TRIPLE_BUFFER` — mapping uses the 3-slot lock-free triple buffer (`+44`, `+48`, `+52`).

**Lock-Free Triple-Buffer Write Order (preferred):**
1. `fence(SeqCst)`, read `reading = atomic_load(+52, Acquire)`, choose `slot` in `0..3` with `slot != latest_slot && slot != reading`.
2. Copy pixels into `64 + slot * slot_stride`.
3. Store `flags`, `heartbeat_ms`, `atomic_store(+48, slot, Release)`, and `atomic_store(+24, next_seq, Release)`.

**Legacy Single-Buffer Write Order:**
- With `FLAG_SEQLOCK`: atomic odd `frame_seq` (`Release`) -> copy pixels at `+64` -> atomic even `frame_seq` (`Release`).
- Without `FLAG_SEQLOCK`: copy pixels at `+64` -> `fence(Release)` -> write incremented `frame_seq` & `heartbeat_ms`.

Plugins should **never** write to `Local\LarpPhoneStreamFB`; plugins only write to their own `Local\LarpPhoneApp_<app_id>`.

---

### 1.2 `LPST` Phone Status Telemetry (`Local\LarpPhoneStatus`, Read-Only)

Written by `larp-gpu` whenever the in-game `512×1024` phone Render Target transitions `RENDER_TARGET -> SHADER_RESOURCE`. Size: `64` bytes.

| Offset | Size | Type | Field | Description |
|---:|---:|---|---|---|
| `0` | 4 | `[u8; 4]` | `magic` | ASCII `"LPST"` |
| `4` | 4 | `u32 LE` | `version` | `1` |
| `8` | 8 | `u64 LE` | `rt_hit_seq` | Monotonic counter incremented on every rendered phone frame |
| `16` | 8 | `u64 LE` | `last_hit_ms` | `larp` monotonic ms timestamp |
| `24` | 4 | `u32 LE` | `width` | Matched RT width |
| `28` | 4 | `u32 LE` | `height` | Matched RT height |
| `32` | 4 | `u32 LE` | `dxgi_format` | Matched `DXGI_FORMAT` numeric ID |
| `36` | 28 | `[u8; 28]` | `reserved` | Zero-filled |

---

## 2. WebSocket Control Protocol (`ws://127.0.0.1:19880/ws`)

All messages are UTF-8 JSON objects with a required `"type"` discriminator field. Each connection is tracked by a monotonic `conn_id` so fast reconnects never race with stale disconnects.

### 2.1 Handshake (Plugin -> Hub -> Plugin)

Immediately after opening the WebSocket connection, the plugin MUST send `hello`:

```json
{
  "type": "hello",
  "protocol_version": 1,
  "app_id": "hghub",
  "name": "黄果短剧",
  "subtitle": "插件短剧",
  "accent": "#f59e0b",
  "shm_name": "Local\\LarpPhoneApp_hghub",
  "width": 512,
  "height": 1024,
  "capabilities": {
    "autostart": false,
    "background_audio": false,
    "disable_hold_exit": false,
    "key_release": false,
    "notifications": false
  }
}
```
*(Optional legacy top-level booleans `disable_hold_exit`, `background_audio`, `key_release` are also accepted and merged with `capabilities`.)*

Hub replies with `welcome` (including the active profile set and merged effective settings):

```json
{
  "type": "welcome",
  "protocol_version": 1,
  "app_id": "hghub",
  "active": true,
  "profile_set": "default",
  "profile": {
    "volume": 50
  }
}
```

### 2.2 Hub -> Plugin Messages

#### `input` — Forwarded Logical Key
All **10 standardized logical keys** are forwarded. System toggle key `R3` / `H` and the active force-exit hold gesture are consumed by Hub.

```json
{
  "type": "input",
  "key": "up",
  "phase": "press",
  "repeat": false
}
```
- `key`: `"up" | "down" | "left" | "right" | "confirm" | "back" | "fn1" | "fn2" | "lb" | "rb"`
- `phase`: `"press" | "repeat" | "release"` (`"release"` is emitted when `capabilities.key_release` or `capabilities.disable_hold_exit` is `true`).
- `repeat`: `true` for auto-repeated directional navigation (`up`/`down`/`left`/`right`).

#### `lifecycle` — Focus & Power State Changes
```json
{
  "type": "lifecycle",
  "state": "focus"
}
```
- `"focus"`: App is now foregrounded on the in-game phone. Ensure `512×1024` layout and start pushing frames to `shm_name`.
- `"blur"`: User returned to Phone Hub Home. Pause media playback (unless `background_audio: true`), stop pushing frames (set `frame_seq = 0`), keep process resident for instant re-entry.
- `"suspend"`: Player put away the in-game phone (`PHONE_CLOSED`) or exited to native phone. Pause media playback (unless `background_audio: true`) and stop capture/rendering immediately to save CPU/GPU.
- `"terminate"`: Phone Hub is shutting down; plugin should flush saves/cookies and exit cleanly within **`800 ms`** (after which Hub's Windows Job Object terminates remaining child processes).

#### `config_update` — Live Profile Hot-Reload
Pushed whenever the user edits plugin settings in WebUI or switches `active_profile`:
```json
{
  "type": "config_update",
  "profile_set": "default",
  "settings": {
    "rom_dir": "D:\\ROMs\\GBA",
    "scale_mode": "pixel",
    "volume": 80
  }
}
```

#### `ping`
```json
{ "type": "ping", "ts": 1734750000000 }
```
Plugin responds with `{ "type": "pong", "ts": 1734750000000 }`.

### 2.3 Plugin -> Hub Messages

#### `exit` — Voluntary Return to Hub Home
Sent when the plugin decides to close itself (e.g., user presses `back` on the plugin's root screen).

```json
{
  "type": "exit",
  "reason": "user_back"
}
```

#### `audio_focus` — Coordinate Background Music
```json
{
  "type": "audio_focus",
  "action": "acquire"
}
```
- `"acquire"`: Plugin is starting audio/video playback; Hub pauses built-in Music.
- `"release"`: Plugin paused/stopped playback; Hub resumes built-in Music if it had paused it.

#### `toast` — Display System Overlay Message (Optional)
```json
{
  "type": "toast",
  "text": "已加入收藏",
  "duration_ms": 1400
}
```

#### `notification` — Background Banner & Unread Badge (Optional)
Requires `capabilities.notifications: true`. Non-foreground plugins can emit banners and home tile unread badges:
```json
{
  "type": "notification",
  "title": "新消息",
  "body": "收到 1 条提醒",
  "badge_count": 1,
  "priority": "normal",
  "duration_ms": 3000
}
```

---

## 3. Environment Variables & Manifest (`plugin.json`)

When launching a plugin (`entry.cmd` + `entry.args`), Phone Hub injects:
- `LARP_PHONE_HUB_WS=ws://127.0.0.1:19880/ws` *(omitted in `--login` mode)*
- `LARP_PHONE_APP_ID=<id>`
- `LARP_PHONE_APP_SHM=<shm_name>` *(omitted in `--login` mode)*
- `LARP_PHONE_WIDTH=512`
- `LARP_PHONE_HEIGHT=1024`
- `LARP_PHONE_PLUGIN_DIR=<...\plugins\<id>>`
- `LARP_PHONE_DATA_DIR=<...\plugins\<id>\data>` *(self-contained writable data dir, preserved across `.lpp` upgrades)*
- `WEBVIEW2_USER_DATA_FOLDER=<...\plugins\<id>\data\webview2>` *(isolates WebView2 cookies/cache)*
- `LARP_PHONE_PROFILE_PATH=<...\profiles\<active_profile>\<id>.json>`
- `LARP_PHONE_SHM_SINK=<...\phone-shm-sink.exe>` *(when present alongside `phone-hub.exe`)*

### `plugin.json` Manifest Example

```json
{
  "schema_version": 1,
  "id": "gba-emu",
  "version": "0.1.0",
  "min_hub_protocol": 1,
  "name": "GBA 掌机",
  "subtitle": "便携 GBA 模拟器",
  "accent": "#8b5cf6",
  "icon": "icon.png",
  "shm_name": "Local\\LarpPhoneApp_gba-emu",
  "entry": {
    "cmd": "gba-phone-plugin.exe",
    "args": ["--gta6-phone"],
    "login_args": [],
    "cwd": "."
  },
  "capabilities": {
    "autostart": false,
    "background_audio": false,
    "disable_hold_exit": true,
    "key_release": true,
    "notifications": false
  },
  "settings_schema": [
    { "key": "rom_dir", "label": "ROM 目录", "type": "path", "default": "" },
    { "key": "scale_mode", "label": "缩放模式", "type": "select", "options": ["fit", "pixel"], "default": "pixel" },
    { "key": "volume", "label": "音量", "type": "number", "min": 0, "max": 100, "default": 80 }
  ]
}
```

- Supported `settings_schema` field types: `"string" | "number" | "bool" | "select" | "path" | "secret"`.
- `entry.login_args`: optional CLI args for visible desktop login/management mode (`POST /api/plugins/{id}/login`).
