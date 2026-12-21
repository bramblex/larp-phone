# Adaptation Tracks & Reference Patterns

Choose the track matching your source app or web page. All tracks follow the exact same Phone Hub control/data plane contract.

---

## Track A — Existing Electron App (Offscreen Render + `phone-shm-sink.exe`)

**Proven reference**: `hongguo-open-player` (`src/electron/gta6-phone.js` + `phone.html`/`phone.js`).

### Architecture
1. **Main process (`gta6-phone.js`)**:
   - Detect plugin mode via `process.argv.includes('--gta6-phone') || Boolean(process.env.LARP_PHONE_HUB_WS)`.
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
   - Subscribe to `webContents.on('paint', (_ev, _dirty, image) => ...)`:
     - Resize to `512×1024` only if size differs; call `image.toBitmap()` (already BGRA8 on Windows!).
     - Cache `lastFrameBuf` so re-focusing immediately pushes a frame.
     - Drop frame if `sinkProc.stdin.writableLength > expectedBytes * 2` (backpressure guard).
     - Write 4-byte LE length + `bitmapBuf` to `sinkProc.stdin`.
   - Throttle on `blur`/`suspend`: send 4-byte `0` idle marker to `sinkProc.stdin` AND call `webContents.setFrameRate(2)`. On `focus`: call `webContents.setFrameRate(targetFps)` (default `30`), re-emit `lastFrameBuf`, and `webContents.invalidate()`.
   - Expose minimal IPC via preload (`setStreaming(bool)`, `setTargetFps(n)`, `terminate()`).
2. **Renderer (`phone.html` / `phone.js`)**:
   - Connects directly to `LARP_PHONE_HUB_WS` via standard browser `WebSocket`.
   - Renders a dedicated `512×1024` portrait UI (or hides desktop chrome and switches to a phone-optimized view).
   - Handles `welcome`, `config_update`, `lifecycle`, `input`, `ping`.
   - Sends `audio_focus` (`acquire`/`release`) on HTML `<video>`/`<audio>` `play`/`pause`/`ended` events.
3. **Packaging (`.lpp`)**:
   - Build portable unpacked Electron dir: `npx electron-builder --win --x64 --dir --publish never`.
   - Stage `plugin.json`, `icon.png`, `LICENSE`, `app/` (`win-unpacked` contents), and `app/phone-shm-sink.exe`.
   - `plugin.json`: `"entry": { "cmd": "app/<App>.exe", "args": ["--gta6-phone"], "cwd": "app" }`.
   - Keep unpacked `.lpp` `<= 256 MiB` (strip `.map`, unused locales, test fixtures if needed).

### Common Electron Pitfalls
- **HiDPI scaling mismatch**: Always check `image.getSize()` and resize to `512×1024` before `toBitmap()`, otherwise frame byte length != `2,097,152` and `phone-shm-sink.exe` drains/ignores it.
- **Audio muted by default / autoplay**: Call `webContents.setAudioMuted(false)` and pass `app.commandLine.appendSwitch('autoplay-policy', 'no-user-gesture-required')` before `app.whenReady()`.
- **User data isolation**: If the app persists Electron `userData` (cookies/localStorage), redirect `app.setPath('userData', ...)` to a sibling folder of `LARP_PHONE_PROFILE_PATH` so `.lpp` upgrades never wipe login state.

---

## Track B — Existing Tauri 2 App (Rust Built-in `LPS1` SHM)

**Proven reference**: `HGhub` (`src-tauri/src/gta6_remote.rs` + `src/Gta6PhoneView.tsx`).

### Architecture
1. **Rust backend (`gta6_remote.rs`)**:
   - Detect `--gta6-phone` or `LARP_PHONE_HUB_WS`.
   - Expose Tauri commands: `is_gta6_phone_mode`, `get_gta6_phone_config` (reads env vars), `set_gta6_phone_streaming(active: bool)`.
   - Resize main `WebviewWindow` to `LogicalSize::new(512.0, 1024.0)` (or physical `512×1024`, accounting for DPI!).
   - Spawn a background thread creating `CreateFileMappingW(INVALID_HANDLE_VALUE, ..., "Local\\LarpPhoneApp_<id>")` and capturing the window HWND at ~30 FPS via `PrintWindow(hwnd, src_dc, PW_RENDERFULLCONTENT)` -> `StretchBlt(..., HALFTONE)` into a top-down 32-bit `CreateDIBSection` (`biHeight = -(height as i32)`) -> copy to `shm_ptr + 64` -> `fence(Release)` -> write 64-byte `LPS1` header -> `fence(Release)`.
   - When `PHONE_STREAMING` transitions `true -> false`: write `frame_seq = 0` header and sleep `60 ms` per idle poll.
   - Note: `PrintWindow` requires the HWND to be visible and not minimized (`!IsIconic`). To keep it unobtrusive on desktop without hiding it from DWM, position it off-monitor or borderless without taskbar activation (`skip_taskbar(true)` + `decorations(false)`), while verifying `PrintWindow` still captures non-black pixels on the target Windows version.
2. **Frontend (React / Vue / Svelte)**:
   - On startup, query `invoke('is_gta6_phone_mode')`; if `true`, mount a dedicated `<PhoneView />` (`512×1024` portrait layout).
   - Connect to `ws_url`, handle `welcome.profile` + `config_update`, `lifecycle`, `input`, `ping`.
   - Call `invoke('set_gta6_phone_streaming', { active })` on `focus`/`blur`/`suspend`/`exit`.
3. **Packaging (`.lpp`)**:
   - Single release binary (`src-tauri/target/release/<app>.exe`) + `plugin.json` + `icon.png` + `LICENSE` -> typically `4–8 MiB`.

---

## Track C — Native / Rust / C++ / Python / Emulator App

**Proven references**: `gba-phone-plugin` (pure Rust) and `phone-hub/examples/demo_plugin.py` (Python).

### Architecture
1. **Direct `LPS1` SHM Publisher**:
   - Rust: copy the `ShmWriter` pattern (`CreateFileMappingW` + `MapViewOfFile` + seqlock `fence(Ordering::Release)`). Supports both `RGBA8 (0)` and `BGRA8 (1)` — Hub converts RGBA8 -> BGRA8 automatically.
   - Python: `mmap.mmap(-1, 64 + W*H*4, tagname=SHM_NAME, access=mmap.ACCESS_WRITE)` + `struct.pack("<4sIIIIIQQI20s", ...)`.
   - Static / on-demand apps (readers, dashboards, comics): ONLY increment `frame_seq` when content changes! Hub retains the last frame while `frame_seq > 0`, giving near-zero CPU usage.
2. **WebSocket Worker Thread**:
   - Non-blocking read/write loop (e.g. `tungstenite` with `tcp.set_nonblocking(true)`) + channel to render/main loop + `1.2s` auto-reconnect.
3. **Action Game / Emulator Mode**:
   - Declare `"disable_hold_exit": true, "key_release": true` in both `plugin.json` and WS `hello`.
   - Handle `phase == "press"` and `phase == "release"` for responsive button holds (jump, run, charge).
   - Map `fn1` / `fn2` to Start / Quick Menu (with save-state, speed toggle, and explicit "Return to Phone Hub" menu item sending `exit`).
   - Store `.sav` / save-states under a sibling directory of `LARP_PHONE_PROFILE_PATH` (never inside `plugins/<id>/`).
4. **Background Audio / Notification Apps**:
   - Online music/radio: declare `"background_audio": true`; keep audio thread alive on `blur`/`suspend`; send `audio_focus: "acquire"` when playing and `"release"` when paused.
   - Alerts/mirrors: declare `"notifications": true` (and optionally `"autostart": true`); emit `{"type":"notification","title":...,"body":...,"badge_count":...}` while blurred.

---

## Track D — Existing Web Page / WebApp Wrapper (Tauri 2 WebView2 Shell)

**Spec reference**: `phone-hub/docs/plugin-ecosystem.md` §3 (X, TikTok, Bilibili, YouTube Shorts, web tools).

### Architecture
Build a dedicated lightweight Tauri 2 Rust crate (`<id>-phone/`) wrapping the target mobile web URL:

1. **Dual Launch Modes**:
   - **`--login` mode** (declared via `"login_args": ["--login"]` in `plugin.json`):
     - Opens a normal visible, resizable desktop window (`520×900`, `decorations: true`, `skip_taskbar: false`) at the target site URL.
     - Does **NOT** connect to Phone Hub WS, does **NOT** create `LPS1` SHM, does **NOT** inject 8-key navigation takeover.
     - User signs in normally (password / QR / 2FA / passkey / CAPTCHA) and closes the window.
   - **`--gta6-phone` mode** (default when launched by Phone Hub):
     - Opens `512×1024` WebView2 window with mobile User-Agent (e.g. modern Android/iOS Chrome UA) and `initialization_script` injecting the site's 8-key controller + CSS focus ring + WS client (or Rust-side WS client forwarding events via `window.eval(...)` / Tauri events — **prefer Rust-side WS client** so strict site CSP `connect-src` rules NEVER block `ws://127.0.0.1:19880/ws`!).

> **Critical WebApp CSP Insight**: Many production websites (X, TikTok, GitHub, etc.) enforce strict `Content-Security-Policy: connect-src` headers that block browser JS from opening `ws://127.0.0.1:19880/ws`. Always run the Phone Hub **WebSocket client in Rust** (like `gba-phone-plugin`) and bridge incoming `input` / `lifecycle` / `config_update` into the page via `webview.eval(...)`, and send page -> Rust events (`exit`, `audio_focus`, `toast`, login-required) via a Tauri invoke / custom IPC handler!

2. **Profile-Isolated WebView2 Data Folder**:
   - Derive the WebView2 `data_directory` strictly from `LARP_PHONE_PROFILE_PATH`:
     ```rust
     // LARP_PHONE_PROFILE_PATH = .../profiles/<active_profile>/<id>.json
     // -> user_data_folder     = .../profiles/<active_profile>/<id>_webview
     ```
   - Fallback when run manually with `--login` outside Hub: inspect `../phone-hub.json` (or `../../phone-hub.json`) to resolve `profiles_dir` & `active_profile`, falling back to `./profile_data/<id>_webview`.
   - Both `--login` and `--gta6-phone` MUST resolve to the **exact same `data_directory`** so login cookies/tokens are shared immediately and survive `.lpp` upgrades.

3. **Proxy & Volume Profile Support**:
   - Standard `settings_schema`:
     - `proxy` (`string`, default `""`, e.g. `http://127.0.0.1:7890` or `socks5://127.0.0.1:7890`)
     - `volume` (`number`, `0..100`, default `50`)
     - `auto_mute_on_blur` (`bool`, default `true`)
   - Read initial `proxy` from `LARP_PHONE_PROFILE_PATH` JSON **before** constructing the WebView2 builder so `--proxy-server=<proxy>` can be passed via `additional_browser_args` in BOTH `--login` and `--gta6-phone` modes!
   - Apply `volume` and `auto_mute_on_blur` live on `welcome.profile` and `config_update` by updating all `video, audio` elements inside the page.

4. **Site-Specific Injection Script Checklist**:
   - **Mobile layout cleanup**: Inject CSS hiding "Open in App" banners, cookie nags, desktop sidebars, and scrollbars; enforce `512px` width fit.
   - **Deterministic focus manager**: Maintain an explicit focused element index (e.g. feed cards, list rows, tabs) with a crisp high-contrast outline (`outline: 3px solid <accent>`) and `scrollIntoView({ block: 'center', behavior: 'smooth' })`.
   - **Login wall detection**: Observe `location.href` / DOM login prompts (e.g. `/i/flow/login`, `/login`); if detected, send a Hub `toast`: `"尚未登录，请在桌面 WebUI 点击「打开登录窗口」完成登录"`.
   - **Media & `audio_focus` bridge**: Hook `document.addEventListener('play', ..., true)` / `pause` / `ended` to emit `audio_focus` `acquire`/`release`, and pause/mute all `video, audio` elements immediately on `blur`/`suspend` (when `auto_mute_on_blur` is true).
   - **SPA resilience**: Use `MutationObserver` + semantic selectors (`article`, `[role="tablist"]`, `[data-testid=...]`) instead of fragile hashed CSS class names.
