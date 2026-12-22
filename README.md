# LarpPhone (`larp-phone`)

WebView2-unified in-game smartphone OS, WebApp/Native runtime host, and **LarpPhoneApp** (`.lpa`) ecosystem for **GTA VI (`larp`)**.

GTA6 (`larp`) 游戏内 GTA VI Leonida 风格统一 WebView2 手机系统与 **LarpPhoneApp** 运行宿主（单文件 `larp-phone.exe`）：内置 WebView2 3×4 多页桌面、双 Tab 音乐播放器（支持 `.lrc` 与音频内嵌歌词、自适应响度均衡、50% 增益上限与系统默认音频输出热切换）、内置 3 Tab 系统设置、游戏内原生单行长胶囊 Overlay（歌词 + App 通知，支持 6 锚点 + 像素偏移 + 缩放实时调节）、Web 优先应用运行时（静态 H5 / 远程 URL / 托管本地后端 / 混合模式 + 固定安全域名 `http://<app_id>.larpphone.local/`）、独立桌面管理窗口（不调用外部 Chrome/Edge）、三槽无锁三缓冲共享内存推流（`LPS1`）、双 Named Pipe 零 WebSocket 通信、11 键独占输入路由与 Windows Job Object 进程树管理。

---

## Single Binary, Unified WebView2 Architecture

`larp-phone.exe` is a single Windows executable with subcommands:

| Invocation | Role |
|---|---|
| `larp-phone.exe [--config <path>] [--watch-pid <pid>] [--always-open]` | **Phone OS Host**: renders GTA VI Leonida OS Home (3×4 multi-page + edge flip + `LB`/`RB` paging) / 2-Tab Music / 3-Tab Settings / Toast UI via hidden system WebView2 (`http://os.larpphone.local/os`), owns master SHM `Local\LarpPhoneStreamFB` (`LPS1` 3-slot triple buffer) & `Local\LarpPhoneHud` (`LPHD` native game overlay capsule for lyrics & App notifications), watches `Local\LarpPhoneStatus` (`LPST`), handles 11-key input hijack, and serves **Dual Named Pipes** (`\\.\pipe\LarpPhoneCtrl` NDJSON + `\\.\pipe\LarpPhoneFrame` `LPH1`/`LPF1`, zero WebSocket / dynamic `127.0.0.1:0` UI HTTP). |
| `larp-phone.exe manager [--config <path>]` | **Built-in Desktop Manager Window**: opens a dedicated WebView2 window on `http://manager.larpphone.local/` for App Store (`.lpa`), drag-and-drop install & desktop reordering, Profile settings, Music library, and App login windows — works both attached to a running OS host and standalone offline, **never launches external Chrome/Edge**. |
| `larp-phone.exe webapp-host ...` | **Hidden WebApp Host** (spawned per running WebApp): hosts the app's VirtualHost (`http://<app_id>.larpphone.local/`), supervises optional managed local backend (`python`/`node`/`.exe`), injects frozen `window.larpPhoneApp` JS SDK bridged over `\\.\pipe\LarpPhoneCtrl`, and streams `512×1024` BGRA8 frames over `\\.\pipe\LarpPhoneFrame`. |
| `larp-phone.exe app <install\|list\|remove\|profile>` | **CLI App Manager**: install `.lpa` packages (local file or HTTPS URL), list installed apps, remove apps, or inspect/edit Profiles. |

---

## LarpPhoneApp (`.lpa`) — Web-First Runtime Model

In `app.json`, `runtime` defaults to `"webapp"`:

1. **WebApp (`"runtime": "webapp"`, default)** — Zero SHM / zero WebSocket code required:
   - **Mode 1 (Remote URL)**: e.g. X, TikTok, Bilibili Live (`url` + optional `inject_js` + `login_url`, zero `.exe` inside `.lpa`).
   - **Mode 2 (Static H5)**: `static_dir: "web"` served at permanent Secure Context origin `http://<app_id>.larpphone.local/`.
   - **Mode 3 (Managed Local Backend)**: `backend: { command, args, port: 0, health_path }` — host allocates port (or honors fixed port + fallback), supervises backend inside a nested Windows Job Object, and reverse-proxies HTTP/Range/SSE/WebSocket under `http://<app_id>.larpphone.local/` so `localStorage`/`IndexedDB`/cookies never break when ports change.
   - **Mode 4 (Hybrid)**: `static_dir` + `backend` + `api_prefix` (e.g. `["/api/", "/ws/"]`).
2. **Native (`"runtime": "native"`)** — Opt-in direct-SHM mode for game emulators or existing native pipelines (e.g. GBA emulator, Electron apps).

See the full architecture & protocol specification:
- [LarpPhone & LarpPhoneApp Architecture Specification](docs/larp-phone-app-architecture.md)
- [Overlay Capsule, App Notification Protocol & 3-Tab Settings Design](docs/overlay-and-notification-design.md)
- Reference WebApp examples:
  - [`examples/static-notes`](examples/static-notes/) — Mode 2 Static H5 WebApp
  - [`examples/python-backend-demo`](examples/python-backend-demo/) — Mode 3 Managed Python Backend WebApp (`port: 0` + VirtualHost)

---

## AI Skill: Build & Adapt LarpPhoneApps (`.lpa`)

This repository ships a reusable agent skill at [`.agents/skills/larp-phone-app-adapter/SKILL.md`](.agents/skills/larp-phone-app-adapter/SKILL.md) for AI coding agents and contributors to build new WebApps or adapt existing projects into compliant `.lpa` packages.

Included stdlib-only Python 3 verification scripts:
```powershell
# Static validator for app.json / app directory / .lpa archive
python .agents/skills/larp-phone-app-adapter/scripts/validate_lpa.py path/to/app.lpa

# Live zero-GTA6 E2E verifier (Dual Named Pipes: Ctrl NDJSON + LPH1/LPF1 + PNG dump)
python .agents/skills/larp-phone-app-adapter/scripts/mock_phone_verifier.py `
  --manifest path/to/app.json `
  --phone-exe .\target\release\larp-phone.exe `
  --dump-png preview.png
```

---

## Controls (Gamepad & Keyboard 1:1 Aligned)

While LarpPhone is active, **only** the 11 keys below are hijacked from GTA VI (pure XInput + Win32 keyboard). Triggers (`LT`/`RT`), analog sticks, `WASD`, and mouse continue passing through to the game.

| Action | Gamepad | Keyboard | Delivered to App? |
|---|---|---|---|
| Toggle LarpPhone On / Off (remembered across phone re-opens) | `R3` (Right Stick Click) | `H` | No (OS toggle, 0-frame leak) |
| **Force-exit any App back to LarpPhone Home** | **Hold `B` (normal) / Hold `R3` (game mode, ≥ 550 ms)** | **Hold `Backspace` / Hold `H` (≥ 550 ms)** | No (OS Home key) |
| Navigate Up / Down / Left / Right | `D-Pad` | `Arrow Keys` | Yes (`up` / `down` / `left` / `right`) |
| Confirm / Play / Pause | `A` | `Enter` | Yes (`confirm`) |
| Back / App-decided Exit | Short press `B` (instant in game mode) | Short press `Backspace` | Yes (`back`) |
| Function 1 / Function 2 | `X` / `Y` | `X` / `Y` | Yes (`fn1` / `fn2`) |
| Left / Right Shoulder (e.g. GBA L / R) | `LB` / `RB` | `Q` / `E` | Yes (`lb` / `rb`) |

---

## Quick Start

### Option A: Download Portable Bundle (Recommended)
Download `larp-phone-bundle-*.zip` from [Releases](https://github.com/bramblex/larp-phone/releases) — includes patched `larp.exe`, single-binary `larp-phone.exe`, `larp-phone-manager.cmd`, and upstream `larp` runtime DLLs.
Browse & install `.lpa` apps from [bramblex/larp-phone-apps](https://github.com/bramblex/larp-phone-apps/releases) inside the built-in Manager window.

### Option B: Build from Source (Patch-based, no `larp` fork required)
```powershell
# 1. Fetch upstream larp (pinned in larp-patch/upstream.json), apply hooks.patch & build larp.exe
.\larp-patch\apply-and-build.ps1 -Test

# 2. Test & build single-binary larp-phone.exe
cargo test --workspace
cargo build --release

# 3. Open built-in Desktop Manager (WebView2, http://manager.larpphone.local/)
.\target\release\larp-phone.exe manager --config ..\..\runtime\Larp-Phone\larp-phone.json
```

---

## License

GPL-3.0-only (matching `larp` and the LarpPhoneApp ecosystem).
