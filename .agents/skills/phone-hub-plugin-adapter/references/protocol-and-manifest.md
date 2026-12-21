# Phone Hub Protocol, Environment & Manifest Reference (v1 / v1.1)

This reference reflects the exact implementation in `phone-hub/src/protocol.rs`, `config.rs`, `plugins.rs`, `hub.rs`, and `shm.rs`.

---

## 1. Environment Variables Injected by Phone Hub

When Phone Hub spawns a plugin via `entry.cmd` + `entry.args`:

| Variable | Example / Default | Notes |
|---|---|---|
| `LARP_PHONE_HUB_WS` | `ws://127.0.0.1:19880/ws` | WebSocket control plane URL. **Not set** in `--login` mode. |
| `LARP_PHONE_APP_ID` | `my-app` | Plugin ID from `plugin.json`. |
| `LARP_PHONE_APP_SHM` | `Local\LarpPhoneApp_my-app` | Dedicated `LPS1` SHM name. **Not set** in `--login` mode. |
| `LARP_PHONE_WIDTH` | `512` | Target framebuffer width in pixels. |
| `LARP_PHONE_HEIGHT` | `1024` | Target framebuffer height in pixels. |
| `LARP_PHONE_PROFILE_PATH` | `...\profiles\default\my-app.json` | Active user profile JSON path. Derive sibling data dirs (e.g. `<parent>/<id>_webview/` or `<parent>/<id>_data/`) from this path. |
| `LARP_PHONE_SHM_SINK` | `...\phone-shm-sink.exe` | Set when `phone-shm-sink.exe` exists alongside `phone-hub.exe`. |

When Phone Hub spawns a plugin in external login mode (`POST /api/plugins/{id}/login` -> `entry.cmd` + `entry.login_args`):
- Process is spawned **without** `CREATE_NO_WINDOW` so the desktop window is visible.
- `LARP_PHONE_APP_ID`, `LARP_PHONE_WIDTH`, `LARP_PHONE_HEIGHT`, `LARP_PHONE_PROFILE_PATH`, `LARP_PHONE_SHM_SINK` are injected; `LARP_PHONE_HUB_WS` and `LARP_PHONE_APP_SHM` are **omitted**.

---

## 2. `LPS1` Shared Memory Binary Format

Windows pagefile-backed named mapping (`CreateFileMappingW(INVALID_HANDLE_VALUE, ..., PAGE_READWRITE, 0, total_bytes, name)`).
Total size for `512×1024`: `64 + 512 * 1024 * 4 = 2,097,216` bytes.

| Offset | Size | Type | Field | Value / Notes |
|---:|---:|---|---|---|
| `0` | 4 | `[u8; 4]` | `magic` | ASCII `b"LPS1"` |
| `4` | 4 | `u32 LE` | `version` | `1` |
| `8` | 4 | `u32 LE` | `width` | `512` (must match Hub target) |
| `12` | 4 | `u32 LE` | `height` | `1024` (must match Hub target) |
| `16` | 4 | `u32 LE` | `pixel_format` | `0` = `RGBA8`, `1` = `BGRA8` |
| `20` | 4 | `u32 LE` | `stride` | `width * 4` (`2048`) |
| `24` | 8 | `u64 LE` | `frame_seq` | Monotonic counter `>= 1`; **`0` = idle / paused** |
| `32` | 8 | `u64 LE` | `heartbeat_ms` | Monotonic milliseconds timestamp |
| `40` | 4 | `u32 LE` | `flags` | `0` normally, or `0x02` (`FLAG_FLIP_Y`) if bottom-up |
| `44` | 20 | `[u8; 20]` | `reserved` | Zero-filled |
| `64` | `stride * height` | `[u8]` | `pixels` | Tightly packed top-down pixel buffer |

**Seqlock write discipline** (prevent tearing in `PluginShmReader`):
1. Write full pixel buffer starting at offset `64`.
2. Memory barrier (`fence(Ordering::Release)`).
3. Write 64-byte header at offset `0` with incremented `frame_seq` (`>= 1`).
4. Memory barrier (`fence(Ordering::Release)`).

To pause (`blur` / `suspend` / `exit` / shutdown): write header with `frame_seq = 0`.

### `phone-shm-sink.exe` Stdin Protocol (for Electron / Node / Script Plugins)

Spawn `phone-shm-sink.exe --shm <LARP_PHONE_APP_SHM> --width 512 --height 1024` with piped `stdin`:
- Write 4-byte LE `u32` `0`: publishes idle (`frame_seq = 0`).
- Write 4-byte LE `u32` `2097152` (`width * height * 4`) followed immediately by `2097152` bytes of raw **BGRA8** pixels: publishes frame to `LPS1` SHM.
- Drop frames if `stdin.writableLength > frame_bytes * 2` to avoid unbounded backpressure.

---

## 3. WebSocket Control Protocol (`ws://127.0.0.1:19880/ws`)

All frames are UTF-8 JSON objects with a `"type"` field.

### 3.1 Plugin -> Hub Messages

**`hello`** (MUST be sent immediately after WS open):
```json
{
  "type": "hello",
  "protocol_version": 1,
  "app_id": "my-app",
  "name": "我的应用",
  "subtitle": "一句话简介",
  "accent": "#3b82f6",
  "shm_name": "Local\\LarpPhoneApp_my-app",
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
*(Top-level `disable_hold_exit`, `background_audio`, `key_release` booleans are also accepted and merged with `capabilities`.)*

**`exit`** (voluntary return to Phone Hub desktop, e.g., `back` on root view):
```json
{ "type": "exit", "reason": "user_back" }
```

**`audio_focus`** (coordinates with built-in Music player):
```json
{ "type": "audio_focus", "action": "acquire" }
{ "type": "audio_focus", "action": "release" }
```

**`toast`** (brief overlay toast on phone screen):
```json
{ "type": "toast", "text": "已收藏", "duration_ms": 1400 }
```

**`notification`** (requires `capabilities.notifications: true`; displays banner & home tile badge when not foreground):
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

**`pong`** (reply to Hub `ping`):
```json
{ "type": "pong", "ts": 1734750000000 }
```

### 3.2 Hub -> Plugin Messages

**`welcome`** (sent immediately after `hello`):
```json
{
  "type": "welcome",
  "protocol_version": 1,
  "app_id": "my-app",
  "active": true,
  "profile_set": "default",
  "profile": {
    "volume": 50,
    "proxy": ""
  }
}
```
- If `active === true`, immediately enter focus mode and start pushing frames.
- `profile` contains merged effective settings (`settings_schema` defaults + user overrides).

**`input`**:
```json
{ "type": "input", "key": "down", "phase": "press", "repeat": false }
```
- `key`: `"up" | "down" | "left" | "right" | "confirm" | "back" | "fn1" | "fn2"`
- `phase`: `"press" | "repeat" | "release"` (`"release"` is only emitted when `capabilities.key_release` or `capabilities.disable_hold_exit` is `true`).
- `repeat`: `true` when directional key is auto-repeating (`360 ms` initial delay, `130 ms` interval).

**`lifecycle`**:
```json
{ "type": "lifecycle", "state": "focus" }
```
- `"focus"`: App is foregrounded. Start pushing `512×1024` frames.
- `"blur"`: User returned to Hub Home. Set `frame_seq = 0`, pause capture/rendering; pause audio & release `audio_focus` unless `background_audio: true`. Keep process alive for instant re-entry.
- `"suspend"`: Player closed the in-game phone or exited Hub. Same as `blur` (minimize CPU/GPU).
- `"terminate"`: Hub shutting down. Set `frame_seq = 0` and exit process cleanly.

**`config_update`** (pushed live when user edits settings in WebUI or switches profile set):
```json
{
  "type": "config_update",
  "profile_set": "default",
  "settings": { "volume": 80, "proxy": "http://127.0.0.1:7890" }
}
```

**`ping`**:
```json
{ "type": "ping", "ts": 1734750000000 }
```

---

## 4. `plugin.json` Manifest Specification

Placed at `.lpp` archive root (installed into `plugins/<id>/plugin.json`):

```json
{
  "schema_version": 1,
  "id": "my-app",
  "version": "0.1.0",
  "min_hub_protocol": 1,
  "name": "我的应用",
  "subtitle": "简短副标题",
  "accent": "#3b82f6",
  "icon": "icon.png",
  "shm_name": "Local\\LarpPhoneApp_my-app",
  "entry": {
    "cmd": "my-app.exe",
    "args": ["--gta6-phone"],
    "login_args": ["--login"],
    "cwd": "."
  },
  "capabilities": {
    "autostart": false,
    "background_audio": false,
    "disable_hold_exit": false,
    "key_release": false,
    "notifications": false
  },
  "settings_schema": [
    {
      "key": "proxy",
      "label": "代理地址 (留空跟随系统)",
      "type": "string",
      "default": ""
    },
    {
      "key": "volume",
      "label": "音量 (%)",
      "type": "number",
      "min": 0,
      "max": 100,
      "default": 50
    },
    {
      "key": "auto_mute_on_blur",
      "label": "切回桌面自动暂停静音",
      "type": "bool",
      "default": true
    },
    {
      "key": "mode",
      "label": "显示模式",
      "type": "select",
      "options": ["fit", "cover"],
      "default": "fit"
    }
  ]
}
```

### Field Validation Rules
- `id`: required, `1..=64` chars, `[A-Za-z0-9_-]` only, cannot be `.`, `..`, or `music`.
- `min_hub_protocol`: must be `<= 1` (current Hub protocol version).
- `entry.cmd` & `entry.cwd`: MUST be relative paths inside `.lpp` (e.g. `"cmd": "app/my-app.exe"`, `"cwd": "app"`).
- `entry.login_args`: optional array; when non-empty, WebUI shows **「打开登录窗口」**.
- `settings_schema[].type`: one of `"string"`, `"number"`, `"bool"`, `"select"`, `"path"`, `"secret"`.
  - `"select"` requires non-empty `options: [...]`.
  - `"number"` supports optional `min` and `max`.
  - Optional `description` string is displayed as helper text in WebUI.

---

## 5. Hub HTTP & CLI Endpoints Useful During Development

- CLI:
  - `phone-hub.exe plugin install <path.lpp | url> [--sha256 <hex>] [--config <path>]`
  - `phone-hub.exe plugin list [--config <path>]`
  - `phone-hub.exe plugin remove <id> [--config <path>]`
  - `phone-hub.exe --always-open --open-ui` (runs Hub without GTA VI for interactive UI & plugin testing)
- HTTP (`http://127.0.0.1:19880`):
  - `GET /api/status` — Hub state & connected plugins
  - `GET /api/plugins` — Resolved manifests, profiles & capabilities
  - `POST /api/plugins/install-lpp` — Raw `.lpp` body upload (limit `256 MiB`)
  - `POST /api/plugins/{id}/login` — Spawn `entry.login_args` desktop window
  - `POST /api/hub/launch/{id}` — Switch active plugin to `{id}`
  - `POST /api/hub/exit-app` — Return from active plugin to Hub Home
