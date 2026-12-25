<img src="brand/logo.png" width="96" height="96" alt="Vice Phone">

# Vice Phone

[English](#english) · [简体中文](#简体中文)

---

## English

WebView2-unified in-game smartphone OS, native zero-console GUI Launcher (`Launcher.exe`), and **Vice Phone App** (`.lpa`) ecosystem for **GTA VI (`larp` & `VODKA`)**.

When both backends are installed, the launcher defaults to VODKA and remembers an explicit choice of LarpCity. Each backend keeps its own saves and cache. Both share Vice Phone, its apps and input handling.

- **Unified Leonida / GTA VI UI**: `Launcher.exe`, Phone OS (3×4 multi-page desktop, 2-Tab Music player with `.lrc`/embedded lyrics & loudness normalization, 3-Tab Settings), built-in Desktop Manager (`http://manager.larpphone.local/`), and native single-line in-game HUD Overlay (lyrics + App notifications, 6 anchors + pixel offset + scale).
- **Game clock**: Home, Music, Settings and the app loading screen follow the in-game time on game build 1.0.2.1. Standalone mode (`--always-open`) or an unavailable game clock uses Windows local time.
- **Bilingual i18n (`zh-CN` / `en-US`)**: Automatically syncs live with `larp`'s F10 display language via `LPST (+48..64)` (falling back offline to `settings.ini` and Windows UI language), with manual override in Launcher, Manager, and Phone Settings. Passes `locale` to third-party apps via `i18n_v1` (`Welcome.locale`, `type: "locale"`, `window.larpPhoneApp.locale` / `onLocale`, `LARP_PHONE_LOCALE`).
- **Web-First `.lpa` Runtime & Dual Named Pipes**: Permanent VirtualHost Secure Context (`http://<app_id>.larpphone.local/`), nested Windows Job Object supervision for optional managed backends, lock-free 3-slot triple-buffer `LPS1` SHM, and Dual Named Pipes (`\\.\pipe\LarpPhoneCtrl` NDJSON + `\\.\pipe\LarpPhoneFrame` `LPH1`/`LPF1`, zero WebSocket).

### Binaries & Subcommands

| Binary / Invocation | Role |
|---|---|
| `Launcher.exe` | **Zero-Console WebView2 GUI Launcher**: game directory picker (`game_scarlett_master.exe`), Xbox Series S / X presets, Skip Intro & Auto Vice Phone toggles, 3-second click-to-cancel auto-launch countdown, one-click Desktop shortcut creation, Vice Phone Manager button, and bilingual `zh-CN` / `en-US` UI. |
| `larp-phone.exe [--config <path>] [--watch-pid <pid>] [--always-open]` | **Phone OS Host**: renders OS Home / Music / Settings / Toast UI via hidden WebView2 (`http://os.larpphone.local/os`), owns `LPS1` & `LPHD` SHM, observes `LPST` telemetry (wheel, input mode, live `larp` language), routes Gamepad + PC KBM/Mouse inputs, and serves Dual Named Pipes. |
| `larp-phone.exe manager [--config <path>]` | **Built-in Desktop Manager Window**: dedicated WebView2 window on `http://manager.larpphone.local/` for App Store (`.lpa`), drag-and-drop install & reordering, custom `apps_dir` / music folder picker, Overlay tuning, Profiles, and App login windows. |
| `larp-phone.exe webapp-host ...` | **Hidden WebApp Host**: hosts `http://<app_id>.larpphone.local/`, supervises optional managed local backend, injects frozen `window.larpPhoneApp` JS SDK (`inputMode`, `locale`, `keyHints`, `onInputMode`, `onLocale`), and streams `512×1024` BGRA8 frames over `LarpPhoneFrame`. |
| `larp-phone.exe app <install\|list\|remove\|profile>` | **CLI App Manager**: install `.lpa` packages (local file or HTTPS URL), list, remove, or inspect/edit Profiles. |

### Vice Phone App (`.lpa`) Runtime Modes (`runtime` defaults to `"webapp"`)
1. **WebApp (`"runtime": "webapp"`, default)**:
   - **Mode 1 (Remote URL)**: remote web apps with optional scripts/styles & `login_url` (zero `.exe`).
   - **Mode 2 (Static H5)**: `static_dir` served at `http://<app_id>.larpphone.local/`.
   - **Mode 3 (Managed Local Backend)**: `backend` (`python`/`node`/`.exe`, `port: 0` ephemeral allocation) reverse-proxied under `http://<app_id>.larpphone.local/` (HTTP/Range/SSE/WebSocket).
   - **Mode 4 (Hybrid)**: `static_dir` + `backend` + `api_prefix`.
2. **Native (`"runtime": "native"`)**: opt-in direct Named Pipe mode for emulators or native engines (e.g. `gba-emu`).

Docs & Examples:
- [Vice Phone & Vice Phone App Architecture Specification](docs/larp-phone-app-architecture.md)
- [Overlay Capsule, App Notification Protocol & 3-Tab Settings Design](docs/overlay-and-notification-design.md)
- AI Adapter Skill: [`.agents/skills/larp-phone-app-adapter/SKILL.md`](.agents/skills/larp-phone-app-adapter/SKILL.md) (with `validate_lpa.py` and `mock_phone_verifier.py`)
- Examples: [`examples/static-notes`](examples/static-notes/) · [`examples/python-backend-demo`](examples/python-backend-demo/)

### Controls (Gamepad & Native PC KBM/Mouse Aligned)

While Vice Phone is active, **only** the phone bindings below are hijacked from GTA VI. Triggers (`LT`/`RT`), analog sticks, `WASD`, `Space`, `Shift`, and mouse camera look always stay free for GTA VI. On the home screen, Back puts the phone away and remembers Vice Phone. In an app or submenu, Back stays local. Active device (`input_mode_v1`) and locale (`i18n_v1`) are broadcast live to connected apps.

| Action | Gamepad | PC Keyboard & Mouse | Delivered to App? |
|---|---|---|---|
| Toggle Vice Phone On / Off (remembered on re-open) | Short press `R3` | Short press `C` / `MMB` | No (OS toggle) |
| **Force-exit any App to Vice Phone Home** | **Hold `R3` (≥ 550 ms)** | **Hold `C` / `MMB` (≥ 550 ms)** | No (OS Home key) |
| Navigate Up / Down / Left / Right | `D-Pad` | `Arrow Keys` + Mouse Wheel (`up`/`down`) | Yes (`up`/`down`/`left`/`right`) |
| Confirm / Play / Pause | `A` | `Enter` / `LMB` | Yes (`confirm`) |
| Back / Cancel | `B` (instant) | `Backspace` / `RMB` | Yes, while an app is active (`back`) |
| Function 1 / Function 2 | `X` / `Y` | `R` / `F` | Yes (`fn1` / `fn2`) |
| Left / Right Shoulder (Tabs / GBA L & R) | `LB` / `RB` | `Q` / `E` / `Mouse4` / `Mouse5` | Yes (`lb` / `rb`) |

### Quick Start
### Windows x64 downloads

[Website](https://bramblex.github.io/vice-phone/) · [VODKA release notes](https://github.com/bramblex/vice-phone/releases/tag/vodka-v0.9.1-v1.0.0-alpha.4) · [App catalog Alpha 2](https://github.com/bramblex/vice-phone-apps/releases/tag/v1.0.0-alpha.2)

- [VODKA v0.9.1 · Alpha 4 ZIP](https://github.com/bramblex/vice-phone/releases/download/vodka-v0.9.1-v1.0.0-alpha.4/vice-phone-bundle-vodka-v0.9.1-v1.0.0-alpha.4.zip) · [SHA-256](https://github.com/bramblex/vice-phone/releases/download/vodka-v0.9.1-v1.0.0-alpha.4/vice-phone-bundle-vodka-v0.9.1-v1.0.0-alpha.4.sha256.txt)
- [LarpCity v1.4-rc.3 · Alpha 3 ZIP](https://github.com/bramblex/vice-phone/releases/download/larp-v1.4-rc.3-v1.0.0-alpha.3/larp-phone-bundle-larp-v1.4-rc.3-v1.0.0-alpha.3.zip) · [SHA-256](https://github.com/bramblex/vice-phone/releases/download/larp-v1.4-rc.3-v1.0.0-alpha.3/larp-phone-bundle-larp-v1.4-rc.3-v1.0.0-alpha.3.sha256.txt)

Alpha 4 ships for VODKA only. Extract each backend to its own empty folder and back up saves before upgrading. Run `Launcher.exe`, select your own game directory and start with Series S. Install apps in Manager.

This build changes GPU command batching and input handling. The fix for input capture while lying in bed with no visible phone still needs in-game verification.

- **Build from Source** (patch-based, no `larp`/`VODKA` fork required; shares a single `phone_stream.rs` across both `larp-patch/` and `vodka-patch/`):
  ```powershell
  # Build patched LarpCity (larp.exe) and/or VODKA (vodka.exe)
  .\larp-patch\apply-and-build.ps1 -Test
  .\vodka-patch\apply-and-build.ps1 -Test
  cargo test --workspace
  cargo build --release --workspace
  .\target\release\Launcher.exe
  ```

---

## 简体中文

面向 **GTA VI (`larp` 与 `VODKA`)** 的统一 WebView2 游戏内手机系统、零黑框原生启动器（`Launcher.exe`）与 **Vice Phone App**（`.lpa`）应用生态。

同时安装两个后端时，启动器默认使用 VODKA，也会记住你手动选择的 LarpCity。两个后端分别保留存档和缓存，共用 Vice Phone、应用和按键处理逻辑。

- **三端统一 Leonida / GTA VI 视觉**：`Launcher.exe`、手机 OS（3×4 多页桌面、内置双 Tab 音乐与 `.lrc`/音频内嵌歌词及自适应响度均衡、3 Tab 系统设置）、独立桌面管理窗（`http://manager.larpphone.local/`）与 `larp` 原生单行胶囊 Overlay（歌词 + App 通知，6 锚点 + 像素偏移 + 缩放）。
- **游戏时钟**：游戏版本 1.0.2.1 下，手机桌面、音乐、设置和应用加载页同步游戏内时间。独立运行（`--always-open`）或无法读取游戏时钟时显示 Windows 本地时间。
- **中英双语 i18n（`zh-CN` / `en-US`）**：默认 `auto` 通过 `LPST (+48..64)` 实时同步 `larp` 游戏内 F10 菜单语言（离线自动回退 `settings.ini` 与 Windows 系统语言），亦可在启动器、管理窗与手机设置中手动切换；通过 `i18n_v1`（`Welcome.locale`、`type: "locale"`、`window.larpPhoneApp.locale` / `onLocale`、`LARP_PHONE_LOCALE`）向第三方 App 透传语言参数。
- **Web 优先 `.lpa` 运行时与双命名管道**：固定安全域名 `http://<app_id>.larpphone.local/`、嵌套 Windows Job Object 托管本地后端、三槽无锁三缓冲 `LPS1` 共享内存与双 Named Pipe（`\\.\pipe\LarpPhoneCtrl` NDJSON + `\\.\pipe\LarpPhoneFrame` `LPH1`/`LPF1`，零 WebSocket）。

### 程序与子命令

| 程序 / 调用方式 | 作用 |
|---|---|
| `Launcher.exe` | **原生 WebView2 零黑框启动器**：选择游戏目录（`game_scarlett_master.exe`）、Xbox Series S / X 预设、跳过开场与自动启动 Vice Phone 开关、3 秒倒计时自动启动（点击任意位置取消）、一键创建桌面图标、打开管理窗及中英双语切换。 |
| `larp-phone.exe [--config <path>] [--watch-pid <pid>] [--always-open]` | **手机 OS 宿主**：通过隐藏系统 WebView2 渲染桌面/音乐/设置/Toast，管理 `LPS1`/`LPHD` 共享内存，监听 `LPST`（滚轮、输入设备与游戏语言），负责手柄与 PC 键鼠路由及双 Named Pipe 服务。 |
| `larp-phone.exe manager [--config <path>]` | **内置桌面管理窗**：原生 WebView2 窗口（不拉起外部 Chrome/Edge），支持商店一键安装、拖拽排序、自定义应用安装位置（`apps_dir`）与音乐目录、Overlay 实时调节与 App 独立登录窗。 |
| `larp-phone.exe webapp-host ...` | **隔离 WebApp 宿主**：托管 `http://<app_id>.larpphone.local/` 与可选本地后端，自动注入冻结的 `window.larpPhoneApp` SDK 并通过 `LarpPhoneFrame` 推流。 |
| `larp-phone.exe app <install\|list\|remove\|profile>` | **CLI 工具**：命令行安装、列出、卸载 `.lpa` 或读写 Profile。 |

### 手柄与 PC 键鼠操作对齐

开启 Vice Phone 后仅接管下表按键，`LT`/`RT`、摇杆、`WASD`、`Space`、`Shift` 与鼠标视角始终留给 GTA VI。在主页按返回键收起手机，下次仍显示 Vice Phone。在应用或子页面按返回键只在当前界面生效。所有 App 统一长按 `R3` / `C` / 鼠标中键 ≥ 550 ms 强退回手机桌面；主机通过 `input_mode_v1` 与 `i18n_v1` 实时推送输入设备与语言变化。

| 操作 | 手柄 | PC 键鼠 | 是否透传给 App |
|---|---|---|---|
| 切换进入 / 退出 Vice Phone（自动记忆状态） | 短按 `R3` | 短按 `C` / 鼠标中键 (`MMB`) | 否（系统开关） |
| **强制退出任意 App 返回手机桌面** | **长按 `R3`（≥ 550 ms）** | **长按 `C` / 鼠标中键（≥ 550 ms）** | 否（系统 Home 键） |
| 上下左右导航 | 十字键 `D-Pad` | 方向键 `↑↓←→` + 鼠标滚轮（上下） | 是（`up`/`down`/`left`/`right`） |
| 确认 / 播放 / 暂停 | `A` | `Enter` / 鼠标左键 (`LMB`) | 是（`confirm`） |
| 返回 / 取消 | `B`（即时触发） | `Backspace` / 鼠标右键 (`RMB`) | 应用在前台时透传（`back`） |
| 功能键 1 / 功能键 2 | `X` / `Y` | `R` / `F` | 是（`fn1` / `fn2`） |
| 左 / 右肩键（切页 / GBA L & R） | `LB` / `RB` | `Q` / `E` / `Mouse4` / `Mouse5` | 是（`lb` / `rb`） |

### 快速上手
### Windows x64 下载

[官网](https://bramblex.github.io/vice-phone/) · [VODKA 发布说明](https://github.com/bramblex/vice-phone/releases/tag/vodka-v0.9.1-v1.0.0-alpha.4) · [应用商店 Alpha 2](https://github.com/bramblex/vice-phone-apps/releases/tag/v1.0.0-alpha.2)

- [VODKA v0.9.1 · Alpha 4 ZIP](https://github.com/bramblex/vice-phone/releases/download/vodka-v0.9.1-v1.0.0-alpha.4/vice-phone-bundle-vodka-v0.9.1-v1.0.0-alpha.4.zip) · [SHA-256](https://github.com/bramblex/vice-phone/releases/download/vodka-v0.9.1-v1.0.0-alpha.4/vice-phone-bundle-vodka-v0.9.1-v1.0.0-alpha.4.sha256.txt)
- [LarpCity v1.4-rc.3 · Alpha 3 ZIP](https://github.com/bramblex/vice-phone/releases/download/larp-v1.4-rc.3-v1.0.0-alpha.3/larp-phone-bundle-larp-v1.4-rc.3-v1.0.0-alpha.3.zip) · [SHA-256](https://github.com/bramblex/vice-phone/releases/download/larp-v1.4-rc.3-v1.0.0-alpha.3/larp-phone-bundle-larp-v1.4-rc.3-v1.0.0-alpha.3.sha256.txt)

Alpha 4 仅发布 VODKA。请将两个整合包解压到不同的空目录，升级前备份存档。双击 `Launcher.exe`，选择自备的游戏目录，建议先用 Series S。应用可在管理窗口安装。

本版调整了 GPU 命令合并和按键接管逻辑。躺床时手机未显示却接管按键的问题仍待游戏内复测。

- **源码编译**（基于 `larp-patch/` 与 `vodka-patch/`，共享同一份 `phone_stream.rs`，无需维护私有 fork）：
  ```powershell
  # 按需编译补丁版 LarpCity (larp.exe) 与/或 VODKA (vodka.exe)
  .\larp-patch\apply-and-build.ps1 -Test
  .\vodka-patch\apply-and-build.ps1 -Test
  cargo test --workspace
  cargo build --release --workspace
  .\target\release\Launcher.exe
  ```

---

## License

GPL-3.0-only (matching `larp` and the Vice Phone App ecosystem).
