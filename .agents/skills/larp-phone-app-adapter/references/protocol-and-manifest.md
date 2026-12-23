# Vice Phone Protocol, `app.json` Manifest & `window.larpPhoneApp` Reference

Reflects `crates/larp-phone-protocol`, `crates/larp-webview`, and `src/` in `bramblex/vice-phone`.

---

## 1. Environment Variables Injected by Vice Phone

| Variable | Example | Notes |
|---|---|---|
| `LARP_PHONE_CTRL_PIPE` | `\\.\pipe\LarpPhoneCtrl` | Control-plane duplex NDJSON Named Pipe (zero WebSocket / zero fixed TCP port). |
| `LARP_PHONE_FRAME_PIPE` | `\\.\pipe\LarpPhoneFrame` | Single-endpoint multi-instance Named Pipe (`LPH1` + `LPF1`) for all Apps. Omitted in `--mode login`. |
| `LARP_PHONE_APP_ID` | `my-app` | App ID from `app.json`. |
| `LARP_PHONE_WIDTH` / `LARP_PHONE_HEIGHT` | `512` / `1024` | Target framebuffer dimensions. |
| `LARP_PHONE_LOCALE` | `zh-CN` \| `en-US` | Active Vice Phone display locale resolved from game (`larp` F10 / `settings.ini`), user override, or Windows OS UI language. |
| `LARP_PHONE_APP_DIR` | `...\apps\my-app` | Installed app root directory. |
| `LARP_PHONE_DATA_DIR` | `...\apps\my-app\data` | **Self-contained writable runtime dir** (preserved across `.lpa` upgrades). |
| `WEBVIEW2_USER_DATA_FOLDER` | `...\apps\my-app\data\webview2` | Isolates WebView2 cookies/storage and shares them between `phone` and `login` modes. |
| `LARP_PHONE_PROFILE_PATH` | `...\profiles\default\my-app.json` | Active user profile JSON overrides. |
| `LARP_BACKEND_HOST` / `LARP_BACKEND_PORT` | `127.0.0.1` / `54321` | Injected into `webapp.backend` processes. |
| `LARP_WEBAPP_ORIGIN` | `http://my-app.larpphone.local` | Permanent port-free VirtualHost Origin injected into `webapp.backend`. |
| `LARP_PHONE_MODE` | `phone` \| `login` | Launch mode injected into `webapp.backend`. |

---

## 2. `app.json` Manifest Schema

Placed at `.lpa` archive root (`apps/<id>/app.json`). **`runtime` defaults to `"webapp"`**; native apps must explicitly declare `"runtime": "native"`.

```json
{
  "schema_version": 1,
  "id": "my-app",
  "version": "0.1.0",
  "min_phone_protocol": 1,
  "name": "示例应用",
  "subtitle": "托管后端 + VirtualHost",
  "accent": "#06b6d4",
  "icon": "icon.png",
  "capabilities": {
    "autostart": false,
    "background_audio": false,
    "disable_hold_exit": false,
    "key_release": false,
    "notifications": false
  },
  "webapp": {
    "url": "/phone",
    "login_url": "/settings",
    "login_window": { "title": "", "width": 520, "height": 900 },
    "static_dir": "",
    "user_agent": "ios",
    "autoplay": true,
    "fps": 30,
    "auto_audio_focus": true,
    "auto_mute_on_blur": true,
    "scripts": ["scripts/app.js"],
    "styles": ["styles/app.css"],
    "reload_url_on_settings": [],
    "backend": {
      "cmd": "python",
      "args": ["server.py", "--port", "{{port}}"],
      "cwd": ".",
      "port": 0,
      "port_fallback": false,
      "api_prefix": "",
      "ready_path": "/health",
      "ready_timeout_ms": 15000,
      "start_in_login_mode": true,
      "env": { "PYTHONUNBUFFERED": "1" }
    }
  },
  "settings_schema": [
    { "key": "volume", "label": "音量 (%)", "type": "number", "min": 0, "max": 100, "default": 50 },
    { "key": "proxy", "label": "代理地址", "type": "string", "default": "" }
  ]
}
```

### VirtualHost & Template Placeholders
- Placeholders supported in `webapp.url`, `webapp.login_url`, `backend.args`, and `backend.env`: `{{port}}`, `{{data_dir}}`, `{{app_dir}}`, and `{{<setting_key>}}`.
- Any relative `url` / `login_url` (e.g. `""`, `"/"`, `"/phone"`) resolves to **`http://<app_id>.larpphone.local/...`** (Secure Context enabled via PAC VirtualHost router, supporting static files, HTTP `Range`, SSE, and WebSocket `Upgrade` proxying).

---

## 3. `window.larpPhoneApp` JavaScript SDK

Pre-injected by `larp-phone.exe webapp-host` before page and custom scripts; outbound calls cross Rust IPC -> `\\.\pipe\LarpPhoneCtrl` (100% immune to site CSP).

```ts
window.larpPhoneApp.version        // 1
window.larpPhoneApp.hostVersion    // e.g. "1.0.0-alpha.2" (populated on Welcome)
window.larpPhoneApp.features       // readonly string[], e.g. ["hud_overlay_v1", "notify_silent_tag", "input_mode_v1", "i18n_v1"]
window.larpPhoneApp.inputMode      // "gamepad" | "kbm" (auto-tracks active device)
window.larpPhoneApp.locale         // "zh-CN" | "en-US" (tracks game/larp F10 language, user override, or OS language)
window.larpPhoneApp.keyHints       // Readonly<{ confirm, back, fn1, fn2, lb, rb, toggle, upDown, leftRight, nav }> (localized to locale)
window.larpPhoneApp.appId          // string
window.larpPhoneApp.origin         // "http://<app_id>.larpphone.local" or remote origin
window.larpPhoneApp.width / height // 512 / 1024
window.larpPhoneApp.mode           // "phone" | "login"
window.larpPhoneApp.focused        // boolean
window.larpPhoneApp.profileSet     // string
window.larpPhoneApp.profile        // Readonly<Record<string, unknown>>

const unsub1 = window.larpPhoneApp.onInput(({ key, phase, repeat }) => {});
const unsub2 = window.larpPhoneApp.onInputMode((mode, keyHints) => {}); // "gamepad" | "kbm"
const unsub3 = window.larpPhoneApp.onLocale((locale, keyHints) => {});  // "zh-CN" | "en-US"
const unsub4 = window.larpPhoneApp.onLifecycle((state) => {}); // "focus"|"blur"|"suspend"|"terminate"
const unsub5 = window.larpPhoneApp.onProfile((settings, profileSet) => {});

window.larpPhoneApp.exit(reason?: string);
window.larpPhoneApp.toast(text: string, durationMs?: number);
window.larpPhoneApp.audioFocus('acquire' | 'release');
window.larpPhoneApp.notify({ title, body?, badgeCount?, priority?, durationMs?, silent?, tag? });
window.larpPhoneApp.navigate(urlOrPath: string);

window.larpPhoneApp.media.applyVolume(percent?: number);
window.larpPhoneApp.media.pauseAll(mute?: boolean);
window.larpPhoneApp.media.setAutoAudioFocus(enabled: boolean);
```

---

## 4. Dual Named Pipes Protocol (`LarpPhoneCtrl` NDJSON + `LarpPhoneFrame` `LPH1`/`LPF1`)

All apps (WebApps via `webapp-host` and explicit Native apps) use two physically isolated single-endpoint multi-instance Windows Named Pipes:
- **Control Plane (`LARP_PHONE_CTRL_PIPE`, default `\\.\pipe\LarpPhoneCtrl`)**: `PIPE_ACCESS_DUPLEX`, 64 KiB in/out buffers, UTF-8 **NDJSON** (1 JSON object + `\n` per message; same `hello`/`welcome`/`input`/`lifecycle`/`config_update`/`audio_focus`/`toast`/`notification`/`exit`/`ping`/`pong` schema). On Windows synchronous clients, poll inbound availability with `PeekNamedPipe` before `ReadFile` on a single worker thread so writes never block on reads.
- **Video Plane (`LARP_PHONE_FRAME_PIPE`, default `\\.\pipe\LarpPhoneFrame`)**: `PIPE_ACCESS_INBOUND`, 4 MiB kernel buffer, `PIPE_UNLIMITED_INSTANCES`. Open with standard write-only file I/O (`OpenOptions::write(true)`, `fs.openSync(pipe, 'w')`, `open(pipe, 'wb', buffering=0)`), retrying transient `ERROR_PIPE_BUSY` (231) after 20–50 ms.

### `LPH1` Handshake (Sent Once on Connect, Little-Endian)
| Offset | Size | Type | Description |
|---|---|---|---|
| `0` | 4 | `[u8; 4]` | Magic `"LPH1"` |
| `4` | 1 | `u8` | Version (`1`) |
| `5` | 1 | `u8` | Flags (`0`) |
| `6` | 2 | `u16` | `app_id_len` (`1..=128`) |
| `8` | `app_id_len` | UTF-8 | `app_id` binding this pipe instance |

### `LPF1` Frame Packet (Repeated Per Frame, Little-Endian)
| Offset | Size | Type | Description |
|---|---|---|---|
| `0` | 4 | `[u8; 4]` | Magic `"LPF1"` |
| `4` | 2 | `u16` | `width` (default `512`) |
| `6` | 2 | `u16` | `height` (default `1024`) |
| `8` | 1 | `u8` | `format`: `0 = RGBA8`, `1 = BGRA8` (matches `LPS1`) |
| `9` | 1 | `u8` | `flags`: `0` (bit 0 = `FLIP_Y`; unknown bits ignored) |
| `10` | 2 | `u16` | `reserved` (`0`) |
| `12` | 4 | `u32` | `len` (MUST strictly equal `width * height * 4`) |
| `16` | `len` | `[u8; len]` | Packed 32-bpp pixel payload |

### Multi-App Performance Gating
1. **Source stop**: Stop writing frames immediately on `LarpPhoneCtrl` `lifecycle: blur | suspend` (0% CPU, 0 bytes transferred).
2. **Foreground direct write**: Only `app_id == active_app_id` writes directly into `Local\LarpPhoneStreamFB` next free slot (~0.3–0.5 ms per `512×1024` frame).
3. **Grace discard & backpressure freeze**: Non-foreground frames within 500 ms blur grace are drained into a 64 KiB discard bucket (zero allocation); past 500 ms, Vice Phone pauses reading that pipe instance so the 4 MiB kernel buffer backpressure-freezes rogue producers until foregrounded again (zero reconnect).

### Control Plane (`LARP_PHONE_CTRL_PIPE`, NDJSON)
- **Forward compatibility**: Both host and apps **MUST ignore unknown `type` values and unknown JSON fields**. Future additive host capabilities are advertised in `welcome.features` (alongside `welcome.host_version`, `welcome.input_mode`, and `welcome.settings`) without bumping `protocol_version: 1`.
- **Live input mode (`input_mode_v1`)**: `welcome.input_mode` carries the initial device family (`"gamepad"` or `"kbm"`), and Vice Phone pushes `{"type":"input_mode","mode":"gamepad"|"kbm"}` whenever the player switches between controller and PC keyboard/mouse so apps can swap button prompts live.
- **Live language parameter (`i18n_v1`)**: `welcome.locale` carries the initial resolved locale (`"zh-CN"` or `"en-US"`), `LARP_PHONE_LOCALE` is injected into app processes at launch, and Vice Phone pushes `{"type":"locale","locale":"zh-CN"|"en-US"}` whenever the player changes language in the game (F10 menu), Phone Settings, or Manager. Apps implement their own localization on top of this parameter.
- **10 logical keys** over `input`: `"up" | "down" | "left" | "right" | "confirm" | "back" | "fn1" | "fn2" | "lb" | "rb"`; `phase`: `"press" | "repeat" | "release"`. PC KBM default mapping: `↑↓←→` / Mouse Wheel (`up`/`down`), `Enter` / `LMB` (`confirm`), `Backspace` / `RMB` (`back`), `R` (`fn1`), `F` (`fn2`), `Q` / `Mouse4` (`lb`), `E` / `Mouse5` (`rb`), `C` / `MMB` (`R3` system toggle + hold ≥ 550 ms force-exit).
- **Shutdown**: Vice Phone sends `lifecycle: "terminate"`, waits up to `800 ms`, then terminates the Windows Job Object process tree.

---

## 5. CLI (`larp-phone.exe`)

- `larp-phone.exe [--config <path>] [--always-open] [--open-ui]` — Run Vice Phone OS (built-in hidden WebView2 UI at `http://os.larpphone.local/os` + `FramePipeServer` on `\\.\pipe\LarpPhoneFrame`)
- `larp-phone.exe manager [--config <path>] [--port <p>]` — Open standalone desktop Manager WebView2 window (`http://manager.larpphone.local/`)
- `larp-phone.exe webapp-host --manifest <app.json> [--mode phone|login]` — Run an isolated WebApp host instance
- `larp-phone.exe app <list | install <path.lpa|url> | remove <id> | profile <list|use>>`
