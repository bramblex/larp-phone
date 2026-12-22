# 512×1024 UX Design, Lifecycle Hygiene & `.lpa` Packaging Checklist

---

## 1. `512×1024` Portrait 10-Key UX Rules

| Logical Key | Gamepad / Keyboard | Expected Semantics |
|---|---|---|
| `up` / `down` | D-Pad / Arrows | Vertical list/feed navigation or scroll |
| `left` / `right` | D-Pad / Arrows | Tabs, seek `-5s`/`+5s`, or volume step |
| `confirm` | `A` / `Enter` | Open focused item, play/pause, toggle |
| `back` | Short `B` / `Backspace` (instant in game mode) | Close drawer -> parent view -> **root view calls `exit()`** |
| `fn1` | `X` / `X` | Primary quick action (Like, Danmaku toggle, Start) |
| `fn2` | `Y` / `Y` | Secondary quick action (Bookmark, Layout, Select) |
| `lb` | `LB` / `Q` | Prev tab/page / rewind / GBA `L` |
| `rb` | `RB` / `E` | Next tab/page / forward / GBA `R` |

*(System keys owned by LarpPhone: `R3`/`H` toggles LarpPhone on/off with sticky persistence; `Hold B/Backspace` ≥ 550 ms force-exits normal apps; `Hold R3/H` ≥ 550 ms force-exits `disable_hold_exit: true` game apps.)*

### Visual Legibility
- Minimum body text `16–18px`, headers `22–26px`, hints `13–14px` bold.
- Clear focus ring (`>= 3px` border/glow) with smooth `scrollIntoView({ block: 'center' })`.
- Dark-first palette (`#0b1120`–`#16233d`) to avoid in-game bloom washout.
- Persistent bottom key-hint bar (`~38–42px`) showing active bindings.

---

## 2. Lifecycle, Performance & Cleanup Hygiene

1. **Zero idle overhead**:
   - WebApps (`runtime: "webapp"`): `larp-phone.exe webapp-host` automatically stops capture (`frame_seq = 0`) and mutes/pauses media on `blur`/`suspend`.
   - Native apps (`runtime: "native"`): immediately publish `frame_seq = 0` and pause capture/render loops on `blur`/`suspend`.
2. **Audio focus**:
   - WebApps with `auto_audio_focus: true` handle `<video>/<audio>` automatically; custom audio engines call `window.larpPhoneApp.audioFocus('acquire' | 'release')`.
3. **Graceful termination & Job Object**:
   - LarpPhone binds every spawned app (and `webapp-host` binds its local backend in a nested Job Object) with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Flush state within **`800 ms`** on `lifecycle: "terminate"`.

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
- [ ] `app.json` parses cleanly; `id` matches `^[A-Za-z0-9_-]{1,64}$` and is not `music`, `os`, or `manager`.
- [ ] Default `webapp` apps include a valid `webapp` block (`url` or `static_dir` or `backend`); native apps explicitly set `"runtime": "native"` and relative `entry.cmd`.
- [ ] `icon.png` is square PNG (`128×128`–`512×512`) and `LICENSE` is present.
- [ ] **No user data bundled**: No top-level `data/`, `profiles/`, `EBWebView/`, `User Data/`, `cookies`, `.env`, `.sav`, `.gba`, or logs inside `.lpa`.
- [ ] `validate_lpa.py` passes with 0 errors.
- [ ] `mock_phone_verifier.py` passes handshake, `ping`/`pong`, `config_update`, live `512×1024` `LPS1` frame capture (`preview.png` visually verified), 10-key input, `blur` idle (`frame_seq == 0`), and clean `terminate`.
