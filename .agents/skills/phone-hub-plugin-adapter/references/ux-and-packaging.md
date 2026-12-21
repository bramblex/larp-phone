# 512×1024 UX Design, Lifecycle Hygiene & `.lpp` Packaging Checklist

---

## 1. `512×1024` Portrait 8-Key UX Rules

The in-game GTA VI smartphone renders plugins onto a `512×1024` (1:2 aspect ratio) screen viewed at arm's length inside a 3D viewport. Mouse cursor and touch gestures do **not** exist in-game.

### Input Mapping Conventions
| Logical Key | Gamepad / Keyboard | Expected Semantics |
|---|---|---|
| `up` / `down` | D-Pad / Arrows | Vertical list/feed navigation, or scroll/volume step |
| `left` / `right` | D-Pad / Arrows | Switch top tabs, seek video `-5s`/`+5s`, or horizontal carousel |
| `confirm` | `A` / `Enter` | Open focused item, play/pause media, toggle setting |
| `back` | Short `B` / `Backspace` | Close drawer -> return to parent view -> **on root view, send `exit`** |
| `fn1` | `X` / `X` | Primary quick action (Like, Drawer/Episodes, Toggle Mode, Start) |
| `fn2` | `Y` / `Y` | Secondary quick action (Favorite/Bookmark, Mute, Quick Menu) |

*(System keys `RB`/`E`, `LB`/`Q`, and `Hold B`/`Backspace` ≥ 550 ms — or `Hold RB`/`E` when `disable_hold_exit: true` — are owned by Phone Hub and never sent to plugins.)*

### Visual Legibility Rules
- **No tiny text**: Minimum body font size `16–18px`, headers `22–26px`, badges/hints `13–14px` bold.
- **Always show a clear focus indicator**: Focused tile/card/row must have a high-contrast border/glow (`>= 3px`) and auto-scroll smoothly into center view.
- **Persistent bottom key-hint bar** (height `~36–44px`): Show concise bindings for the current view (e.g., `↑↓ 选剧  ←→ 频道  A 播放  B 返回`) so players never guess controls.
- **Dark-first palette**: In-game phone screens bloom strongly on bright white backgrounds; prefer dark surfaces (`#0b0f19`–`#18181b`) with high-contrast text (`#f8fafc`).
- **Toast feedback**: Use Hub `toast` (or an internal centered pill) for non-visual actions (`已点赞`, `音量 60%`, `加载失败，按 A 重试`).

---

## 2. Lifecycle, Performance & Audio Hygiene

1. **Zero idle overhead**:
   - On `blur` / `suspend`: immediately publish `frame_seq = 0`, stop `PrintWindow` / offscreen capture / game ticks (or throttle Electron `setFrameRate(2)`).
   - Never run tight busy-wait loops; cap active UI capture to `24–30 FPS` (or `60 FPS` only for real-time emulators/games; `0 FPS` on-demand push for static readers).
2. **Audio focus discipline**:
   - Send `{"type": "audio_focus", "action": "acquire"}` only when audio/video actually starts playing (not merely when opening a silent browse screen!).
   - Send `{"type": "audio_focus", "action": "release"}` as soon as playback pauses, stops, leaves player view, or receives `blur`/`suspend` (unless `background_audio: true`).
3. **Graceful termination**:
   - On `lifecycle: "terminate"`, set `frame_seq = 0`, close child processes (e.g. `phone-shm-sink.exe`), flush saves, and exit with status `0`.
4. **Never block on missing Hub**:
   - If Phone Hub restarts while the plugin is running, reconnect to `LARP_PHONE_HUB_WS` every `~1.2s` and re-send `hello`.

---

## 3. `.lpp` Package Structure & Release Checklist

A `.lpp` file is a standard ZIP archive (uploaded via WebUI `<= 256 MiB` or installed via `phone-hub.exe plugin install <file.lpp>`):

```text
<plugin-id>.lpp
├── plugin.json          # Required at archive root (no hardcoded absolute paths)
├── icon.png             # 128x128 transparent PNG tile icon
├── LICENSE              # Upstream open-source license file (required)
└── <runtime payload>    # e.g. my-app.exe, or app/<App>.exe + app/phone-shm-sink.exe
```

### Mandatory Checks Before Release
- [ ] `plugin.json` parses cleanly; `id` matches `^[A-Za-z0-9_-]{1,64}$` and is not `music`.
- [ ] `entry.cmd`, `entry.cwd`, and `icon` use **relative paths** only; `entry.cmd` exists inside the archive.
- [ ] `icon.png` is `128×128` PNG with transparent/clean background.
- [ ] `LICENSE` is included and matches upstream open-source obligations (e.g. GPL-3.0 requires publishing modified source; PolyForm Noncommercial preserves non-commercial notice).
- [ ] **No user data bundled**: No `profiles/`, `EBWebView/`, `User Data/`, `cookies`, `.env`, or API secrets inside `.lpp`.
- [ ] Upgrade safety verified: All writable data (cookies, WebView2 cache, ROM saves, auth tokens) resolves via `LARP_PHONE_PROFILE_PATH` into `profiles/<active_profile>/`.
- [ ] `validate_lpp.py` passes with 0 errors.
- [ ] `mock_hub_verifier.py` passes handshake, `ping`/`pong`, `config_update`, live `512×1024` `LPS1` frame capture (`preview.png` visually inspected), `blur` idle (`frame_seq == 0`), and `terminate`.

### Optional `registry.json` Entry
Compute SHA-256 (`validate_lpp.py` prints it automatically) and add to `registry.json`:
```json
{
  "id": "my-app",
  "name": "我的应用",
  "subtitle": "简短副标题",
  "version": "0.1.0",
  "download_url": "https://github.com/<owner>/<repo>/releases/download/<tag>/my-app.lpp",
  "sha256": "<64-hex-sha256>"
}
```
