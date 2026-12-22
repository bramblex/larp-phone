# Phone Hub Architecture

## 1. Design Goals

1. **Phone Hub as Independent Microkernel**:
   - Single standalone Rust binary (`phone-hub.exe`, plus optional `phone-shm-sink.exe` helper for Electron/Node plugins), zero Python/Electron runtime dependency.
   - Provides the native 3×4 phone home screen (`512×1024`), lock-free triple-buffered frame compositor/streamer, exclusive 11-key input router, Windows Job Object plugin supervisor, `.lpp` package manager, and local HTTP config WebUI.
   - Contains **only one built-in app**: **Music** (local audio playback + `.lrc` lyrics + two-stage gated ReplayGain loudness normalization + 50% linear gain cap + automatic Windows default audio output device switching; runs continuously in background even after putting away the in-game phone).
2. **Patch-Based Upstream `larp` Integration (No Fork Required)**:
   - `larp` integration lives in `larp-patch/` (`phone_stream.rs` + minimal 4-file `hooks.patch` + pinned `upstream.json`) applied cleanly onto official `larp` release tags: D3D12 phone Render Target detection (`LPST`), `LPS1` lock-free triple-buffer SHM receiver with 8-slot D3D12 upload ring, and `gameinput` 11-key exclusive gate.
   - Third-party apps (`HGhub`, `hongguo`, `gba-emu`, `x-phone`, `tiktok-phone`, etc.) are pure plugins communicating over **WebSocket (control plane)** + **per-app `LPS1` SHM (data plane)**.
3. **Deterministic Exclusive Input & Fail-Safe Recovery**:
   - Zero 1-frame leak on toggling Hub (`R3` / `H`), with sticky `prefer_hub_on_open` persistence in `phone-hub.json`.
   - Zero release leak on exiting Hub (`220 ms` exit grace lease).
   - Unconditional OS escape hatch (`Hold B / Backspace` ≥ 550 ms for normal apps; `Hold R3 / H` ≥ 550 ms for `disable_hold_exit: true` game/emulator apps), plugin crash watchdog, and Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) cleanup on shutdown.

---

## 2. Component Topology

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ GTA VI + official larp Release + larp-patch/                            │
│  ├── larp-gpu::phone_stream                                             │
│  │     ├── Writes `Local\LarpPhoneStatus` (LPST) on matched 512x1024 RT │
│  │     ├── Reads  `Local\LarpPhoneStreamFB` (LPS1 3-slot triple buffer) │
│  │     │   -> 8-slot D3D12 upload ring -> CopyTextureRegion             │
│  │     └── Updates larp_core atomic leases:                             │
│  │           • phone_rt_active (350 ms lease)                           │
│  │           • phone_hub_ready (FLAG_HUB_READY in LPS1 header)          │
│  │           • phone_input_hijacked (FLAG_HIJACK_INPUT, 350 ms lease)   │
│  └── larp-hle::gameinput                                                │
│        ├── Pre-swallows toggle key (`R3` / `H`) on 0th frame when       │
│        │   `phone_rt_active && phone_hub_ready && !hijacked`            │
│        └── Masks ONLY 11 phone keys (Pad + Keyboard) while hijacked;    │
│            LT/RT, Sticks, WASD, Mouse always pass through               │
└───────────────────────────────▲───────────────────────┬─────────────────┘
                                │ LPS1 (3-slot BGRA8)   │ LPST (64 B)
┌───────────────────────────────┴───────────────────────▼─────────────────┐
│ phone-hub.exe (Standalone Rust Host)                                    │
│  ├── State Machine: CLOSED -> NATIVE <-> HUB_HOME <-> APP_ACTIVE        │
│  │     └── Sticky `prefer_hub_on_open` saved in `phone-hub.json`        │
│  ├── Input Collector: Pure XInput + Win32 GetAsyncKeyState (11 keys)    │
│  │     └── Hold-B / Hold-R3 (550 ms) OS force-exit detector             │
│  ├── Built-in Music Engine: rodio/symphonia + LRC + Audio Focus         │
│  │     ├── Two-stage gated ReplayGain cache (`music-loudness.json`)     │
│  │     ├── 50% linear gain cap + perceptual curve ((vol/100)^1.5 * 0.5) │
│  │     └── Automatic Windows default audio output device hot-switching  │
│  ├── 512x1024 Renderer & Compositor (tiny-skia + ab_glyph)              │
│  │     ├── 3x4 Home Grid / Built-in Music / Loading / System Toast      │
│  │     └── Composites active plugin SHM (triple-buffer or seqlock)      │
│  ├── WebSocket Plugin Bus (`ws://127.0.0.1:19880/ws`, `conn_id` scoped) │
│  ├── Local Config WebUI & `.lpp` Store (`http://127.0.0.1:19880/`)      │
│  └── Plugin Supervisor: `plugins/<id>/data` env + Windows Job Object    │
└───────────────────────────────▲───────────────────────┬─────────────────┘
                                │ WS JSON + App SHM     │ WS JSON (input/lifecycle/config)
┌───────────────────────────────┴───────────────────────▼─────────────────┐
│ Plugin Processes (hongguo / hghub / gba-emu / x-phone / tiktok / ...)   │
│  ├── Connects to `ws://127.0.0.1:19880/ws` and sends `hello`            │
│  ├── Handles 10 logical keys (`up/down/left/right/confirm/back/         │
│  │   fn1/fn2/lb/rb`) + optional `release` phase                         │
│  ├── Emits `exit`, `audio_focus`, `toast`, `notification`               │
│  └── Writes 512x1024 BGRA8/RGBA8 frames to `Local\LarpPhoneApp_<id>`    │
└─────────────────────────────────────────────────────────────────────────┘
```

---

## 3. State Machine & Transitions

| State | `LarpPhoneStreamFB` Output | `FLAG_HIJACK_INPUT` | `FLAG_HUB_READY` | Active Input Target |
|---|---|---|---|---|
| `CLOSED` | `frame_seq = 0` | `0` | `1` | None (game normal; built-in music keeps playing) |
| `NATIVE` | `frame_seq = 0` | `0` | `1` | Hub watches only `R3` / `H` rising edge |
| `HUB_HOME` | Rendered 3×4 Hub Desktop / Built-in Music | `1` | `1` | Hub UI or Built-in Music |
| `APP_ACTIVE` | Active plugin SHM (or Hub loading screen + toast) | `1` | `1` | Foreground Plugin (10 logical keys) |
| `EXIT_GRACE` (220 ms transient) | `frame_seq = 0` | `1` | `1` | Blocked to prevent key-release leak into native phone |

### Transitions
1. `CLOSED -> NATIVE` or `CLOSED -> HUB_HOME`: `LPST.rt_hit_seq` increments.
   - If `prefer_hub_on_open == true`, Hub transitions straight to `HUB_HOME` with `FLAG_HIJACK_INPUT = 1`; otherwise enters `NATIVE`.
2. `ANY -> CLOSED`: `LPST.rt_hit_seq` stops advancing for `>= 800 ms` (`PHONE_CLOSE_TIMEOUT`, absorbs transient frame hitches without spurious phone-close flickers).
   - Hub immediately sets `frame_seq = 0`, `FLAG_HIJACK_INPUT = 0`.
   - If an app was active, Hub sends `lifecycle: { state: "suspend" }` so the plugin pauses playback and stops screen capture.
   - Built-in Music is **not** paused; `prefer_hub_on_open` is preserved.
3. `NATIVE -> HUB_HOME`: Rising edge of `R3` (Right Stick Click) or `H` (when game window focused).
   - `larp-hle` immediately consumes that 0th frame `R3`/`H` and grants a `260 ms` handoff lease.
   - Hub sets `prefer_hub_on_open = true` (persisted to `phone-hub.json`) and starts publishing frames with `FLAG_HIJACK_INPUT = 1`.
4. `HUB_HOME -> APP_ACTIVE`: User presses `confirm` (`A` / `Enter`) on a plugin tile.
   - If plugin is not yet connected and `launch_cmd` is configured, Hub spawns the plugin process (assigned into the Hub Windows Job Object) and displays a loading screen.
   - Once connected (or immediately if already running), Hub sends `lifecycle: { state: "focus" }` and routes frames from `Local\LarpPhoneApp_<id>`.
5. `APP_ACTIVE -> HUB_HOME`:
   - **Normal exit**: Plugin sends `{ type: "exit" }` over WebSocket.
   - **OS Force-exit**:
     - `disable_hold_exit: false`: Hold `B` or `Backspace` for `>= 550 ms`.
     - `disable_hold_exit: true`: Hold `R3` or `H` for `>= 550 ms`.
     - Hub sends `lifecycle: { state: "blur" }` (keeping the plugin process resident for instant re-entry) and displays toast `"已强制返回主界面"`.
   - **Crash Watchdog**: Plugin WebSocket disconnects unexpectedly (matching live `conn_id`) or child process exits -> Hub auto-returns to `HUB_HOME` with a toast.
   - On returning to `HUB_HOME`, if the plugin held `audio_focus` (and does not declare `background_audio`), Hub automatically releases it and resumes background Music if it was paused for that plugin.
6. `HUB_HOME / APP_ACTIVE -> NATIVE`:
   - Press `R3` / `H` (short press when `disable_hold_exit: true`): sets `prefer_hub_on_open = false` (persisted), suspends active plugin if any, enters `EXIT_GRACE` (`220 ms`), then clears `FLAG_HIJACK_INPUT = 0`.
   - Short-press `B` / `Backspace` on `HUB_HOME` root: returns to `NATIVE` / dismisses phone **without** clearing `prefer_hub_on_open`, so the next phone open still opens Phone Hub directly.

---

## 4. Exclusive Input Policy (`larp-hle`)

When `larp_core::phone_input_hijacked()` is `true`:
- **Gamepad (`PadState`, pure XInput)**:
  - Cleared bits (11 buttons): `A | B | X | Y | UP | DOWN | LEFT | RIGHT | LEFT_SHOULDER | RIGHT_SHOULDER | RIGHT_THUMB`.
  - Preserved untouched: `left_trigger`, `right_trigger`, `left_x`, `left_y`, `right_x`, `right_y`, `MENU`, `VIEW`, `LEFT_THUMB`.
- **Keyboard (`KeyState` & `fallback` / `mnk_pad`)**:
  - Filtered virtual keys (11 keys, 1:1 aligned with gamepad):
    `VK_UP (0x26)`, `VK_DOWN (0x28)`, `VK_LEFT (0x25)`, `VK_RIGHT (0x27)`,
    `VK_RETURN (0x0D)`, `VK_BACK (0x08)`, `0x58 ('X')`, `0x59 ('Y')`, `0x51 ('Q')`, `0x45 ('E')`, `0x48 ('H')`.
  - Preserved untouched: `W/A/S/D`, `Z/C`, `I/J/K/L`, mouse buttons/movement, `Esc`, `Tab`, `F9`, `F10`.

### Short-Press vs Hold Detection
- **Normal apps (`disable_hold_exit: false`)**:
  - Pressing `B` / `Backspace` starts a `550 ms` timer. Released `< 550 ms` -> dispatches `back`; held `>= 550 ms` -> force-exits to `HUB_HOME`.
  - Pressing `R3` / `H` immediately exits Hub (`prefer_hub_on_open = false`).
- **Action games / emulators (`disable_hold_exit: true`)**:
  - All 10 logical keys (`up`, `down`, `left`, `right`, `confirm`, `back`, `fn1`, `fn2`, `lb`, `rb`) fire immediately on press and release with zero hold latency.
  - Pressing `R3` / `H` starts a `550 ms` timer: released `< 550 ms` -> exits Hub; held `>= 550 ms` -> force-exits plugin to `HUB_HOME`.

---

## 5. Audio Focus Arbitration & Music Engine

Built-in Music is the default background audio source:
- While browsing `HUB_HOME` or playing GTA VI (`CLOSED` / `NATIVE`), Music continues playing.
- Output volume uses a perceptual curve `(vol / 100)^1.5 * 0.50` (50% linear cap) combined with two-stage gated ReplayGain loudness normalization (cached in `music-loudness.json`) and a soft limiter.
- Background audio monitoring detects Windows default audio output device changes (e.g. speaker <-> headset) and seamlessly rebuilds the output stream and seeks back to the current playback position.
- When a plugin begins playing audio/video, it sends `{ type: "audio_focus", action: "acquire" }`, pausing built-in Music (`music_paused_by_app = Some(app_id)`). When released or on exit/suspend/crash, Music resumes automatically.

---

## 6. Module Layout (`src/larp-phone-hub/`)

```text
larp-phone-hub/
├── Cargo.toml
├── README.md
├── .agents/skills/phone-hub-plugin-adapter/   # AI skill + validate_lpp.py + mock_hub_verifier.py
├── docs/
│   ├── architecture.md
│   ├── plugin-protocol.md
│   └── plugin-ecosystem.md
├── examples/
│   └── demo_plugin.py
├── larp-patch/                                # Standalone patch kit for official larp releases
│   ├── upstream.json
│   ├── phone_stream.rs
│   ├── hooks.patch
│   ├── apply-and-build.ps1
│   └── export-patch.ps1
└── src/
    ├── main.rs          # CLI args, single-instance lock, plugin CLI subcommands, runtime bootstrap
    ├── bin/
    │   └── phone_shm_sink.rs  # Stdin -> lock-free 3-slot triple-buffer LPS1 SHM helper
    ├── config.rs        # phone-hub.json load/save, manifest & profile schemas
    ├── plugins.rs       # .lpp ZIP install/upgrade (data/ & roms/ preservation), registry fetch, SHA-256
    ├── protocol.rs      # LPS1 / LPST binary codecs + WebSocket JSON types (10 logical keys)
    ├── shm.rs           # Lock-free 3-slot triple-buffer ShmWriter + PluginShmReader (triple/seqlock)
    ├── input.rs         # Pure XInput + Win32 keyboard polling + Hold-B/Hold-R3 state machine
    ├── music.rs         # Built-in music engine (rodio/symphonia, LRC, ReplayGain, auto output switch)
    ├── render.rs        # 512x1024 software renderer (3x4 Home / Music / Loading / Toast)
    ├── server.rs        # Axum HTTP Config WebUI + WebSocket Plugin Bus (`conn_id` scoped)
    ├── hub.rs           # Central state machine, plugin lifecycle, Job Object supervisor & watchdog
    └── webui.html       # Embedded single-file browser config & plugin store page
```

---

## 7. Dynamic Plugin Loading, Self-Contained Data & `.lpp` Packaging

### 7.1 Runtime Directory Layout

```text
Phone-Hub/
├── phone-hub.json                # Global hub settings (server, music, active_profile, prefer_hub_on_open, registry_url)
├── music-loudness.json           # Adaptive ReplayGain loudness cache
├── plugins/                      # Installed plugin packages
│   ├── gba-emu/
│   │   ├── plugin.json           # Static Manifest (metadata, entry, capabilities, settings_schema)
│   │   ├── icon.png
│   │   ├── gba-phone-plugin.exe
│   │   ├── data/                 # Self-contained writable plugin state (preserved across .lpp upgrades)
│   │   └── roms/                 # Optional user ROM dir or junction (preserved across .lpp upgrades)
│   └── x-phone/
│       ├── plugin.json
│       ├── x-phone.exe
│       └── data/webview2/        # Isolated WebView2 cookies/cache shared by --login & --gta6-phone
└── profiles/                     # Writable WebUI profile overrides
    └── default/                  # Active profile set (switchable)
        ├── gba-emu.json
        └── x-phone.json
```

### 7.2 Dynamic Discovery, Self-Contained Isolation & Job Object Lifecycle

1. **Drop-in Directory Discovery (`plugins/*/plugin.json`)**:
   - Hub polls a lightweight directory fingerprint without holding Windows directory handles, hot-reloading Home tiles and WebUI immediately without restarting `phone-hub` or GTA VI.
   - **Lazy Spawn**: Discovered plugins render immediately on the 3×4 Home grid without spawning child processes until entered, unless `capabilities.autostart = true`.
2. **Ephemeral WebSocket Attach (Zero-Registration Mode)**:
   - Any external or dev-mode process can connect directly to `ws://127.0.0.1:19880/ws` and send `hello` with metadata to mount a temporary live tile.
3. **Self-Contained Data & Safe Upgrades**:
   - Hub injects `LARP_PHONE_PLUGIN_DIR`, `LARP_PHONE_DATA_DIR` (`plugins/<id>/data`), `WEBVIEW2_USER_DATA_FOLDER` (`plugins/<id>/data/webview2`), and `LARP_PHONE_PROFILE_PATH`.
   - Installing/upgrading a `.lpp` atomically replaces `plugins/<id>/` while migrating existing `data/` and `roms/` (including symlinks/junctions) intact and preserving `profiles/`.
4. **Windows Job Object Cleanup**:
   - Every spawned plugin and external `--login` window is assigned to a single Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
   - On Phone Hub exit, Hub sends `lifecycle: "terminate"` to all live plugins, waits up to `800 ms` for graceful flush/exit, then terminates the Job Object so zero Electron/WebView2/helper child processes linger.
