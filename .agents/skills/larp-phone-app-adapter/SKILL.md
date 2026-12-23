---
name: larp-phone-app-adapter
description: >-
  Use this skill when building or adapting a web page, static H5 app, local Python/Node/exe web backend,
  or native desktop app/emulator into a compliant Vice Phone App (.lpa) for Vice Phone (GTA VI in-game smartphone).
  Covers the default WebApp runtime (VirtualHost http://<app_id>.larpphone.local/, hidden system WebView2 streaming,
  window.larpPhoneApp SDK, managed local backend) and explicit native runtime over the unified LPH1/LPF1 Named Pipe.
---

# Vice Phone App Adapter

Build or adapt any web site, static H5 app, local HTTP backend (Python / Node / Go / Rust / `.exe`), or native emulator into a compliant **Vice Phone App** (`app.json` + `.lpa` ZIP bundle) for **Vice Phone** (`larp-phone.exe`).

## Reference Docs & Scripts

Read only the references needed for your chosen track:
- Protocol, `app.json` manifest, VirtualHost, `window.larpPhoneApp` SDK & Dual Named Pipes (`LarpPhoneCtrl` + `LarpPhoneFrame`): [references/protocol-and-manifest.md](./references/protocol-and-manifest.md)
- Adaptation tracks (Remote URL / Static H5 / Managed Backend / Explicit Native): [references/adaptation-tracks.md](./references/adaptation-tracks.md)
- `512×1024` 10-key UX, lifecycle, Job Object cleanup & `.lpa` packaging: [references/ux-and-packaging.md](./references/ux-and-packaging.md)
- Static `app.json` & `.lpa` validator: [scripts/validate_lpa.py](./scripts/validate_lpa.py)
- Zero-GTA6 end-to-end Dual Named Pipe & screenshot verifier: [scripts/mock_phone_verifier.py](./scripts/mock_phone_verifier.py)

---

## Workflow

### Step 1 — Pick the Right Runtime & Track (Web-First Default)

In Vice Phone, **`runtime` defaults to `"webapp"`** — you write **ZERO streaming code, ZERO WebSocket boilerplate, and bundle ZERO browser/WebView executable**. `larp-phone.exe webapp-host` renders your UI in a hidden system WebView2 (`512×1024`), streams frames over the unified single-endpoint Named Pipe (`\\.\pipe\LarpPhoneFrame`), exposes a permanent port-free VirtualHost (`http://<app_id>.larpphone.local/`), injects `window.larpPhoneApp`, and manages your optional local backend inside a nested Windows Job Object.

| Track | `runtime` | Typical Source | Package Size | What You Ship |
|---|---|---|---|---|
| **Track 1: Remote Website** *(default)* | omitted (`"webapp"`) | X, TikTok, Bilibili Live, YouTube, web portals | **~10 KB** (0 `.exe`) | `app.json` + `icon.png` + `scripts/*.js` (+ optional `styles/*.css`) + `LICENSE` |
| **Track 2: Static Local H5** *(default)* | omitted (`"webapp"`) | Notes, comics/novel reader, GTA dashboard, H5 mini-games | **~15 KB** (0 `.exe`) | `app.json` (`webapp.static_dir: "www"`) + `www/` + `icon.png` + `LICENSE` |
| **Track 3: Managed Local Backend + Web UI** *(default)* | omitted (`"webapp"`) | Python / Node / Go / Rust / `.exe` local HTTP server + mobile Web UI | **~20 KB–20 MB** (no Electron!) | `app.json` (`webapp.backend` + `url: "/..."`) + backend script/bin + `icon.png` + `LICENSE` |
| **Track 4: Explicit Native Direct-Pipe** | **`"native"`** *(must be explicit)* | 60 FPS native emulators (`gba-emu`), native WGC/DX capture | Varies | `app.json` (`"runtime": "native"`, `entry.cmd`) + `.exe` + Dual Named Pipes (`LarpPhoneCtrl` NDJSON + `LarpPhoneFrame` `LPH1`/`LPF1`) |

> **Default rule**: Always prefer **Track 1 / 2 / 3 (`runtime: "webapp"`)**. Only set `"runtime": "native"` when WebView2 is genuinely unsuitable (e.g. cycle-accurate 60 FPS emulator or native GPU/WGC capture).

### Step 2 — Design the 10-Key UX & `app.json` Contract

Vice Phone forwards **10 logical keys** (`up`, `down`, `left`, `right`, `confirm`, `back`, `fn1`, `fn2`, `lb`, `rb`) directly without hijacking `B / Backspace`. System toggle (short press `R3` / `C` / Mouse Middle, sticky `prefer_phone_on_open`) and OS force-exit (`Hold R3 / C / Mouse Middle` ≥ 550 ms inside any App) are owned by Vice Phone and never forwarded. Apps receive live device-mode updates via `window.larpPhoneApp.inputMode` / `keyHints` / `onInputMode(...)` (or `LarpPhoneCtrl` `welcome.input_mode` & `input_mode` events).

1. **App ID** (`id`): ASCII slug `^[A-Za-z0-9_-]{1,64}$`, never `music`, `settings`, `os`, or `manager`.
2. **VirtualHost Origin**: Static and local-backend WebApps automatically run at permanent port-free origin **`http://<app_id>.larpphone.local/`** (Secure Context enabled). Even when `backend.port = 0` allocates a fresh free port every run, `localStorage`, `IndexedDB`, `Cookies`, and sessions **never break**.
3. **Root `back` action**: Call `window.larpPhoneApp.exit('user_back')` (or send `LarpPhoneCtrl` `exit` in native mode).
4. **Login / desktop settings window**: Set `webapp.login_url` (e.g. `"https://..."` or `"/settings"`) so Vice Phone Manager renders **「打开登录/设置窗口」** sharing the exact same `apps/<id>/data/webview2` profile.
5. **Settings schema**: Declare user-tunable fields in `settings_schema` (`string`, `number`, `bool`, `select`, `path`, `secret`). Use `webapp.reload_url_on_settings` when a setting alters `webapp.url` placeholders (`{{room_id}}`).

### Step 3 — Implement Using `window.larpPhoneApp` (or Native Dual Named Pipes)

For **Track 1 / 2 / 3 (WebApp)**:
- Use `window.larpPhoneApp.onInput(({ key, phase, repeat }) => ...)` for 10-key control (automatically receives both Gamepad and PC Keyboard/Mouse inputs including Mouse Wheel, LMB/RMB, and side buttons).
- **Support BOTH Gamepad and PC KBM prompts**: never hardcode `A / B / X / Y / R3` text in your UI. Read `window.larpPhoneApp.inputMode` (`"gamepad" | "kbm"`) & `window.larpPhoneApp.keyHints`, and subscribe via `window.larpPhoneApp.onInputMode((mode, keyHints) => ...)` to update bottom key-hint bars and toasts live whenever the player switches devices.
- Use `window.larpPhoneApp.onLifecycle(state => ...)` and `window.larpPhoneApp.onProfile((settings, profileSet) => ...)`.
- Call `window.larpPhoneApp.exit()`, `.toast(text, ms)`, `.audioFocus('acquire'|'release')`, `.notify(...)`, `.navigate(urlOrPath)`.
- `auto_audio_focus: true` and `auto_mute_on_blur: true` automatically handle `<video>/<audio>` volume, audio focus, and blur muting unless overridden.
- For **Track 3 (`webapp.backend`)**: read `LARP_BACKEND_PORT`, `LARP_PHONE_DATA_DIR`, and `LARP_WEBAPP_ORIGIN` from env; bind `127.0.0.1:<LARP_BACKEND_PORT>`, expose `ready_path` (e.g. `/health`), and write all persistent state inside `LARP_PHONE_DATA_DIR`.

For **Track 4 (Explicit Native)**:
- Connect control plane via `LARP_PHONE_CTRL_PIPE` (`\\.\pipe\LarpPhoneCtrl`) using duplex file I/O (`OpenOptions::read(true).write(true)` + `PeekNamedPipe` on Windows) speaking newline-delimited JSON (NDJSON: `hello`/`welcome`/`input`/`input_mode`/`lifecycle`/`config_update`/`ping`/`pong`/`exit`). Handle `welcome.input_mode` and `{"type":"input_mode","mode":"gamepad"|"kbm"}` so your rendered key-hint HUD switches seamlessly between Gamepad and PC KBM labels.
- Open `LARP_PHONE_FRAME_PIPE` (`\\.\pipe\LarpPhoneFrame`) using standard file write APIs (`OpenOptions::write(true)` in Rust, `fs.openSync(pipe, 'w')` in Node, `open(pipe, 'wb', buffering=0)` in Python — **zero helper subprocess**).
- Write 1 `LPH1` handshake (`"LPH1"` + `ver=1` + `flags=0` + `u16 app_id_len` + `app_id`), then `LPF1` frames (`"LPF1"` + `u16 w` + `u16 h` + `u8 fmt` + `u8 flags` + `u16 0` + `u32 len` + pixels).
- **Stop producing frames immediately on `blur` / `suspend`** (Vice Phone drains 500 ms blur grace in a 64 KiB bucket, then backpressure-freezes rogue background streams).

### Step 4 — Validate Statically & End-to-End (Zero GTA VI Required)

1. **Static manifest & `.lpa` package check**:
   ```powershell
   python <skill-dir>/scripts/validate_lpa.py path/to/<id>.lpa
   ```
2. **Live protocol, VirtualHost & Named Pipe `LPH1`/`LPF1` screenshot check**:
   ```powershell
   python <skill-dir>/scripts/mock_phone_verifier.py --manifest path/to/app.json --dump-png preview.png
   ```
   Automatically spawns `larp-phone.exe webapp-host` (for default WebApps) or `entry.cmd` (for explicit Native apps), verifies `LarpPhoneCtrl` NDJSON handshake, `ping`/`pong`, `config_update`, `LPH1` handshake, live `512×1024` `LPF1` frame stream, 10-key `input`, `blur` frame silence, and `terminate` cleanup, saving `preview.png` for visual inspection.
3. **Install into Vice Phone**:
   ```powershell
   larp-phone.exe app install path/to/<id>.lpa --config path/to/larp-phone.json
   larp-phone.exe app list --config path/to/larp-phone.json
   ```

---

## Hard Constraints (Never Violate)

- **Default `runtime` is `"webapp"`**: Omit `runtime` for WebApps; explicit `"runtime": "native"` is mandatory for native executables.
- **Never write `Local\LarpPhoneStreamFB` directly**: All Apps stream exclusively through `LARP_PHONE_FRAME_PIPE` (`\\.\pipe\LarpPhoneFrame`) using `LPH1` + `LPF1`.
- **Keep all writable state self-contained in `LARP_PHONE_DATA_DIR` (`apps/<id>/data`)**: Never write to `%APPDATA%` / `%LOCALAPPDATA%`, and never bundle `data/` inside `.lpa`. `.lpa` upgrades atomically preserve `apps/<id>/data/` and `apps/<id>/roms/`.
- **Zero external browser assumptions**: Manager & login windows run inside Vice Phone's own WebView2 windows (`http://manager.larpphone.local/`, `http://<id>.larpphone.local/`).
- **Respect upstream licenses**: Always include `LICENSE` inside `.lpa`.
