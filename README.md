# larp-phone-hub

Extensible in-game smartphone framework & video streaming hub for **GTA VI (`larp`)** — featuring a built-in background music player, exclusive gamepad/keyboard input routing, a WebSocket + Shared Memory (`LPS1`) plugin protocol, and a local browser configuration UI.

GTA6 (`larp`) 游戏内可插拔手机框架与推流中枢：内置支持后台播放的本地音乐 APP，独占接管手机操作按键，并通过标准化的 **WebSocket 控制面 + 独立共享内存视频流** 协议接入任意第三方插件应用。

---

## Core Architecture

- **Microkernel Host (`phone-hub`)**:
  - Watches in-game phone Render Target telemetry (`Local\LarpPhoneStatus` / `LPST`).
  - Exclusively owns the game video output (`Local\LarpPhoneStreamFB` / `LPS1`) and input hijack lease (`FLAG_HIJACK_INPUT`).
  - Runs the only built-in app (**Music**, with background playback & `.lrc` lyrics).
  - Hosts a local **WebSocket Plugin Bus** (`ws://127.0.0.1:19880/ws`) and a **Browser Config WebUI** (`http://127.0.0.1:19880/`).
- **Plugins (e.g. `hongguo-open-player`, `HGhub`, custom apps)**:
  - Connect to Phone Hub over WebSocket, receive 8 standardized logical keys + lifecycle events, and emit `exit` / `audio_focus` / `toast`.
  - Push `512×1024` BGRA8/RGBA8 frames to their own `LPS1` Shared Memory mapping (`Local\LarpPhoneApp_<id>`).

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
- **Zero-GTA6 protocol & `LPS1` SHM verifier** (validates handshake, `ping`/`pong`, `config_update`, `512×1024` frame capture + optional PNG screenshot, 8-key input, `blur` idle, and `terminate`):
  ```powershell
  python .agents/skills/phone-hub-plugin-adapter/scripts/mock_hub_verifier.py --manifest path/to/plugin.json --dump-png preview.png
  ```

---

## Controls (Gamepad & Keyboard 1:1 Aligned)

While inside Phone Hub or any plugin app, **only** the 11 phone keys below are exclusively hijacked from the game. **Triggers (`LT`/`RT`), Analog Sticks, `WASD`, and Mouse pass through to GTA VI** so you can drive and steer normally.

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
- Music folder, playback mode (`shuffle` / `list` / `single`), volume
- Installed plugins (ID, display name, subtitle, icon, launch command, SHM name, enabled toggle)
- Live hub state, connected plugins, and quick music controls

---

## License

GPL-3.0-only (matching `larp` / plugin ecosystem).
