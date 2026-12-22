# Phone Hub Protocol, Environment & Manifest Reference (v1)

This reference reflects the exact implementation in `phone-hub/src/protocol.rs`, `config.rs`, `plugins.rs`, `hub.rs`, `server.rs`, `input.rs`, and `shm.rs`.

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
| `LARP_PHONE_PLUGIN_DIR` | `...\plugins\my-app` | Installed plugin root directory. |
| `LARP_PHONE_DATA_DIR` | `...\plugins\my-app\data` | **Self-contained writable runtime data dir** (pre-created by Hub, preserved across `.lpp` upgrades). Store saves, cookies, caches, Electron `userData`, DBs, and logs here — never in `%APPDATA%` / `%LOCALAPPDATA%`. |
| `WEBVIEW2_USER_DATA_FOLDER` | `...\plugins\my-app\data\webview2` | Isolates WebView2 cookies/LocalStorage inside `plugins/<id>/data/webview2` so `--login` and `--gta6-phone` share login state automatically. |
| `LARP_PHONE_PROFILE_PATH` | `...\profiles\default\my-app.json` | Active WebUI user profile JSON path (`enabled`, `sort_order`, display overrides, `settings` KV). |
| `LARP_PHONE_SHM_SINK` | `...\phone-shm-sink.exe` | Set when `phone-shm-sink.exe` exists alongside `phone-hub.exe`. |

When Phone Hub spawns a plugin in external login mode (`POST /api/plugins/{id}/login` -> `entry.cmd` + `entry.login_args`):
- Process is spawned **without** `CREATE_NO_WINDOW` so the desktop window is visible, and is tracked in Hub's Windows Job Object.
- `LARP_PHONE_APP_ID`, `LARP_PHONE_WIDTH`, `LARP_PHONE_HEIGHT`, `LARP_PHONE_PLUGIN_DIR`, `LARP_PHONE_DATA_DIR`, `WEBVIEW2_USER_DATA_FOLDER`, `LARP_PHONE_PROFILE_PATH`, and `LARP_PHONE_SHM_SINK` are injected; `LARP_PHONE_HUB_WS` and `LARP_PHONE_APP_SHM` are **omitted**.

> **Upgrade Preservation Guarantee (`plugins.rs::install_lpp_bytes`)**: When upgrading a plugin via `.lpp`, Phone Hub atomically replaces `plugins/<id>/` while migrating existing `plugins/<id>/data/` and `plugins/<id>/roms/` (including Windows symlinks / directory junctions) intact into the new installation, and preserving `profiles/<set>/<id>.json`.

---

## 2. `LPS1` Shared Memory Binary Format

Windows pagefile-backed named mapping (`CreateFileMappingW(INVALID_HANDLE_VALUE, ..., PAGE_READWRITE, 0, total_bytes, name)`).

`PluginShmReader` supports **two wire modes**:
1. **Lock-free 3-slot triple buffer (`FLAG_TRIPLE_BUFFER = 0x20`, recommended for high-FPS / zero-tear plugins & used by `phone-hub` and `phone-shm-sink.exe`)**
2. **Legacy single-buffer (`FLAG_SEQLOCK = 0x10` or plain `flags = 0`)**

### 2.1 Header Layout (64 bytes)

| Offset | Size | Type | Field | Value / Notes |
|---:|---:|---|---|---|
| `0` | 4 | `[u8; 4]` | `magic` | ASCII `b"LPS1"` (immutable after init) |
| `4` | 4 | `u32 LE` | `version` | `1` (immutable after init) |
| `8` | 4 | `u32 LE` | `width` | `512` (must match Hub target; immutable) |
| `12` | 4 | `u32 LE` | `height` | `1024` (must match Hub target; immutable) |
| `16` | 4 | `u32 LE` | `pixel_format` | `0` = `RGBA8`, `1` = `BGRA8` (immutable) |
| `20` | 4 | `u32 LE` | `stride` | `width * 4` (`2048`; immutable) |
| `24` | 8 | `u64 LE` | `frame_seq` | Atomic monotonic counter `>= 1`; **`0` = idle / paused** |
| `32` | 8 | `u64 LE` | `heartbeat_ms` | Atomic monotonic milliseconds timestamp |
| `40` | 4 | `u32 LE` | `flags` | Bitmask (see below) |
| `44` | 4 | `u32 LE` | `slot_stride` | (`FLAG_TRIPLE_BUFFER` only) 64B-aligned bytes per slot (`(stride * height + 63) & !63`, `2,097,152` for `512×1024`) |
| `48` | 4 | `u32 LE` | `latest_slot` | (`FLAG_TRIPLE_BUFFER` only) Atomic `0..3`, index of last completed frame slot |
| `52` | 4 | `u32 LE` | `reading_slot` | (`FLAG_TRIPLE_BUFFER` only) Atomic `0..3` pinned by reader, or `0xFFFF_FFFF` (`SLOT_NONE`) |
| `56` | 8 | `[u8; 8]` | `reserved` | Zero-filled |
| `64` | payload | `[u8]` | `pixels` | Single-buffer: `stride * height` bytes; Triple-buffer: `3` slots at `64 + slot * slot_stride` |

**Header `flags` bitmask (`src/protocol.rs`):**
- `1 << 0` (`0x01`): `FLAG_KEEP_ALIVE_ALWAYS` — disable stale timeout fallback in `larp-gpu`.
- `1 << 1` (`0x02`): `FLAG_FLIP_Y` — vertical flip on upload/composite.
- `1 << 2` (`0x04`): `FLAG_HIJACK_INPUT` — (`Local\LarpPhoneStreamFB` only, owned by Phone Hub) engages 11-key exclusive input gate in `larp-hle`.
- `1 << 3` (`0x08`): `FLAG_HUB_READY` — (`Local\LarpPhoneStreamFB` only, owned by Phone Hub) enables 0-frame-leak `R3`/`H` pre-swallow in `larp-hle`.
- `1 << 4` (`0x10`): `FLAG_SEQLOCK` — single-buffer writer sets odd `frame_seq` while copying pixels and even `frame_seq` (`>= 2`) when stable.
- `1 << 5` (`0x20`): `FLAG_TRIPLE_BUFFER` — 3-slot lock-free triple buffer (`total_bytes = 64 + slot_stride * 3 = 6,291,520` for `512×1024`).

### 2.2 Write Disciplines

- **Option A — Lock-free 3-slot triple buffer (`FLAG_TRIPLE_BUFFER`, zero tearing, zero blocking)**:
  1. On init, write immutable fields (`+0..+24`, `+44 slot_stride`), `latest_slot = 0`, `reading_slot = 0xFFFF_FFFF`, `flags = FLAG_TRIPLE_BUFFER [| FLAG_FLIP_Y]`, `frame_seq = 0`.
  2. Each frame: `fence(SeqCst)`, load `reading = atomic_load(+52, Acquire)`, pick `write_slot` in `0..3` where `write_slot != self.latest_slot && write_slot != reading`.
  3. Copy full frame into `64 + write_slot * slot_stride`.
  4. Store `flags`, `heartbeat_ms`, `atomic_store(+48, write_slot, Release)`, then `atomic_store(+24, next_seq, Release)`.
  5. Note: Reader opens the mapping with `FILE_MAP_ALL_ACCESS` (to write `+52 reading_slot`) or falls back to `FILE_MAP_READ` if read-only.

- **Option B — Single-buffer with `FLAG_SEQLOCK` (`0x10`) or plain `flags = 0`**:
  - Total size: `64 + stride * height = 2,097,216` bytes.
  - With `FLAG_SEQLOCK`: write odd `frame_seq` (`Release`) -> copy pixels at `+64` -> write even `frame_seq` (`Release`).
  - Plain (`flags = 0`): copy pixels at `+64` -> `fence(Release)` -> write header with incremented `frame_seq` -> `fence(Release)`.
  - `PluginShmReader` stages single-buffer reads in an internal scratch buffer and rejects torn mid-write frames so previous frames are never corrupted.

To pause (`blur` / `suspend` / `exit` / shutdown): atomically store `frame_seq = 0` (`Release`).

### 2.3 `phone-shm-sink.exe` Stdin Protocol (for Electron / Node / Script Plugins)

`phone-shm-sink.exe` internally uses Phone Hub's `ShmWriter`, so it **automatically publishes lock-free 3-slot triple-buffered `LPS1` frames** with zero tearing.

Spawn `phone-shm-sink.exe --shm <LARP_PHONE_APP_SHM> --width 512 --height 1024` with piped `stdin`:
- Write 4-byte LE `u32` `0`: publishes idle (`frame_seq = 0`).
- Write 4-byte LE `u32` `2097152` (`width * height * 4`) followed immediately by `2097152` bytes of raw **BGRA8** pixels: publishes frame into the next free triple-buffer slot.
- Drop frames if `stdin.writableLength > frame_bytes * 2` to avoid unbounded backpressure.

---

## 3. WebSocket Control Protocol (`ws://127.0.0.1:19880/ws`)

All frames are UTF-8 JSON objects with a `"type"` field. Phone Hub assigns a unique `conn_id` per WebSocket session so a stale disconnect during fast reconnect never evicts the new live connection.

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
- `key` (10 logical keys): `"up" | "down" | "left" | "right" | "confirm" | "back" | "fn1" | "fn2" | "lb" | "rb"`
  - Physical mapping (pure XInput + Win32 keyboard, 1:1 aligned):
    - D-Pad / Arrow keys -> `up`, `down`, `left`, `right`
    - `A` / `Enter` -> `confirm`
    - `B` / `Backspace` -> `back`
    - `X` / `X` -> `fn1`
    - `Y` / `Y` -> `fn2`
    - `LB` / `Q` -> `lb`
    - `RB` / `E` -> `rb`
  - System toggle `R3` (Right Stick Click) / `H` is never forwarded.
- `phase`: `"press" | "repeat" | "release"` (`"release"` is emitted when `capabilities.key_release` or `capabilities.disable_hold_exit` is `true`).
- `repeat`: `true` when directional key is auto-repeating (`360 ms` initial delay, `130 ms` interval).
- Force-exit gesture (never forwarded to plugin):
  - `disable_hold_exit: false`: `Hold B / Backspace` ≥ `550 ms` returns to Hub Home (`back` fires on short release `< 550 ms`).
  - `disable_hold_exit: true`: `back` fires immediately on press+release; **`Hold R3 / H` ≥ `550 ms`** force-exits to Hub Home (short-press `R3 / H` exits Phone Hub).

**`lifecycle`**:
```json
{ "type": "lifecycle", "state": "focus" }
```
- `"focus"`: App is foregrounded. Start pushing `512×1024` frames.
- `"blur"`: User returned to Hub Home. Set `frame_seq = 0`, pause capture/rendering; pause audio & release `audio_focus` unless `background_audio: true`. Keep process resident for instant re-entry.
- `"suspend"`: Player closed the in-game phone or exited Hub. Same as `blur` (minimize CPU/GPU).
- `"terminate"`: Hub shutting down (e.g., GTA VI exited). Set `frame_seq = 0`, flush saves/cookies, and exit promptly. Phone Hub waits up to **`800 ms`** before its Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) terminates all remaining child and descendant processes.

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
  - `GET /api/status` — Hub state, `prefer_hub_on_open`, music state & connected plugins
  - `GET /api/plugins` — Resolved manifests, profiles & capabilities
  - `POST /api/plugins/install-lpp` — Raw `.lpp` body upload (limit `256 MiB`)
  - `POST /api/plugins/{id}/login` — Spawn `entry.login_args` desktop window
  - `POST /api/hub/launch/{id}` — Switch active plugin to `{id}`
  - `POST /api/hub/exit-app` — Return from active plugin to Hub Home
