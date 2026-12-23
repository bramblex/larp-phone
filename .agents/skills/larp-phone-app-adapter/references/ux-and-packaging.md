# 512×1024 UX Design, Lifecycle Hygiene & `.lpa` Packaging Checklist

---

## 1. `512×1024` Portrait 10-Key UX Rules (Dual Gamepad + PC KBM/Mouse)

Vice Phone normalizes **both Gamepad and PC Keyboard/Mouse** into the exact same 10 logical keys. Apps MUST support both input devices seamlessly — including dynamic button-prompt switching via `inputMode` / `onInputMode`:

| Logical Key | Gamepad | PC Keyboard & Mouse | Expected Semantics |
|---|---|---|---|
| `up` / `down` | D-Pad `↑` / `↓` | `↑` / `↓` or **Mouse Wheel Up / Down** | Vertical list/feed navigation or scroll |
| `left` / `right` | D-Pad `←` / `→` | `←` / `→` | Tabs, seek `-5s`/`+5s`, or volume step |
| `confirm` | `A` | `Enter` or **Left Mouse (`LMB`)** | Open focused item, play/pause, toggle |
| `back` | `B` *(never hijacked)* | `Backspace` or **Right Mouse (`RMB`)** | Close drawer -> parent view -> **root view calls `exit()`** |
| `fn1` | `X` | `R` | Primary quick action (Like, Danmaku toggle, Start) |
| `fn2` | `Y` | `F` | Secondary quick action (Bookmark, Layout, Select) |
| `lb` | `LB` | `Q` or **Mouse4 (`XButton1`)** | Prev tab/page / rewind / GBA `L` |
| `rb` | `RB` | `E` or **Mouse5 (`XButton2`)** | Next tab/page / forward / GBA `R` |

*(System keys owned by Vice Phone and never forwarded: short press **`R3` / `C` / Middle Mouse (`MMB`)** toggles Vice Phone on/off with sticky persistence; **Hold `R3` / `C` / `MMB`** ≥ 550 ms inside any App force-exits back to Vice Phone home desktop. `B / Backspace / RMB` is never hijacked so apps can use short/long `back` freely. `WASD`, `Space`, `Shift`, and mouse look remain with GTA VI.)*

### Dual-Device Hint Bar & Mouse Ergonomics
- **Dynamic button prompts (REQUIRED for any UI displaying key hints)**:
  - **WebApps**: read `window.larpPhoneApp.inputMode` (`"gamepad" | "kbm"`) & `window.larpPhoneApp.keyHints`, and subscribe with `window.larpPhoneApp.onInputMode((mode, keyHints) => ...)` to swap footer hints and toast text live.
  - **Native Apps**: read `welcome.input_mode` on connect and handle `{"type":"input_mode","mode":"gamepad"|"kbm"}` events to redraw key-hint HUD labels.
- **One-hand Mouse Wheel friendliness**: vertical feeds, lists, drawers, and episodes should respond smoothly to rapid `up`/`down` presses (mouse wheel ticks send `phase: "press"` with no `release`), and avoid requiring simultaneous multi-key chords for essential actions unless an alternate single-key path exists.

### Visual Legibility
- Minimum body text `16–18px`, headers `22–26px`, hints `13–14px` bold.
- Clear focus ring (`>= 3px` border/glow) with smooth `scrollIntoView({ block: 'center' })`.
- Dark-first palette (`#0b1120`–`#16233d`) to avoid in-game bloom washout.
- Persistent bottom key-hint bar (`~38–42px`) dynamically showing active Gamepad or PC KBM bindings.

---

## 2. Lifecycle, Performance & Cleanup Hygiene

1. **Zero idle overhead**:
   - WebApps (`runtime: "webapp"`): `larp-phone.exe webapp-host` automatically stops capture (`frame_seq = 0`) and mutes/pauses media on `blur`/`suspend`.
   - Native apps (`runtime: "native"`): immediately publish `frame_seq = 0` and pause capture/render loops on `blur`/`suspend`.
2. **Audio focus**:
   - WebApps with `auto_audio_focus: true` handle `<video>/<audio>` automatically; custom audio engines call `window.larpPhoneApp.audioFocus('acquire' | 'release')`.
3. **Graceful termination & Job Object**:
   - Vice Phone binds every spawned app (and `webapp-host` binds its local backend in a nested Job Object) with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Flush state within **`800 ms`** on `lifecycle: "terminate"`.

---

## 3. `.lpa` Package Structure & Release Checklist

A `.lpa` file is a standard ZIP archive (`<= 256 MiB`) unpacked into `apps/<id>/`:

```text
<app-id>.lpa
├── app.json             # Required at archive root (default runtime = "webapp")
├── icon.png             # 128x128 transparent PNG icon
├── LICENSE              # Open-source license file (required)
└── ...                  # scripts/, styles/, www/, or backend script/binary (or native .exe)
```

### Mandatory Checks Before Release
- [ ] `app.json` parses cleanly; `id` matches `^[A-Za-z0-9_-]{1,64}$` and is not `music`, `settings`, `os`, or `manager`.
- [ ] Default `webapp` apps include a valid `webapp` block (`url` or `static_dir` or `backend`); native apps explicitly set `"runtime": "native"` and relative `entry.cmd`.
- [ ] `icon.png` is square PNG (`128×128`–`1024×1024`) and `LICENSE` is present.
- [ ] **Dual Gamepad + PC KBM hints**: if the UI renders button hints, it listens to `onInputMode` / `input_mode` and never hardcodes Gamepad-only (`A/B/X/Y/R3`) or outdated `Hold B` labels.
- [ ] **No user data bundled**: No top-level `data/`, `profiles/`, `EBWebView/`, `User Data/`, `cookies`, `.env`, `.sav`, `.gba`, or logs inside `.lpa`.
- [ ] `validate_lpa.py` passes with 0 errors.
- [ ] `mock_phone_verifier.py` passes handshake, `ping`/`pong`, `config_update`, `input_mode`, live `512×1024` `LPH1`/`LPF1` frame capture (`preview.png` visually verified), 10-key input, `blur` idle (0 frames), and clean `terminate`.
