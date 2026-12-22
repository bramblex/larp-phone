# Adaptation Tracks & Reference Patterns

Choose the track matching your source app or web page. All tracks follow the exact same Phone Hub control/data plane contract.

---

## Track A — Existing Electron App (Offscreen Render + `phone-shm-sink.exe`)

**Proven reference**: `hongguo-open-player` (`src/electron/gta6-phone.js` + `phone.html`/`phone.js`).

### Architecture
1. **Main process (`gta6-phone.js`)**:
   - Detect plugin mode via `process.argv.includes('--gta6-phone') || Boolean(process.env.LARP_PHONE_HUB_WS)`.
   - Redirect Electron's writable paths **before `app.whenReady()`** so everything stays self-contained inside `LARP_PHONE_DATA_DIR` (`plugins/<id>/data`, preserved across `.lpp` upgrades):
     ```js
     const dataDir = process.env.LARP_PHONE_DATA_DIR || path.join(path.dirname(process.execPath), '..', 'data');
     fs.mkdirSync(dataDir, { recursive: true });
     app.setPath('userData', path.join(dataDir, 'electron-userdata'));
     ```
   - Create a dedicated offscreen `BrowserWindow`:
     ```js
     new BrowserWindow({
       width: 512,
       height: 1024,
       useContentSize: true,
       show: false,
       frame: false,
       resizable: false,
       backgroundColor: '#000000',
       webPreferences: {
         offscreen: true,
         preload: path.join(__dirname, 'gta6-phone-preload.js'),
         nodeIntegration: false,
         contextIsolation: true,
         backgroundThrottling: false,
       },
     });
     ```
   - Spawn `phone-shm-sink.exe --shm <SHM> --width 512 --height 1024` with `{ stdio: ['pipe', 'ignore', 'inherit'], windowsHide: true }`.
     - Resolution order for `phone-shm-sink.exe`: beside `process.execPath` -> `..` -> `process.resourcesPath` -> `process.env.LARP_PHONE_SHM_SINK`.
     - `phone-shm-sink.exe` automatically writes **lock-free 3-slot triple-buffered** `LPS1` frames (`FLAG_TRIPLE_BUFFER`), preventing tearing/flicker.
   - Subscribe to `webContents.on('paint', (_ev, _dirty, image) => ...)`:
     - Resize to `512×1024` only if size differs; call `image.toBitmap()` (already BGRA8 on Windows).
     - Cache `lastFrameBuf` so re-focusing immediately pushes a frame.
     - Drop frame if `sinkProc.stdin.writableLength > expectedBytes * 2` (backpressure guard).
     - Write 4-byte LE length + `bitmapBuf` to `sinkProc.stdin`.
   - Throttle on `blur`/`suspend`: send 4-byte `0` idle marker to `sinkProc.stdin` AND call `webContents.setFrameRate(2)`. On `focus`: call `webContents.setFrameRate(targetFps)` (default `30`), re-emit `lastFrameBuf`, and `webContents.invalidate()`.
   - Expose minimal IPC via preload (`setStreaming(bool)`, `setTargetFps(n)`, `terminate()`).
2. **Renderer (`phone.html` / `phone.js`)**:
   - Connects to `LARP_PHONE_HUB_WS` via browser `WebSocket` (or relays via main process).
   - Renders a dedicated `512×1024` portrait UI (or hides desktop chrome and switches to a phone-optimized view).
   - Handles `welcome`, `config_update`, `lifecycle`, 10-key `input` (including optional `lb`/`rb` shortcuts), `ping`.
   - Sends `audio_focus` (`acquire`/`release`) on HTML `<video>`/`<audio>` `play`/`pause`/`ended` events.
3. **Packaging (`.lpp`)**:
   - Build portable unpacked Electron dir: `npx electron-builder --win --x64 --dir --publish never`.
   - Stage `plugin.json`, `icon.png`, `LICENSE`, `app/` (`win-unpacked` contents), and `app/phone-shm-sink.exe`.
   - `plugin.json`: `"entry": { "cmd": "app/<App>.exe", "args": ["--gta6-phone"], "cwd": "app" }`.
   - Keep `.lpp` `<= 256 MiB` (strip `.map`, unused locales, test fixtures, and never bundle `data/`).

### Common Electron Pitfalls
- **Local HTTP server CSP blocking `ws://127.0.0.1:19880/ws`**: If the app serves its UI from an embedded Express/Fastify/Koa server (e.g. `helmet` CSP), explicitly add `ws://127.0.0.1:* ws://localhost:*` to `connect-src`! Otherwise Chromium silently refuses to connect to Phone Hub WS.
- **HiDPI scaling mismatch**: Always check `image.getSize()` and resize to `512×1024` before `toBitmap()`, otherwise frame byte length != `2,097,152` and `phone-shm-sink.exe` drains/ignores it.
- **Audio muted by default / autoplay**: Call `webContents.setAudioMuted(false)` and pass `app.commandLine.appendSwitch('autoplay-policy', 'no-user-gesture-required')` before `app.whenReady()`.
- **Orphan child processes**: Still close `phone-shm-sink.exe` cleanly on `terminate` (Hub's Job Object also sweeps all descendants after the 800 ms grace window).

---

## Track B — Existing Tauri 2 App (Rust Built-in `LPS1` SHM)

**Proven reference**: `HGhub` (`src-tauri/src/gta6_remote.rs` + `src/Gta6PhoneView.tsx`).

### Architecture
1. **Rust backend (`gta6_remote.rs`)**:
   - Detect `--gta6-phone` or `LARP_PHONE_HUB_WS`.
   - Keep all app data (SQLite/JSON/sources/WebView2) inside `LARP_PHONE_DATA_DIR` (`plugins/<id>/data`). Phone Hub already injects `WEBVIEW2_USER_DATA_FOLDER=plugins/<id>/data/webview2` so both `--gta6-phone` and `--login` share the exact same WebView2 profile automatically.
   - If the app ships seed data (e.g. initial source scripts/presets), place read-only seeds in `seed-*/` next to the binary and auto-copy into `plugins/<id>/data/` only when empty on first run, so `.lpp` upgrades preserve user edits.
   - Expose Tauri commands: `is_gta6_phone_mode`, `get_gta6_phone_config` (reads env vars), `set_gta6_phone_streaming(active: bool)`.
   - Resize main `WebviewWindow` to `LogicalSize::new(512.0, 1024.0)` (or physical `512×1024`, accounting for DPI!).
   - Spawn a background thread creating `CreateFileMappingW(INVALID_HANDLE_VALUE, ..., "Local\\LarpPhoneApp_<id>")` and capturing the window HWND at ~30 FPS via `PrintWindow(hwnd, src_dc, PW_RENDERFULLCONTENT)` -> `StretchBlt(..., HALFTONE)` into a top-down 32-bit `CreateDIBSection` (`biHeight = -(height as i32)`) -> publish into `LPS1` SHM (prefer `FLAG_TRIPLE_BUFFER` 3-slot or `FLAG_SEQLOCK` odd/even sequence).
   - When `PHONE_STREAMING` transitions `true -> false`: atomically write `frame_seq = 0` and sleep `60 ms` per idle poll.
   - Note: `PrintWindow` requires the HWND to be visible and not minimized (`!IsIconic`). Position it off-monitor with `skip_taskbar(true)` + `decorations(false)` while verifying non-black capture.
2. **Tauri CSP (`tauri.conf.json`)**:
   - Ensure `app.security.csp` includes `connect-src ... ws://127.0.0.1:* ws://localhost:*` if the frontend connects to Phone Hub WebSocket directly from JS.
3. **Frontend (React / Vue / Svelte)**:
   - On startup, query `invoke('is_gta6_phone_mode')`; if `true`, mount a dedicated `<PhoneView />` (`512×1024` portrait layout).
   - Connect to `ws_url`, handle `welcome.profile` + `config_update`, `lifecycle`, 10-key `input`, `ping`.
   - Call `invoke('set_gta6_phone_streaming', { active })` on `focus`/`blur`/`suspend`/`exit`.
4. **Packaging (`.lpp`)**:
   - Single release binary (`src-tauri/target/release/<app>.exe`) + optional read-only `seed-*` + `plugin.json` + `icon.png` + `LICENSE` -> typically `4–8 MiB`.

---

## Track C — Native / Rust / C++ / Python / Emulator App

**Proven references**: `gba-phone-plugin` (pure Rust) and `phone-hub/examples/demo_plugin.py` (Python).

### Architecture
1. **Direct `LPS1` SHM Publisher**:
   - Rust: copy Phone Hub's lock-free 3-slot `ShmWriter` (`FLAG_TRIPLE_BUFFER`) from `src/shm.rs` for zero-tear 60 FPS output, or use `FLAG_SEQLOCK` / plain single-buffer for low-FPS/static apps. Supports both `RGBA8 (0)` and `BGRA8 (1)` — Hub converts RGBA8 -> BGRA8 automatically.
   - Python: `mmap.mmap(-1, 64 + W*H*4, tagname=SHM_NAME, access=mmap.ACCESS_WRITE)` + `struct.pack("<4sIIIIIQQI20s", ...)`.
   - Static / on-demand apps (readers, dashboards, comics): ONLY increment `frame_seq` when content changes! Hub retains the last frame while `frame_seq > 0`, giving near-zero CPU usage.
2. **WebSocket Worker Thread**:
   - Non-blocking read/write loop (e.g. `tungstenite` with `tcp.set_nonblocking(true)`) + channel to render/main loop + `1.2s` auto-reconnect.
3. **Action Game / Emulator Mode (10-key Reference: `gba-phone-plugin`)**:
   - Declare `"disable_hold_exit": true, "key_release": true` in both `plugin.json` and WS `hello`.
   - Handle `phase == "press"` and `phase == "release"` for responsive button holds (jump, run, charge).
   - Full 10-key handheld layout (as implemented in `gba-phone-plugin`):
     - `up/down/left/right` -> D-Pad
     - `confirm` (`A`) / `back` (`B`) -> GBA `A` / `B` (instant, zero hold delay)
     - `lb` (`LB`/`Q`) / `rb` (`RB`/`E`) -> GBA `L` / `R` shoulder buttons
     - `fn1` (`X`) -> `START`, `fn2` (`Y`) -> `SELECT`, chord `X+Y` -> Quick Menu (save-state, speed toggle, explicit "Return to Phone Hub" sending `exit`).
     - OS force-exit is automatically `Hold R3 / H` (≥ 550 ms); short-press `R3 / H` exits Phone Hub.
   - Store `.sav` / save-states inside `LARP_PHONE_DATA_DIR` (`plugins/<id>/data/saves`) and optional user ROMs in `plugins/<id>/roms` (both `data/` and `roms/`, including Windows junctions, are atomically preserved across `.lpp` upgrades!).
4. **Background Audio / Notification Apps**:
   - Online music/radio: declare `"background_audio": true`; keep audio thread alive on `blur`/`suspend`; send `audio_focus: "acquire"` when playing and `"release"` when paused.
   - Alerts/mirrors: declare `"notifications": true` (and optionally `"autostart": true`); emit `{"type":"notification","title":...,"body":...,"badge_count":...}` while blurred.

---

## Track D — Existing Web Page / WebApp Wrapper (Tauri 2 WebView2 Shell)

**Proven reference**: `webapp-phone-plugin` (`x-phone.lpp`, `tiktok-phone.lpp`, `bili-live`) & `phone-hub/docs/plugin-ecosystem.md` §3.

### Architecture
Build (or extend `webapp-phone-plugin` with a new manifest + site JS script) a lightweight Tauri 2 Rust shell wrapping the target mobile web URL:

1. **Dual Launch Modes**:
   - **`--login` mode** (declared via `"login_args": ["--login"]` in `plugin.json`):
     - Opens a normal visible, resizable desktop window (`520×900`, `decorations: true`, `skip_taskbar: false`) at the target site URL.
     - Does **NOT** connect to Phone Hub WS, does **NOT** create `LPS1` SHM, does **NOT** inject key navigation takeover.
     - User signs in normally (password / QR / 2FA / passkey / CAPTCHA) and closes the window.
   - **`--gta6-phone` mode** (default when launched by Phone Hub):
     - Opens `512×1024` WebView2 window with mobile User-Agent (e.g. modern Android/iOS Chrome UA) and `initialization_script` injecting the site's 10-key controller + CSS focus ring.
     - **Always run the Phone Hub WebSocket client in Rust** and bridge incoming `input` / `lifecycle` / `config_update` into the page via `webview.eval(...)`, and send page -> Rust events (`exit`, `audio_focus`, `toast`, login-required) via Tauri IPC — this completely bypasses strict site `Content-Security-Policy: connect-src` headers (X, TikTok, Bilibili, GitHub, etc.).

2. **Self-Contained WebView2 Data Folder (`plugins/<id>/data/webview2`)**:
   - Prefer `WEBVIEW2_USER_DATA_FOLDER` (injected by Phone Hub as `plugins/<id>/data/webview2`), falling back to `LARP_PHONE_DATA_DIR/webview2`, and when launched manually outside Hub, `<exe_dir>/data/webview2`.
   - Both `--login` and `--gta6-phone` MUST resolve to the **exact same `data_directory`** so login cookies/tokens are shared immediately, never leak into `%LOCALAPPDATA%`, and survive `.lpp` upgrades automatically.

3. **Proxy & Volume Profile Support**:
   - Standard `settings_schema`:
     - `proxy` (`string`, default `""`, e.g. `http://127.0.0.1:7890` or `socks5://127.0.0.1:7890`)
     - `volume` (`number`, `0..100`, default `50`)
     - `auto_mute_on_blur` (`bool`, default `true`)
   - Read initial `proxy` from `LARP_PHONE_PROFILE_PATH` JSON **before** constructing the WebView2 builder so `--proxy-server=<proxy>` can be passed via `additional_browser_args` in BOTH `--login` and `--gta6-phone` modes!
   - Apply `volume` and `auto_mute_on_blur` live on `welcome.profile` and `config_update` by updating all `video, audio` elements inside the page.

4. **Site-Specific Injection Script Checklist**:
   - **Mobile layout cleanup**: Inject CSS hiding "Open in App" banners, cookie nags, desktop sidebars, and scrollbars; enforce `512px` width fit.
   - **Deterministic focus manager**: Maintain an explicit focused element index (e.g. feed cards, list rows, tabs) with a crisp high-contrast outline (`outline: 3px solid <accent>`) and `scrollIntoView({ block: 'center', behavior: 'smooth' })`. Use `lb`/`rb` for quick tab/page switching when helpful.
   - **Login wall detection**: Observe `location.href` / DOM login prompts (e.g. `/i/flow/login`, `/login`); if detected, send a Hub `toast`: `"尚未登录，请在桌面 WebUI 点击「打开登录窗口」完成登录"`.
   - **Media & `audio_focus` bridge**: Hook `document.addEventListener('play', ..., true)` / `pause` / `ended` to emit `audio_focus` `acquire`/`release`, and pause/mute all `video, audio` elements immediately on `blur`/`suspend` (when `auto_mute_on_blur` is true).
   - **SPA resilience**: Use `MutationObserver` + semantic selectors (`article`, `[role="tablist"]`, `[data-testid=...]`) instead of fragile hashed CSS class names.
