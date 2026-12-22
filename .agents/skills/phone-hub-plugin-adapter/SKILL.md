---
name: phone-hub-plugin-adapter
description: >-
  Use this skill when adapting an existing open-source desktop application (Electron, Tauri, Rust, C++, Python, emulator)
  or an existing web page / WebApp (e.g., X, TikTok, Bilibili, news/comics/media sites) into a compliant
  larp-phone-hub plugin with WebSocket control plane, LPS1 512x1024 Shared Memory video output (triple-buffer / seqlock),
  10-key navigation, plugin.json manifest, and self-contained .lpp packaging.
---

# Phone Hub Plugin Adapter

Convert an existing open-source app or web page into a compliant **`larp-phone-hub`** plugin (`WebSocket v1` control plane + `LPS1` `512×1024` Windows Shared Memory video plane + `plugin.json` manifest + `.lpp` ZIP bundle).

## Reference Docs & Scripts

Read only the references relevant to the chosen target track:
- Protocol, env vars, `LPS1` triple-buffer/seqlock, `plugin.json` & `settings_schema`: [references/protocol-and-manifest.md](./references/protocol-and-manifest.md)
- Implementation patterns per stack (Electron / Tauri 2 / Native & Python / WebApp Wrapper): [references/adaptation-tracks.md](./references/adaptation-tracks.md)
- `512×1024` 10-key UX, lifecycle, Job Object cleanup, `audio_focus`, `.lpp` packaging & licensing: [references/ux-and-packaging.md](./references/ux-and-packaging.md)
- Static manifest & `.lpp` validator: [scripts/validate_lpp.py](./scripts/validate_lpp.py)
- Zero-game end-to-end protocol & SHM screenshot verifier: [scripts/mock_hub_verifier.py](./scripts/mock_hub_verifier.py)

---

## Workflow

### Step 1 — Classify Target & Pick Adaptation Track

Inspect the target repository or URL and select one track (see [references/adaptation-tracks.md](./references/adaptation-tracks.md) for code templates):

| Target Source | Recommended Track | Video Output Path | Key Characteristics |
|---|---|---|---|
| **Electron app** | **Track A (Electron OSR)** | Offscreen `BrowserWindow` (`paint` BGRA8) -> stdin pipe -> `phone-shm-sink.exe` (lock-free 3-slot triple buffer) | Zero visible desktop window; package portable `win-unpacked` + `phone-shm-sink.exe`; isolate `userData` inside `LARP_PHONE_DATA_DIR` |
| **Tauri 2 / WebView2 app** | **Track B (Tauri 2 Native)** | Rust `PrintWindow(PW_RENDERFULLCONTENT)` -> `StretchBlt` DIB -> direct `LPS1` SHM | ~5 MB single-exe `.lpp`; zero external sink binary; allow `ws://127.0.0.1:*` in CSP |
| **Native / Rust / C++ / Python / Emulator** | **Track C (Direct Native)** | Direct `LPS1` SHM writer (`FLAG_TRIPLE_BUFFER` preferred, or `FLAG_SEQLOCK` / plain single-buffer) | Best for games/emulators (`disable_hold_exit: true`, `key_release: true`, full 10-key incl. `lb`/`rb`) or tools |
| **Web page / WebApp (URL)** | **Track D (WebApp Wrapper)** | Lightweight Tauri 2 WebView2 shell (`512×1024` mobile UA) + Rust WS bridge + injected 10-key JS + `LPS1` SHM | Supports `--login` external login window + `plugins/<id>/data/webview2` cookie isolation + `proxy` setting |

> **Decision rule for Web pages**: Prefer **Track D (Tauri 2 WebView2 Shell)** whenever the site uses real browser cookies, anti-bot checks, video playback, or login flows (e.g., X, TikTok, Bilibili). Only scrape/reverse-engineer unofficial APIs if the user explicitly asks for a native headless client.

### Step 2 — Design the 10-Key UX & Capabilities Contract

Plugins receive **10 standardized logical keys**: `up`, `down`, `left`, `right`, `confirm`, `back`, `fn1` (`X`), `fn2` (`Y`), **`lb`** (`LB`/`Q`), **`rb`** (`RB`/`E`).
The system toggle key (`R3` Right Stick Click / keyboard `H`, 0-frame preempt, sticky across phone re-opens via `prefer_hub_on_open`) and the force-exit hold gesture are owned by Phone Hub and never forwarded.

Before writing code, define:
1. **Plugin ID** (`id`): lowercase ASCII slug (`^[A-Za-z0-9_-]{1,64}$`, never `"music"`).
2. **10-key mapping table** across all views (list/feed, detail/player, drawer/menu) — must be 100% navigable without mouse or touch, with high-contrast focus highlight legible on a small in-game phone screen (`512×1024`).
3. **Root `back` behavior**: Pressing `back` on the root view MUST stop streaming (`frame_seq = 0`), pause audio, release `audio_focus`, and send `{"type": "exit", "reason": "user_back"}`.
4. **Capabilities** (`capabilities` in both `plugin.json` and WS `hello`):
   - Real-time games / emulators needing held `B` or press+release: set `disable_hold_exit: true` and `key_release: true`. Hub delivers instant `press` + `release` for all 10 keys (including `back`, `lb`, `rb`) and moves OS force-exit to **`Hold R3 / H` (≥ 550 ms)** (short-press `R3 / H` still exits Phone Hub).
   - Normal apps (`disable_hold_exit: false`): `Hold B / Backspace` (≥ 550 ms) force-exits back to Hub Home; `R3 / H` exits Phone Hub.
   - Online music / radio / podcast plugins: set `background_audio: true` (keep playing on `blur`/`suspend`, coordinate via `audio_focus`).
   - Background alert / chat mirror plugins: set `notifications: true` (and `autostart: true` if needed) to push `notification` badges/banners.
5. **`settings_schema`**: Expose user-tunable knobs (e.g. `volume`, `proxy`, `seek_seconds`, `rom_dir`, `target_fps`) so users configure them in Phone Hub WebUI with live `config_update` hot-reload.

Read [references/protocol-and-manifest.md](./references/protocol-and-manifest.md) and [references/ux-and-packaging.md](./references/ux-and-packaging.md) for exact schemas and constraints.

### Step 3 — Implement Non-Destructive Integration

Keep the upstream app's normal desktop mode intact whenever adapting an existing open-source app:
- Gate plugin behavior behind CLI flag `--gta6-phone` (or env var `LARP_PHONE_HUB_WS`).
- For WebApp / multi-source plugins needing desktop login or management (Track B/D), also implement `--login` mode:
  - Opens a normal resizable desktop window (`~520×900`) sharing the exact same `LARP_PHONE_DATA_DIR` / `WEBVIEW2_USER_DATA_FOLDER` (`plugins/<id>/data/webview2`).
  - Does **NOT** connect to Phone Hub WS, does **NOT** write SHM, and does **NOT** hijack keyboard input.
  - Declare `"login_args": ["--login"]` in `plugin.json` so WebUI shows the **「打开登录窗口」** button.
- Read runtime parameters from Hub-injected env vars with safe local defaults:
  - `LARP_PHONE_HUB_WS` (`ws://127.0.0.1:19880/ws`)
  - `LARP_PHONE_APP_ID` (`<id>`)
  - `LARP_PHONE_APP_SHM` (`Local\LarpPhoneApp_<id>`)
  - `LARP_PHONE_WIDTH` (`512`) / `LARP_PHONE_HEIGHT` (`1024`)
  - `LARP_PHONE_PLUGIN_DIR` (`...\plugins\<id>`)
  - `LARP_PHONE_DATA_DIR` (`...\plugins\<id>\data`) — **primary writable runtime storage**
  - `WEBVIEW2_USER_DATA_FOLDER` (`...\plugins\<id>\data\webview2`) — auto-isolates WebView2 cookies/cache
  - `LARP_PHONE_PROFILE_PATH` (`...\profiles\<active_profile>\<id>.json`) — user settings overrides
  - `LARP_PHONE_SHM_SINK` (fallback path to `phone-shm-sink.exe`)
- Implement full WS lifecycle & protocol discipline:
  - Ensure any local HTTP/Tauri/Electron **Content-Security-Policy** `connect-src` explicitly allows `ws://127.0.0.1:* ws://localhost:*` (or run the WS client in Rust/Node main process).
  - Connect with auto-reconnect (e.g. 1.2s backoff).
  - Send `hello` immediately on open; apply `welcome.profile` and handle `welcome.active`.
  - Apply `config_update.settings` dynamically without requiring restart.
  - Reply `{"type": "pong", "ts": msg.ts}` to every `ping`.
  - On `lifecycle: "focus"`: ensure `512×1024` viewport and start pushing frames (`frame_seq >= 1`).
  - On `lifecycle: "blur"` or `"suspend"`: immediately set `frame_seq = 0`, stop capture/render loop to save CPU/GPU; pause audio & send `audio_focus: "release"` (unless `background_audio: true`). Keep process resident for fast re-entry.
  - On `lifecycle: "terminate"`: set `frame_seq = 0`, flush saves/cookies, release resources, and exit promptly (Hub grants an **800 ms** grace window before its Windows Job Object forcefully terminates the entire plugin process tree).
  - Acquire `audio_focus` whenever media starts playing; release when paused/stopped/exiting.

### Step 4 — Author `plugin.json`, Icon, License & Packaging Script

Create inside the plugin's packaging directory (e.g. `phone-hub-plugin/` or project root):
1. `plugin.json` — strictly relative `entry.cmd` and `entry.cwd` (zero hardcoded drive letters like `D:\...`).
2. `icon.png` — `128×128` transparent PNG icon.
3. `LICENSE` — preserve upstream open-source license and attribution.
4. `pack-lpp.ps1` — builds release binary, stages `plugin.json` + `icon.png` + `LICENSE` + runtime payload (strictly excluding `data/`, logs, cookies, and personal ROMs/saves), zips into `<id>.lpp` (must be `<= 256 MiB`), and supports `-Install` (`phone-hub.exe plugin install <id>.lpp`).

### Step 5 — Validate Statically & End-to-End (Zero GTA VI Required)

Run both automated verifiers before finishing:

1. **Static manifest & `.lpp` package check**:
   ```powershell
   python <skill-dir>/scripts/validate_lpp.py path/to/<id>.lpp
   ```
   Confirm `0` errors (valid slug, relative paths, icon PNG present, `LICENSE` present, valid `settings_schema`, size `<= 256 MiB`, no user `data/` caches bundled).

2. **Live protocol & SHM frame verification (Mock Hub)**:
   ```powershell
   python <skill-dir>/scripts/mock_hub_verifier.py --manifest path/to/plugin.json --dump-png preview.png
   ```
   This spawns the plugin with real Hub environment variables (including `LARP_PHONE_DATA_DIR` and `WEBVIEW2_USER_DATA_FOLDER`), verifies `hello` -> `welcome` -> `ping`/`pong` -> `config_update` -> live `512×1024` `LPS1` frame output (both 3-slot `FLAG_TRIPLE_BUFFER` and legacy/seqlock single-buffer) -> 10-key `input` handling -> `blur` idle (`frame_seq == 0`) -> `terminate`, and saves `preview.png`.
   - Open `preview.png` to visually inspect portrait `512×1024` framing, readability, and focus highlights.

3. **Real Phone Hub install smoke test** (when `phone-hub.exe` is built):
   ```powershell
   phone-hub.exe plugin install path/to/<id>.lpp --config path/to/phone-hub.json
   phone-hub.exe plugin list --config path/to/phone-hub.json
   ```
   Optionally launch `phone-hub.exe --always-open --open-ui` to verify WebUI plugin card, settings form, and (if applicable) the 「打开登录窗口」 button.

---

## Hard Constraints (Never Violate)

- **Never write `Local\LarpPhoneStreamFB`**: Plugins ONLY write to their own `LARP_PHONE_APP_SHM` (`Local\LarpPhoneApp_<id>`).
- **Keep all writable runtime state self-contained in `LARP_PHONE_DATA_DIR` (`plugins/<id>/data`)**: Never scatter plugin state into Windows `%APPDATA%` / `%LOCALAPPDATA%`, and never bundle `data/` inside `.lpp`. Phone Hub atomically preserves `plugins/<id>/data/` and `plugins/<id>/roms/` (including symlinks/junctions) across `.lpp` upgrades, while `profiles/<active_profile>/<id>.json` stores WebUI profile overrides.
- **Never hardcode absolute machine paths in `plugin.json`**: `entry.cmd`, `entry.cwd`, and `icon` must be relative to the `.lpp` root.
- **Never leave frames/CPU spinning on `blur`/`suspend`**: Always publish `frame_seq = 0` and throttle/stop capture when inactive so GTA VI frame pacing is unaffected.
- **Flush state cleanly within 800 ms on `terminate`**: Phone Hub binds every spawned plugin (and `--login` window) to a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) to guarantee zero orphan child processes on shutdown.
- **Respect upstream licenses**: Include `LICENSE` inside `.lpp` and preserve original copyright headers.
