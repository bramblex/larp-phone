# larp-phone-hub

Extensible in-game smartphone framework & video streaming hub for **GTA VI (`larp`)** — featuring a 3×4 app home grid, a built-in background music player with adaptive loudness normalization and automatic Windows audio output hot-switching, exclusive 11-key gamepad/keyboard input routing, lock-free 3-slot triple-buffered Shared Memory (`LPS1`), Windows Job Object process-tree lifecycle management, a WebSocket plugin bus, self-contained `.lpp` plugin packaging, and a local browser configuration WebUI.

GTA6 (`larp`) 游戏内可插拔手机框架与推流中枢：一行 3 列原生主屏、内置后台本地音乐 APP（自适应响度均衡 + 50% 增益上限 + 自动跟随系统默认音频输出切换）、11 键独占输入门控、三槽无锁三缓冲共享内存推流（`LPS1`）、Windows Job Object 插件进程树生命周期管理、WebSocket 控制面与浏览器配置商店。

---

## Core Architecture

- **Microkernel Host (`phone-hub`)**:
  - Watches in-game phone Render Target telemetry (`Local\LarpPhoneStatus` / `LPST`).
  - Exclusively owns the game video output (`Local\LarpPhoneStreamFB` / `LPS1` lock-free 3-slot triple buffer) and input hijack lease (`FLAG_HIJACK_INPUT`).
  - Runs the only built-in app (**Music**, with `.lrc` lyrics, two-stage gated ReplayGain loudness normalization, 50% linear gain cap + perceptual volume curve, and automatic Windows default audio output device switching).
  - Hosts a local **WebSocket Plugin Bus** (`ws://127.0.0.1:19880/ws`) and a **Browser Config WebUI & Plugin Store** (`http://127.0.0.1:19880/`).
  - Supervises spawned plugins and `--login` windows inside a Windows **Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so zero orphan child processes remain when Phone Hub or GTA VI exits.
- **Plugins (e.g. `hongguo`, `hghub`, `gba-emu`, `x-phone`, `tiktok-phone`, custom apps)**:
  - Connect to Phone Hub over WebSocket, receive **10 standardized logical keys** + lifecycle + `config_update` events, and emit `exit` / `audio_focus` / `toast` / `notification`.
  - Push `512×1024` BGRA8/RGBA8 frames to their own `LPS1` Shared Memory mapping (`Local\LarpPhoneApp_<id>`, supporting 3-slot `FLAG_TRIPLE_BUFFER`, `FLAG_SEQLOCK`, and legacy single-buffer; `phone-shm-sink.exe` publishes triple-buffered frames automatically).
  - Keep all writable state self-contained inside `plugins/<id>/data/` (preserved atomically alongside `roms/` across `.lpp` upgrades).

See detailed design specs:
- [System Architecture](docs/architecture.md)
- [Plugin Protocol (`LPS1` / `LPST` / WebSocket)](docs/plugin-protocol.md)
- [Plugin Ecosystem, `.lpp` Packaging & WebApp Spec](docs/plugin-ecosystem.md)

---

## AI Skill: Adapt Open-Source Apps & Web Pages into Plugins

This repository ships a reusable agent skill at [`.agents/skills/phone-hub-plugin-adapter/SKILL.md`](.agents/skills/phone-hub-plugin-adapter/SKILL.md) to help contributors and AI coding agents (Antigravity, Codex, Claude Code, Cursor, etc.) convert existing open-source desktop apps (Electron / Tauri 2 / Rust / C++ / Python / emulators) or web pages/WebApps into compliant Phone Hub `.lpp` plugins.

Included helper scripts (Python 3 stdlib only, zero external dependencies):
- **Manifest & `.lpp` validator**:
  ```powershell
  python .agents/skills/phone-hub-plugin-adapter/scripts/validate_lpp.py path/to/plugin.lpp
  ```
- **Zero-GTA6 protocol & `LPS1` SHM verifier** (validates handshake, `ping`/`pong`, `config_update`, `512×1024` frame capture for both 3-slot triple-buffer and single-buffer + optional PNG screenshot, 10-key input, `blur` idle, and `terminate`):
  ```powershell
  python .agents/skills/phone-hub-plugin-adapter/scripts/mock_hub_verifier.py --manifest path/to/plugin.json --dump-png preview.png
  ```

---

## Controls (Gamepad & Keyboard 1:1 Aligned)

While inside Phone Hub or any plugin app, **only** the 11 phone keys below are exclusively hijacked from the game (pure XInput + Win32 keyboard). **Triggers (`LT`/`RT`), Analog Sticks, `WASD`, and Mouse pass through to GTA VI** so you can drive and steer normally.

| Action | Gamepad | Keyboard | Delivered to Plugin? |
|---|---|---|---|
| Toggle Phone Hub On / Off (remembered across phone re-opens) | `R3` (Right Stick Click) | `H` | No (Hub system toggle, 0-frame leak) |
| **Force-exit any plugin back to Hub Home** | **Hold `B` (normal) / Hold `R3` (game mode, ≥ 550 ms)** | **Hold `Backspace` / Hold `H` (≥ 550 ms)** | No (Hub OS Home key) |
| Navigate Up / Down / Left / Right | `D-Pad` | `Arrow Keys` | Yes (`up` / `down` / `left` / `right`) |
| Confirm / Play / Pause | `A` | `Enter` | Yes (`confirm`) |
| Back / Plugin-decided Exit | Short press `B` (instant in game mode) | Short press `Backspace` | Yes (`back`) |
| Function 1 / Function 2 | `X` / `Y` | `X` / `Y` | Yes (`fn1` / `fn2`) |
| Left / Right Shoulder (e.g. GBA L / R) | `LB` / `RB` | `Q` / `E` | Yes (`lb` / `rb`) |

---

## Quick Start

### Option A: Download Portable Bundle (Recommended)
Download `larp-phone-bundle-*.zip` from [Releases](https://github.com/bramblex/larp-phone-hub/releases) — includes patched `larp.exe`, `phone-hub.exe`, `phone-shm-sink.exe`, and all upstream runtime DLLs.

### Option B: Build from Source (Patch-based, no `larp` fork required)
This repository ships self-contained upstream patches under [`larp-patch/`](larp-patch/) (`phone_stream.rs`, minimal 4-file `hooks.patch`, and pinned `upstream.json`):

```powershell
# 1. Fetch vanilla upstream larp (pinned release/commit in larp-patch/upstream.json), apply patches & build larp.exe
.\larp-patch\apply-and-build.ps1 -Test

# Or target a specific upstream larp release tag (e.g. v1.4.0):
.\larp-patch\apply-and-build.ps1 -Fetch -Ref v1.4.0 -Test

# 2. Build & run Phone Hub
cargo build --release --bins
.\target\release\phone-hub.exe --config ..\phone-hub.json
```

### 3. Configure in Browser
Open `http://127.0.0.1:19880/` in any browser to configure:
- Music folder, playback mode (`shuffle` / `list` / `single`), volume (50% linear cap with adaptive loudness normalization)
- One-click Plugin Store (`registry.json`), drag-and-drop `.lpp` install, per-plugin Profile settings, and external `--login` window
- Live hub state, connected plugins, and quick music controls

---

## License

GPL-3.0-only (matching `larp` / plugin ecosystem).
