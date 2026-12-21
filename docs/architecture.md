# Phone Hub Architecture

## 1. Design Goals

1. **Phone Hub as Independent Microkernel**:
   - Single standalone Rust binary (`phone-hub.exe`), zero Python/Electron runtime dependency.
   - Provides the native phone home screen (`512×1024`), frame compositor/streamer, exclusive input router, plugin process supervisor, and local HTTP config WebUI.
   - Contains **only one built-in app**: **Music** (local audio playback + `.lrc` lyrics, runs continuously in background even after putting away the in-game phone).
2. **Strict Separation of Concerns**:
   - `larp` (`feat/phone-hub` branch) stays minimal: D3D12 phone Render Target detection (`LPST`), `LPS1` SHM frame receiver/blitter, and `gameinput` exclusive key/button gate.
   - Third-party apps (`HGhub`, `hongguo-open-player`, etc.) are pure plugins communicating over **WebSocket (control plane)** + **per-app `LPS1` SHM (data plane)**.
3. **Deterministic Exclusive Input & Fail-Safe Recovery**:
   - Zero 1-frame leak on entering Hub (`RB` / `E`).
   - Zero release leak on exiting Hub (`220 ms` exit grace lease).
   - Unconditional OS escape hatch (`Hold B` / `Hold Backspace` ≥ 550 ms) and plugin crash/timeout watchdog.

---

## 2. Component Topology

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ GTA VI + larp (feat/phone-hub)                                          │
│  ├── larp-gpu::phone_stream                                             │
│  │     ├── Writes `Local\LarpPhoneStatus` (LPST) on matched 512x1024 RT │
│  │     ├── Reads  `Local\LarpPhoneStreamFB` (LPS1) -> D3D12 CopyTexture │
│  │     └── Updates larp_core atomic leases:                             │
│  │           • phone_rt_active (350 ms lease)                           │
│  │           • phone_hub_ready (FLAG_HUB_READY in LPS1 header)          │
│  │           • phone_input_hijacked (FLAG_HIJACK_INPUT, 350 ms lease)   │
│  └── larp-hle::gameinput                                                │
│        ├── Pre-swallows enter key (`RB` / `E`) on 0th frame when        │
│        │   `phone_rt_active && phone_hub_ready && !hijacked`            │
│        └── Masks ONLY 10 phone keys (Pad + Keyboard) while hijacked;    │
│            LT/RT, Sticks, WASD, Mouse always pass through               │
└───────────────────────────────▲───────────────────────┬─────────────────┘
                                │ LPS1 (512x1024 BGRA8) │ LPST (64 B)
┌───────────────────────────────┴───────────────────────▼─────────────────┐
│ phone-hub.exe (Standalone Rust Host)                                    │
│  ├── State Machine: CLOSED -> NATIVE -> HUB_HOME <-> APP_ACTIVE         │
│  ├── Input Collector: XInput + WinMM/DInput + GetAsyncKeyState (10 keys)│
│  │     └── Hold-B / Hold-Backspace detector (550 ms)                    │
│  ├── Built-in Music Engine: rodio/symphonia + LRC parser + Audio Focus  │
│  ├── 512x1024 Renderer & Compositor (tiny-skia + fontdue/ab_glyph)      │
│  │     ├── Renders Hub Home / Built-in Music / Loading / System Toast   │
│  │     └── Composites active plugin SHM (`Local\LarpPhoneApp_<id>`)     │
│  ├── WebSocket Plugin Bus (`ws://127.0.0.1:19880/ws`)                   │
│  ├── Local Config WebUI (`http://127.0.0.1:19880/`)                     │
│  └── Plugin Supervisor: launch_cmd spawning, health & stream watchdog   │
└───────────────────────────────▲───────────────────────┬─────────────────┘
                                │ WS JSON + App SHM     │ WS JSON (input/lifecycle)
┌───────────────────────────────┴───────────────────────▼─────────────────┐
│ Plugin Processes (HGhub / hongguo-open-player / custom)                 │
│  ├── Connects to `ws://127.0.0.1:19880/ws` and sends `hello`            │
│  ├── Handles 8 logical keys (`up/down/left/right/confirm/back/fn1/fn2`) │
│  ├── Emits `exit`, `audio_focus (acquire|release)`, `toast`             │
│  └── Writes 512x1024 BGRA8/RGBA8 frames to `Local\LarpPhoneApp_<id>`    │
└─────────────────────────────────────────────────────────────────────────┘
```

---

## 3. State Machine & Transitions

| State | `LarpPhoneStreamFB` Output | `FLAG_HIJACK_INPUT` | `FLAG_HUB_READY` | Active Input Target |
|---|---|---|---|---|
| `CLOSED` | `frame_seq = 0` | `0` | `1` | None (game normal; built-in music keeps playing) |
| `NATIVE` | `frame_seq = 0` | `0` | `1` | Hub watches only `RB` / `E` rising edge |
| `HUB_HOME` | Rendered Hub Desktop / Built-in Music | `1` | `1` | Hub UI or Built-in Music |
| `APP_ACTIVE` | Active plugin SHM (or Hub loading screen + toast) | `1` | `1` | Foreground Plugin (8 logical keys only) |
| `EXIT_GRACE` (220 ms transient) | `frame_seq = 0` | `1` | `1` | Blocked to prevent key-release leak into native phone |

### Transitions
1. `CLOSED -> NATIVE`: `LPST.rt_hit_seq` increments.
2. `ANY -> CLOSED`: `LPST.rt_hit_seq` stops advancing for `>= 350 ms`.
   - Hub immediately sets `frame_seq = 0`, `FLAG_HIJACK_INPUT = 0`.
   - If an app was active, Hub sends `lifecycle: { state: "suspend" }` so the plugin pauses playback and stops screen capture.
   - Built-in Music is **not** paused.
3. `NATIVE -> HUB_HOME`: Rising edge of `RB` (without `LB`) or `E` (when game window focused).
   - `larp-hle` immediately consumes that 0th frame `RB`/`E` and grants a `260 ms` handoff lease.
   - Hub starts publishing frames with `FLAG_HIJACK_INPUT = 1`.
4. `HUB_HOME -> APP_ACTIVE`: User presses `confirm` (`A` / `Enter`) on a plugin tile.
   - If plugin is not yet connected and `launch_cmd` is configured, Hub spawns the plugin process and displays a loading screen.
   - Once connected (or immediately if already running), Hub sends `lifecycle: { state: "focus" }` and routes frames from `Local\LarpPhoneApp_<id>`.
5. `APP_ACTIVE -> HUB_HOME`:
   - **Normal exit**: Plugin sends `{ type: "exit" }` over WebSocket.
   - **OS Force-exit**: User holds `B` or `Backspace` for `>= 550 ms` (intercepted by Hub; not delivered to plugin). Hub sends `lifecycle: { state: "blur" }` to plugin.
   - **Crash Watchdog**: Plugin WebSocket disconnects unexpectedly or child process exits -> Hub auto-returns to `HUB_HOME` with a toast.
   - On returning to `HUB_HOME`, if the plugin held `audio_focus`, Hub automatically releases it and resumes background Music if it was paused for that plugin.
6. `HUB_HOME / APP_ACTIVE -> NATIVE`:
   - Press `LB` / `Q` anywhere, OR short-press `B` / `Backspace` on `HUB_HOME` root.
   - If in `APP_ACTIVE`, sends `lifecycle: { state: "suspend" }` to plugin first.
   - Enters `EXIT_GRACE` (`frame_seq = 0`, `FLAG_HIJACK_INPUT = 1` for `220 ms`), then clears `FLAG_HIJACK_INPUT = 0`.

---

## 4. Exclusive Input Policy (`larp-hle`)

When `larp_core::phone_input_hijacked()` is `true`:
- **Gamepad (`PadState`)**:
  - Cleared bits: `A | B | X | Y | UP | DOWN | LEFT | RIGHT | LEFT_SHOULDER | RIGHT_SHOULDER`.
  - Preserved untouched: `left_trigger`, `right_trigger`, `left_x`, `left_y`, `right_x`, `right_y`, `MENU`, `VIEW`, `LEFT_STICK`, `RIGHT_STICK`.
- **Keyboard (`KeyState` & `fallback` / `mnk_pad`)**:
  - Filtered virtual keys (10 keys, 1:1 aligned with gamepad):
    `VK_UP (0x26)`, `VK_DOWN (0x28)`, `VK_LEFT (0x25)`, `VK_RIGHT (0x27)`,
    `VK_RETURN (0x0D)`, `VK_BACK (0x08)`, `0x58 ('X')`, `0x59 ('Y')`, `0x51 ('Q')`, `0x45 ('E')`.
  - Preserved untouched: `W/A/S/D`, `Z/C`, `I/J/K/L`, mouse buttons/movement, `Esc`, `Tab`, `F9`, `F10`.

### Short-Press vs Hold Detection on `B` / `Backspace`
To ensure holding `B` / `Backspace` to force-exit a plugin never triggers an unwanted in-app `back` action first:
- On `B` / `Backspace` press while in `APP_ACTIVE`: Hub starts a `550 ms` timer (and can display a subtle top progress indicator after `180 ms`).
- If released `< 550 ms`: Hub dispatches `{ type: "input", key: "back", phase: "press" }` to the plugin.
- If held `>= 550 ms`: Hub immediately force-exits the plugin back to `HUB_HOME`, suppresses the subsequent release event, and displays toast `"已强制返回主界面"`.

---

## 5. Audio Focus Arbitration

Built-in Music is the default background audio source:
- While browsing `HUB_HOME` or playing GTA VI (`CLOSED` / `NATIVE`), Music continues playing.
- When a plugin begins playing audio/video, it sends `{ type: "audio_focus", action: "acquire" }`.
  - Hub pauses built-in Music and records `music_paused_by_app = Some(app_id)`.
- When the plugin sends `{ type: "audio_focus", action: "release" }`, exits (`exit`), gets suspended (`PHONE_CLOSED`), or crashes:
  - Hub clears the lock and automatically resumes built-in Music if `music_paused_by_app` matches.

---

## 6. Module Layout (`phone-hub/`)

```text
phone-hub/
├── Cargo.toml
├── README.md
├── docs/
│   ├── architecture.md
│   └── plugin-protocol.md
└── src/
    ├── main.rs          # CLI args, single-instance lock, runtime bootstrap
    ├── config.rs        # phone-hub.json load/save & schema defaults
    ├── protocol.rs      # LPS1 / LPST binary codecs + WebSocket JSON types
    ├── shm.rs           # Windows Named Shared Memory reader/writer + compositor
    ├── input.rs         # XInput + WinMM + Win32 keyboard polling + Hold-B state
    ├── music.rs         # Built-in background music engine (rodio/symphonia + LRC)
    ├── render.rs        # 512x1024 software renderer (Home / Music / Loading / Toast)
    ├── server.rs        # Axum HTTP Config WebUI + WebSocket Plugin Bus
    ├── hub.rs           # Central state machine, plugin lifecycle & watchdog
    └── webui.html       # Embedded single-file browser config page
```

---

## 7. Dynamic Plugin Loading, Profile System & Packaging (Planned v1.1+)

Because plugins run out-of-process over WebSocket + `LPS1` SHM (no native DLL/ABI coupling), Phone Hub supports hot-pluggable plugin discovery, separated user profiles, and built-in package management without requiring a standalone Windows installer.

### 7.1 Directory Layout

```text
phone-hub/
├── phone-hub.exe
├── phone-hub.json                # Global hub settings (server, music, active_profile, plugins_dir)
├── plugins/                      # Read-only installed plugin packages (safe to overwrite on upgrade)
│   ├── gb-emu/
│   │   ├── plugin.json           # Static Manifest (metadata, entry, capabilities, settings_schema)
│   │   ├── icon.png
│   │   └── gb-emu.exe
│   └── hongguo/
│       ├── plugin.json           # Link-mode manifest pointing to an external desktop installation
│       └── icon.png
└── profiles/                     # Writable user profiles (strictly isolated from plugins/)
    └── default/                  # Active profile set (switchable, e.g. default / stream-privacy)
        ├── gb-emu.json           # Per-plugin user overrides & settings KV
        └── hongguo.json
```

### 7.2 Dual Dynamic Plugin Loading Paths

1. **Drop-in Directory Discovery (`plugins/*/plugin.json`)**:
   - Hub scans `plugins/` at startup and hot-reloads on filesystem changes (`notify` watcher or WebUI rescan), updating the in-game Home screen and WebUI without restarting `phone-hub` or GTA VI.
   - **Lazy Spawn**: Discovered plugins render as Home tiles immediately without spawning child processes until the user enters the tile (`HUB_HOME -> APP_ACTIVE`), unless the manifest declares `capabilities.autostart = true` (e.g. notification mirrors or background radio).
2. **Ephemeral WebSocket Attach (Zero-Registration Mode)**:
   - Any external or dev-mode process can connect directly to `ws://127.0.0.1:19880/ws` and send `hello` with metadata (`app_id`, `name`, `subtitle`, `accent`, `shm_name`).
   - If `app_id` is not registered under `plugins/`, Hub mounts it as a temporary live tile on the Home screen and removes it automatically upon disconnect.

### 7.3 Dynamic Profile Loading & Hot Reload

Static plugin manifests and writable user profiles are strictly decoupled so upgrading a plugin never wipes user configuration:

1. **Three-Tier Resolution**:
   - Base defaults from `plugins/<id>/plugin.json` (`settings_schema[*].default`)
   - Overlaid by `profiles/<active_profile>/<id>.json` (`enabled`, `sort_order`, display overrides, `launch_override`, and `settings` KV)
   - Delivered live to plugins over WebSocket (`welcome.profile` on connect, `config_update` on edits) and via `LARP_PHONE_PROFILE_PATH` env var.
2. **Schema-Driven WebUI**:
   - Each plugin declares its configurable fields in `plugin.json` (`settings_schema`: `string` / `number` / `bool` / `select` / `path` / `secret`).
   - `webui.html` dynamically renders the configuration form for every plugin without modifying Phone Hub frontend code.
3. **Runtime Hot Push & Scene Profile Sets**:
   - Saving settings in WebUI or switching `active_profile` atomically writes `profiles/<set>/<id>.json` and pushes `{ "type": "config_update", "profile": ... }` to running plugins for immediate hot reload without restarting the plugin.

### 7.4 Built-in Package Manager (No Standalone Installer)

Rather than shipping a separate `.exe`/MSI installer or touching the Windows registry, Phone Hub embeds lightweight package management:

- **Package Format (`.lpp`)**: Standard `.zip` archive with `plugin.json` at the root plus optional icon/binaries/assets. Upgrades atomically replace `plugins/<id>/` while leaving `profiles/` intact.
- **Built-in Install Entrypoints**:
  - **WebUI**: Drag-and-drop `.lpp` upload or paste a release URL; Hub validates `plugin.json` and `min_hub_protocol`, unpacks into `plugins/<id>/`, initializes default profile, and hot-loads immediately.
  - **CLI Subcommands**: `phone-hub plugin install <path|url>`, `phone-hub plugin remove <id>`, `phone-hub plugin list`.
- **Link Mode for Large External Apps**: Heavy standalone apps (`HGhub`, `hongguo-open-player`) stay in their own install directories and register via a lightweight manifest or WebUI local-path binding (`launch_cmd`), avoiding redundant copying.
- **Optional Static Catalog**: A static remote `registry.json` (`id`, `version`, `download_url`, `sha256`) can power a zero-backend one-click plugin directory directly inside the WebUI.
