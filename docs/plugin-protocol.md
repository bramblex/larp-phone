# Phone Hub Plugin Protocol Specification (v1)

A Phone Hub plugin consists of two lightweight channels:
1. **Control Plane (Bidirectional WebSocket)**: `ws://127.0.0.1:19880/ws` (JSON text frames).
2. **Data Plane (Unidirectional Shared Memory)**: Windows pagefile-backed named mapping `Local\LarpPhoneApp_<app_id>` using the `LPS1` binary layout (`512×1024`, `BGRA8` or `RGBA8`).

---

## 1. Shared Memory Binary Protocols

### 1.1 `LPS1` Video Framebuffer (`Local\LarpPhoneStreamFB` & `Local\LarpPhoneApp_<id>`)

Total mapping size: `64 + stride * height` bytes (for `512×1024` 32-bit pixels: `64 + 2,097,152 = 2,097,216` bytes).

| Offset | Size | Type | Field | Description |
|---|---|---|---|---|
| `0` | 4 | `[u8; 4]` | `magic` | ASCII `"LPS1"` |
| `4` | 4 | `u32 LE` | `version` | Must be `1` |
| `8` | 4 | `u32 LE` | `width` | Frame width in pixels (default `512`) |
| `12` | 4 | `u32 LE` | `height` | Frame height in pixels (default `1024`) |
| `16` | 4 | `u32 LE` | `pixel_format` | `0` = `RGBA8`, `1` = `BGRA8` |
| `20` | 4 | `u32 LE` | `stride` | Row stride in bytes (`width * 4`) |
| `24` | 8 | `u64 LE` | `frame_seq` | Monotonic frame counter (`0` = stream inactive/paused) |
| `32` | 8 | `u64 LE` | `heartbeat_ms` | Monotonic millisecond timestamp |
| `40` | 4 | `u32 LE` | `flags` | Bitmask (see below) |
| `44` | 20 | `[u8; 20]` | `reserved` | Zero-filled |
| `64` | `stride * height` | `[u8]` | `pixels` | Tightly packed top-down pixel payload |

**Header `flags` bitmask:**
- `1 << 0` (`0x01`): `FLAG_KEEP_ALIVE_ALWAYS` — disable stale timeout fallback in `larp-gpu`.
- `1 << 1` (`0x02`): `FLAG_FLIP_Y` — vertical flip on upload.
- `1 << 2` (`0x04`): `FLAG_HIJACK_INPUT` — (`LarpPhoneStreamFB` only, owned by Phone Hub) engage exclusive input gate in `larp-hle`.
- `1 << 3` (`0x08`): `FLAG_HUB_READY` — (`LarpPhoneStreamFB` only, owned by Phone Hub) indicates Phone Hub is alive and listening for the enter key (`RB` / `E`), enabling 0-frame-leak pre-swallow in `larp-hle`.

**Lock-free Write Order (Seqlock discipline):**
1. Write all `pixels` starting at offset `64`.
2. Memory barrier / flush.
3. Atomically write header with incremented `frame_seq` and updated `heartbeat_ms`.

Plugins should **never** write to `Local\LarpPhoneStreamFB`; plugins only write to their own `Local\LarpPhoneApp_<app_id>` (with `flags = 0` or `FLAG_FLIP_Y`).

---

### 1.2 `LPST` Phone Status Telemetry (`Local\LarpPhoneStatus`, Read-Only)

Written by `larp-gpu` whenever the in-game `512×1024` phone Render Target transitions `RENDER_TARGET -> SHADER_RESOURCE`. Size: `64` bytes.

| Offset | Size | Type | Field | Description |
|---|---|---|---|---|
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

All messages are UTF-8 JSON objects with a required `"type"` discriminator field.

### 2.1 Handshake (Plugin -> Hub -> Plugin)

Immediately after opening the WebSocket connection, the plugin MUST send `hello`:

```json
{
  "type": "hello",
  "protocol_version": 1,
  "app_id": "hghub",
  "name": "黄果短剧",
  "shm_name": "Local\\LarpPhoneApp_hghub",
  "width": 512,
  "height": 1024
}
```

Hub replies with `welcome`:

```json
{
  "type": "welcome",
  "protocol_version": 1,
  "app_id": "hghub",
  "active": true
}
```

### 2.2 Hub -> Plugin Messages

#### `input` — Forwarded Logical Key
Only the 8 standardized logical keys are ever forwarded. System keys (`LB`/`Q`, `RB`/`E`, `Hold B`/`Hold Backspace`) are consumed by Hub.

```json
{
  "type": "input",
  "key": "up",
  "phase": "press",
  "repeat": false
}
```
- `key`: `"up" | "down" | "left" | "right" | "confirm" | "back" | "fn1" | "fn2"`
- `phase`: `"press" | "repeat"`
- `repeat`: `true` for auto-repeated directional navigation (`up`/`down`/`left`/`right`).

#### `lifecycle` — Focus & Power State Changes
```json
{
  "type": "lifecycle",
  "state": "focus"
}
```
- `"focus"`: App is now foregrounded on the in-game phone. Resize/ensure `512×1024` layout and start pushing frames to `shm_name`.
- `"blur"`: User returned to Phone Hub Home. Pause media playback, stop pushing frames (set `frame_seq = 0`), keep process alive for instant re-entry.
- `"suspend"`: Player put away the in-game phone (`PHONE_CLOSED`) or exited to native phone. Pause media playback and stop capture/rendering immediately to save CPU/GPU.
- `"terminate"`: Phone Hub is shutting down; plugin should clean up and exit gracefully.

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

---

## 3. Plugin Registration (`phone-hub.json`)

```json
{
  "server": {
    "port": 19880
  },
  "music": {
    "folder": "E:\\Music",
    "mode": "shuffle",
    "volume": 25,
    "last_track": ""
  },
  "plugins": [
    {
      "id": "hongguo",
      "name": "红果短剧",
      "subtitle": "竖屏追剧",
      "accent": "#ff3b5c",
      "icon_path": "",
      "shm_name": "Local\\LarpPhoneApp_hongguo",
      "launch_cmd": "",
      "enabled": true
    },
    {
      "id": "hghub",
      "name": "黄果短剧",
      "subtitle": "短剧聚合",
      "accent": "#f59e0b",
      "icon_path": "",
      "shm_name": "Local\\LarpPhoneApp_hghub",
      "launch_cmd": "",
      "enabled": true
    }
  ]
}
```

When launching a plugin via `launch_cmd`, Phone Hub injects environment variables so the plugin needs zero hardcoded ports/names:
- `LARP_PHONE_HUB_WS=ws://127.0.0.1:19880/ws`
- `LARP_PHONE_APP_ID=<id>`
- `LARP_PHONE_APP_SHM=<shm_name>`
- `LARP_PHONE_WIDTH=512`
- `LARP_PHONE_HEIGHT=1024`

---

## 4. Planned Protocol Extensions (v1.1 Roadmap)

The following backward-compatible extensions are planned for v1.1 to unlock real-time action games, third-party background audio, system notifications, dynamic plugin discovery, and hot-reloaded user profiles:

### 4.1 Key Release Events & Hold-Exit Override (Action Games / Emulators)
- Extend `HubToPluginMessage::Input` `phase` to support `"release"` (in addition to `"press"` and `"repeat"`).
- Add optional `disable_hold_exit: bool` capability in `PluginToHubMessage::Hello` (when `true`, Hub switches the unconditional OS force-exit escape hatch from `Hold B / Backspace` to a chorded combo so games can freely hold `B`).
- Target plugins: real-time action retro handhelds (GBA / NES / SNES / PICO-8), arcade shmups, rhythm games.

### 4.2 Plugin Background Audio (`background_audio`)
- Allow plugins to declare `background_audio: true` in `hello` (or manifest capabilities).
- On `blur` / `suspend`, such plugins may keep playing audio in the background rather than pausing immediately, competing cleanly with the built-in Music player via `audio_focus` (`acquire` / `release`).
- Target plugins: online music players (NetEase Cloud Music / Spotify), internet radio (Radio Garden), podcasts & audiobooks while driving in GTA VI.

### 4.3 Background Notifications & Badges (`PluginToHubMessage::Notification`)
- Add a `PluginToHubMessage::Notification` message (`title`, `body`, `badge_count`, optional `priority` / `duration_ms`) that non-foreground (blurred/background) plugins can emit.
- Hub displays an unobtrusive overlay toast / home tile unread badge.
- Target plugins: real-world message mirrors (WeChat / Discord), stock/crypto alerts, delivery/download/build completion notifications.

### 4.4 Dynamic Plugin Manifest (`plugin.json`) & `.lpp` Package Format
Plugins installed under `plugins/<id>/` (or distributed as `.lpp` ZIP archives) provide a static `plugin.json` manifest at their root:

```json
{
  "schema_version": 1,
  "id": "gb-emu",
  "version": "0.1.0",
  "min_hub_protocol": 1,
  "name": "掌机模拟器",
  "subtitle": "GB / GBC / GBA",
  "accent": "#8b5cf6",
  "icon": "icon.png",
  "shm_name": "Local\\LarpPhoneApp_gb-emu",
  "entry": {
    "cmd": "gb-emu.exe",
    "args": ["--phone-hub"],
    "cwd": "."
  },
  "capabilities": {
    "autostart": false,
    "background_audio": false,
    "disable_hold_exit": true,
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
- Large external desktop apps (`HGhub`, `hongguo-open-player`) may ship a manifest-only Link entry whose `entry.cmd` points to an external install path (or connect directly via ephemeral WebSocket `hello`).

### 4.5 Dynamic Profile Delivery & Hot Config Update
- **Environment Variable on Spawn**: Hub additionally injects `LARP_PHONE_PROFILE_PATH` pointing to `profiles/<active_profile>/<id>.json`.
- **Handshake Snapshot (`welcome`)**: Hub attaches the merged effective profile object (`manifest defaults + user overrides`) inside `welcome.profile`.
- **Live Push (`config_update`)**: Whenever the user edits plugin settings in WebUI or switches the active global profile set, Hub atomically persists `profiles/<set>/<id>.json` and pushes:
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
- **Ephemeral Attach Metadata**: `hello` may optionally include `subtitle`, `accent`, and `capabilities` so unregistered external/dev-mode plugins can dynamically register a complete tile on connect and clean up on disconnect.
