# LarpPhoneApp Adaptation Tracks

---

## Track 1 — Remote Website (Default `runtime: "webapp"`, Zero `.exe`, ~10 KB `.lpa`)

**References**: `src/apps/webapps/x-phone/`, `tiktok-phone/`, `bili-live/`.

1. Write `app.json` (omit `runtime`, set `webapp.url`, optional `webapp.login_url`, `user_agent: "ios"|"android"`, `scripts: ["scripts/site.js"]`, `reload_url_on_settings` if `url` uses `{{setting}}`).
2. Write `scripts/site.js` using `window.larpPhoneApp`:
   - `app.onInput(({ key, phase }) => ...)` for all 10 keys (`lb`/`rb` great for tab/channel/volume shortcuts).
   - `app.onLifecycle(state => ...)` and `app.onProfile(settings => ...)`.
   - `app.toast(...)` if redirected to a login wall; `app.exit('user_back')` on root `back`.
   - Never call `new WebSocket('ws://127.0.0.1:...')` from page JS — `window.larpPhoneApp` bridges through Rust IPC and is 100% immune to site CSP!
3. Bundle `app.json` + `icon.png` + `LICENSE` + `scripts/` into `<id>.lpa`.

---

## Track 2 — Static Local H5 WebApp (Default `runtime: "webapp"`, Zero `.exe`, ~15 KB `.lpa`)

**Reference**: `examples/static-notes/`.

1. Place HTML/JS/CSS/WASM assets under `www/` (`www/index.html`).
2. In `app.json`, set `"webapp": { "static_dir": "www", "url": "/index.html", "fps": 20 }`.
3. LarpPhone serves `www/` at permanent Secure Context origin **`http://<app_id>.larpphone.local/`** (with MIME types and HTTP `Range` support for media). `localStorage`, `IndexedDB`, ES modules, and WebAudio all work out of the box and persist across upgrades inside `apps/<id>/data/webview2/`.
4. Use `window.larpPhoneApp.onInput` / `onProfile` / `exit` / `toast`.

---

## Track 3 — Managed Local Backend + Web UI (Default `runtime: "webapp"`, Zero SHM / Zero Electron!)

**Reference**: `examples/python-backend-demo/`.

Ideal for Python (`FastAPI` / `Flask` / `http.server`), Node (`Express` / `Hono`), Go, Rust, or bundled `.exe` web servers:
1. Bind your backend strictly to `127.0.0.1` on `int(os.environ["LARP_BACKEND_PORT"])` (or fixed port if declared).
2. Store all writable databases, caches, and downloads inside `os.environ["LARP_PHONE_DATA_DIR"]` (`apps/<id>/data/`).
3. Expose a lightweight health endpoint (e.g. `GET /health` -> `200 OK`) and set `"ready_path": "/health"` in `webapp.backend`.
4. Set `"url": "/"` (or `"/phone"`), and optionally `"login_url": "/settings"` for a desktop configuration/login window!
5. Hybrid mode: set BOTH `"static_dir": "www"` AND `"backend": { ..., "api_prefix": "/api" }` so static frontend and backend API share the exact same origin `http://<app_id>.larpphone.local/` with zero CORS!
6. `larp-phone.exe webapp-host` automatically allocates a conflict-free port (`port: 0`), starts the backend inside a nested Windows Job Object (zero orphan processes on exit!), logs stdout/stderr to `apps/<id>/data/backend.log`, proxies HTTP + SSE + `Range` + WebSocket `Upgrade` under `http://<app_id>.larpphone.local/`, and renders/streams the UI via hidden WebView2.

---

## Track 4 — Explicit Native Direct-Pipe App (`"runtime": "native"`)

**References**: `src/apps/gba-phone-plugin/` (pure Rust 60 FPS GBA emulator), `src/apps/HGhub/` (Tauri 2), `src/apps/hongguo-open-player/` (Electron OSR).

Use ONLY when WebView2 is unsuitable (action emulators, native GPU/WGC capture, or existing heavy desktop apps):
1. Explicitly set `"runtime": "native"` and `"entry": { "cmd": "...", "args": [...], "cwd": "." }` in `app.json`.
2. Connect directly to `LARP_PHONE_WS` (`ws://127.0.0.1:19880/ws`), send `hello`, handle 10-key `input` (`disable_hold_exit: true`, `key_release: true` for action games/emulators — `Hold R3/H` force-exits), `lifecycle`, `config_update`, `ping`.
3. Open `LARP_PHONE_FRAME_PIPE` (`\\.\pipe\LarpPhoneFrame`) with standard file write APIs (Rust `OpenOptions::write(true)`, Node `fs.openSync(pipe, 'w')`, Python `open(pipe, 'wb', buffering=0)` — zero Win32 FFI, zero helper subprocess), send 1 `LPH1` handshake, then `512×1024` `LPF1` (`BGRA8` or `RGBA8`) frames. Stop writing immediately on `blur` / `suspend`.
4. Keep all writable files in `LARP_PHONE_DATA_DIR` (`apps/<id>/data/`) and ROMs in `apps/<id>/roms/` (both preserved across `.lpa` upgrades).
