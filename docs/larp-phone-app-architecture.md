# Vice Phone & Vice Phone App 最终架构方案（v2 定稿）

> 本文档为 **Vice Phone**（GTA VI 游戏内手机宿主）与 **Vice Phone App**（应用生态协议）的最终定稿方案。全面移除 `phone-hub` / `plugin` 旧概念，不留过渡层，统一为 **单二进制 `larp-phone.exe` + 全链路内置系统 WebView2 + VirtualHost 无端口隔离 + 默认 WebApp 托管** 架构。

---

## 1. 统一命名体系（全量切换，零历史包袱）

| 概念 | 最终标准 |
|---|---|
| 品牌与宿主 | **Vice Phone** |
| 应用与生态 | **Vice Phone App**（单数 App / 复数 Apps） |
| GitHub 仓库 | `bramblex/vice-phone`（宿主 + `larp-patch/` + Skill）、`bramblex/vice-phone-apps`（应用商店与 `.lpa` 分发） |
| 本地目录 | 源码：`src\larp-phone\`、`src\larp-phone-apps\`、`src\apps\`；运行时：`runtime\Larp-Phone\` |
| 纯单二进制宿主 | **`larp-phone.exe`**（唯一宿主可执行文件；默认运行手机 OS；内置子命令：`webapp-host` / `manager` / `app`；按 App 仍以独立子进程隔离） |
| 应用清单与包格式 | **`app.json`**、**`.lpa`**（标准 ZIP 压缩包，上传上限 256 MiB） |
| 运行时目录结构 | `larp-phone.json`、`music-loudness.json`、`apps\<id>\`（含受升级保护的 `data\` 与 `roms\`）、`profiles\<set>\<id>.json` |
| VirtualHost 域名 | • 游戏内手机 OS UI：`http://os.larpphone.local/`<br>• 桌面管理配置窗：`http://manager.larpphone.local/`<br>• 已装 WebApp（静态 / 本地后端 / 混合）：`http://<app_id>.larpphone.local/` |
| 前端 JS SDK | **`window.larpPhoneApp`**（内置预注入，走 Rust IPC ↔ 控制面 Named Pipe，100% 免疫站点 CSP） |
| 环境变量 | `LARP_PHONE_CTRL_PIPE`（控制面双工 NDJSON Named Pipe：`\\.\pipe\LarpPhoneCtrl`）、`LARP_PHONE_FRAME_PIPE`（数据面单入口多实例 Named Pipe：`\\.\pipe\LarpPhoneFrame`）、`LARP_PHONE_APP_ID`、`LARP_PHONE_WIDTH`、`LARP_PHONE_HEIGHT`、`LARP_PHONE_APP_DIR`、`LARP_PHONE_DATA_DIR`、`WEBVIEW2_USER_DATA_FOLDER`、`LARP_PHONE_PROFILE_PATH`、`LARP_BACKEND_HOST`、`LARP_BACKEND_PORT`、`LARP_WEBAPP_ORIGIN`、`LARP_PHONE_MODE` |
| 传输与底层协议（v1.0 双管道，零 WebSocket） | • **宿主 ↔ `larp.exe`**：`Local\LarpPhoneStreamFB`（`LPS1` 三槽无锁三缓冲）+ `Local\LarpPhoneStatus`（`LPST`），与同版本 `larp-patch` 配套使用<br>• **控制面（App ↔ 宿主）**：单入口多实例双工 Named Pipe **`\\.\pipe\LarpPhoneCtrl`**（NDJSON 逐行 JSON，零 `tungstenite`/TCP/固定端口冲突）<br>• **数据面（App ↔ 宿主）**：物理隔离的单向 Named Pipe **`\\.\pipe\LarpPhoneFrame`**（`LPH1` 握手 + `LPF1` 帧流）<br>• **UI HTTP**：内部 Axum 仅服务 `os.larpphone.local` 与 `manager.larpphone.local`，默认动态绑定 `127.0.0.1:0` 并通过 `larp-phone.runtime.json` 发现（离线时 `manager` 内嵌临时 HTTP 零残留） |
| AI Skill | `.agents/skills/larp-phone-app-adapter/`（含 `scripts/validate_lpa.py` 与 `scripts/mock_phone_verifier.py`） |

---

## 2. 统一架构全景：单二进制 + 全链路 WebView2（零手绘 UI、零外部浏览器）

```mermaid
flowchart LR
  subgraph Game["GTA VI + larp (官方 Release + larp-patch)"]
    RT["512x1024 Phone RT<br/>(LPST + LPS1 3-slot)"]
  end

  subgraph OS["larp-phone.exe (主进程: 内置 WebView2 + 微内核)"]
    MAIN["主线程 STA: 内置隐藏 WebView2<br/>http://os.larpphone.local/<br/>(3x4主屏 / 音乐+歌词 / 加载 / 透明浮层)"]
    CORE["后台线程: 状态机 / 11键门控 / 音乐引擎<br/>动态 127.0.0.1:0 UI HTTP / CtrlPipeServer / FramePipeServer / StreamFB ShmWriter"]
    JOB["Windows Job Object<br/>(KILL_ON_JOB_CLOSE)"]
  end

  subgraph Mgr["larp-phone.exe manager (独立桌面窗，不走外部浏览器)"]
    UI["桌面管理配置窗<br/>http://manager.larpphone.local/"]
  end

  subgraph Host["larp-phone.exe webapp-host (每 App 独立隔离子进程)"]
    PAC["VirtualHost Router + PAC<br/>http://<app_id>.larpphone.local/"]
    SUP["BackendSupervisor<br/>(自动/指定端口 + 就绪探针 + 嵌套 Job)"]
    WV2["Hidden System WebView2<br/>(512x1024 ToolWindow, 无聚焦/无任务栏)"]
    SDK["window.larpPhoneApp SDK<br/>+ Rust IPC <-> CtrlPipe NDJSON 桥 (免疫 CSP)"]
    CAP["FrameCaptureBackend<br/>-> LPF1 FramePipeClient"]
  end

  subgraph Native["Native Apps (runtime=native)"]
    NAT["gba-emu 等原生直推 App<br/>(标准库直连双 Named Pipe, 零 FFI / 零 WebSocket)"]
  end

  subgraph Sources["三种 WebApp 来源 (默认 runtime=webapp)"]
    M1["远程网站<br/>https://x.com / tiktok / bili-live"]
    M2["包内静态 H5<br/>apps/<id>/www/"]
    M3["托管本地后端<br/>python / node / bin/server.exe<br/>127.0.0.1:<port>"]
  end

  Game <-->|"LPST / LPS1 3-slot"| CORE
  CORE <-->|"State Push / Frame"| MAIN
  CORE -->|"spawn + Job Object"| Host
  CORE -->|"spawn + Job Object"| Native
  CORE -->|"--open-manager"| Mgr
  Mgr <-->|"VirtualHost -> 127.0.0.1:<port>"| CORE
  CORE <-->|"\\.\pipe\LarpPhoneCtrl NDJSON (10键/lifecycle/profile/exit)"| SDK
  CORE <-->|"\\.\pipe\LarpPhoneCtrl NDJSON (同协议)"| NAT
  CAP -->|"\\.\pipe\LarpPhoneFrame (LPF1)"| CORE
  NAT -->|"\\.\pipe\LarpPhoneFrame (LPF1)"| CORE
  SUP -->|"spawn + LARP_BACKEND_PORT"| M3
  M2 --> PAC
  M3 --> PAC
  PAC --> WV2
  M1 --> WV2
  WV2 <--> SDK
  WV2 --> CAP
```

### 核心原则 · 原生手机渲染决定输入归属

**原生手机停止渲染的第一帧，游戏立即收回输入。** 只有游戏本身渲染了原生手机的渲染目标（Render Target，简称 RT），Vice Phone 才能替换画面并申请手机按键。应用存活、宿主心跳、WebView2 缓存帧、音乐、通知、管理窗口和上次使用记录都不能让手机自行获得输入。

这里以游戏收起手机后停止渲染该 RT 为前提。当前通过纹理尺寸（默认 512×1024）、配置的格式及渲染目标转为可读布局的事件识别它。若游戏更新后仍在后台绘制该纹理，或其他纹理也匹配，应修正 RT 识别，不能延长输入拦截来掩盖误判。

| 本次游戏原始帧 | 游戏端 | 手机宿主 |
|---|---|---|
| 未命中原生手机 RT | 立即撤销待确认的复制、输入权限和回执，向 `LPST.rt_hit_seq` 写 0 | 停止处理操作，释放已按下的 App 键，连续缺失 100 ms 后挂起前台 App |
| 命中 RT，仅显示原生界面或尚无有效替换帧 | 保留游戏输入，发布非零 RT 序号 | 原生界面只监听切入操作，桌面或加载页等待呈现回执 |
| 有效替换帧已复制，真实呈现成功且窗口在前台可见 | 允许拦截约定的手机键，写入回执 | 桌面、加载页或前台 App 响应输入 |
| 复制失败、退出、呈现失败或窗口失焦 | 撤销授权，放行游戏输入 | 不接受新的手机操作 |
| 生成的中间帧 | 不驱动手机开关，不消耗或续期输入授权 | 保持原始帧的判断 |

**界面记忆** 首次举起显示原生手机。游戏确认呈现 Vice Phone 桌面或 App 后，下次举起进入 Vice Phone 桌面。用 R3、C 或鼠标中键切回原生手机后，下次举起显示原生手机。主页 B 只让游戏收起手机，收起动画期间保持替换画面，下次仍进入 Vice Phone。子页面返回主页时先等待返回键松开，防止一次按键连续退两层。收起、掉帧、管理窗保存配置和独立调试均不改变记录。记录单独存放在配置目录的 `larp-phone.last-ui`，不提供默认启动开关，也不控制宿主进程是否运行。

**实现与时序**

1. `larp-gpu/barriers.rs` 调用 `phone_stream.rs` 记录本帧命中和复制结果。`queue.rs` 在游戏原始帧提交时消费一次记录，即使整帧没有目标纹理也会执行。每帧重新判断，上一帧的命中不能沿用。
2. `host.rs` 和 `dlssfg.rs` 区分真实呈现和插帧。只有真实呈现成功才能确认待处理的替换帧。`LPS1.FLAG_HIJACK_INPUT` 只是请求。游戏将确认的宿主心跳时间写入 `LPS1 +56..64`，0 表示无授权。`LPST +8..16` 是原生 RT 序号，两个字段用途不同。
3. `phone.rs` 将输入和 App 生命周期分开。短暂漏帧只保留 App 上下文，不能继续吞键。正常收起时，后台音乐和歌词仍可运行。切入前不预吞 R3、C 或鼠标中键，桌面切回原生手机在松键时触发。主页通过 `LPS1.FLAG_DESKTOP_BACK` 放行手柄 B，键鼠返回通过 `FLAG_KBM_CANCEL` 在游戏手机上下文中触发取消操作。
4. 游戏输入授权和宿主输入回执的超时均为 300 ms。游戏从确认呈现时计时，宿主按回执中的心跳时间计时。原生手机 RT 消失时，游戏在该帧立即放行并清空回执，无需等待超时。RT 序号停滞 180 ms 后，宿主仍会关闭手机。`--always-open` 仅供脱离游戏验证宿主，不能赋予游戏端按键拦截权限。

**回归验收** 应覆盖保持有效心跳和旧画面时停止原生 RT、迟到的呈现、恢复渲染、首帧失败、长按中收起、窗口切换以及开启和关闭帧生成。实机检查应包含正常步行和驾驶，确保不会误吞按键或在后台操作 App。

### 五项核心设计约束

1. **Vice Phone 自身完全不再手绘 UI**：
   - 彻底删除 `src/render.rs`，移除 `tiny-skia` 与 `ab_glyph` 依赖。
   - 游戏内手机 OS 界面（3×4 主屏、应用图标与角标、状态栏、内置音乐播放器、`.lrc` + `symphonia` 内嵌歌词、加载态、Toast/通知/强退环）全部由主进程内置 WebView2 渲染 `src/os_ui.html`（`http://os.larpphone.local/`）推流。
   - **零冗余开销**：`CLOSED` / `NATIVE` / `APP_ACTIVE`（App 正常出帧且无系统浮层）期间，内置 OS WebView2 采集自动休眠（0% 采帧开销），直接将前台 App 的 `LPF1` 帧流写入 `LarpPhoneStreamFB`；仅在 App 前台弹出短暂 Toast / 通知 / 长按强退进度条时，切透明背景采集一帧做轻量 BGRA alpha 叠加，消失即停采。

2. **管理配置页 100% 走自有 WebView2 窗口（不再打开 Chrome / Edge，支持离线独立启动）**：
   - `larp-phone.exe manager`（及 `--open-ui` / `larp-phone-manager.cmd`）拉起独立桌面 WebView2 窗口，经内置 PAC VirtualHost 映射 **`http://manager.larpphone.local/`** → `127.0.0.1:<ephemeral_port>`（彻底隐藏端口、免浏览器地址栏、支持拖拽排序 `POST /api/apps/reorder` 与分页槽位预览）。
   - 游戏运行时通过 `larp-phone.runtime.json` 自动附着正在运行的 OS 实例实现实时热更新；游戏未运行时 `larp-phone.exe manager` 自动在进程内拉起临时 `127.0.0.1:0` HTTP 服务，关闭窗口即完整退出、零后台残留。

3. **带 `<app_id>` 的 VirtualHost 固定 Origin（静态页 / 本地后端 / 混合模式统一）**：
   - 每个 `webapp-host` 实例内置纯 Rust **VirtualHost Router + PAC**（零管理员权限、零改 `hosts`、零占用 80 端口），并注入 `--unsafely-treat-insecure-origin-as-secure=http://<app_id>.larpphone.local` 提供标准 Secure Context。
   - 静态目录（`static_dir`）直出文件（支持 MIME 与音视频 HTTP `Range`）；本地后端（`backend`）支持 **`port: 0`（自动空闲端口）** 与 **`port: <指定端口>`**（可选 `port_fallback: true`），经由 Router 透明反代 HTTP / SSE / `Range` / WebSocket `Upgrade`。
   - 页面 Origin 永远锁定为 **`http://<app_id>.larpphone.local`**，即使后端每次启动分配不同空闲端口，**`localStorage` / `IndexedDB` / `Cookies` / Session 永不丢失**，且不同 App 天然按域名隔离。

4. **系统 WebView2 隐形窗口推流内核（`crates/larp-webview`）**：
   - 复用 Windows 10/11 系统 Evergreen Edge WebView2（原生 H.264/HEVC/HLS/MSE 硬解，零 150 MB 浏览器膨胀）。
   - **Phase 1（本次落地）**：`WS_POPUP | WS_VISIBLE` + `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT`（无任务栏、无 `Alt+Tab`、永不抢 GTA VI 焦点、鼠标穿透）+ `PerMonitorV2` 精确物理 `512×1024` + 停放虚拟桌面外侧 `(virtual_right + 128, virtual_top)` + 禁用遮挡降帧（`--disable-features=CalculateNativeWinOcclusion --disable-backgrounding-occluded-windows --disable-renderer-backgrounding`）+ `PrintWindow(PW_RENDERFULLCONTENT)` → `LPF1` 帧流推至 `\\.\pipe\LarpPhoneFrame`（主进程内置 OS UI 则直接写 `LarpPhoneStreamFB`）。
   - **Phase 2（接口预留）**：抽象 `trait FrameCaptureBackend`，后续零协议改动支持 `Windows.Graphics.Capture` 或 `ICoreWebView2CompositionController`。

5. **全 App 统一单入口 Named Pipe 推流与多 App 零后台开销门控**：
   - **唯一数据面契约**：无论 `webapp-host` 还是 `runtime: "native"`（Rust / C++ / Electron / Node / Python / C#），所有 App 统一使用标准文件/管道 API 直连单一入口 **`LARP_PHONE_FRAME_PIPE`（`\\.\pipe\LarpPhoneFrame`）**，彻底取消每 App 独立 `LarpPhoneApp_<id>` SHM 与 `shm-sink` 中转子进程。
   - **单入口多实例管道机制**：宿主以 `PIPE_ACCESS_INBOUND`（单向入站，4 MiB 内核缓冲）+ `PIPE_UNLIMITED_INSTANCES` 监听；首实例设 `first_pipe_instance(true)`，`connect().await` 返回后**立刻**补建下一等待实例再派发异步读取任务（消除并发空窗）；客户端遇瞬时 `ERROR_PIPE_BUSY` 自动短退避重试（如 20~50 ms）。
   - **`LPH1` 握手 + `LPF1` 帧协议（全小端）**：
     - 连接首包（仅 1 次）：`magic = "LPH1"`（4 B）+ `version: u8`（1）+ `flags: u8`（0）+ `app_id_len: u16` + `app_id`（UTF-8 字节），用于绑定当前独立连接所属 App。
     - 每帧 16 字节定长头 + 像素载荷：`magic = "LPF1"`（4 B）+ `width: u16`（默认 512）+ `height: u16`（默认 1024）+ `format: u8`（`0 = RGBA8`, `1 = BGRA8`，与 `LPS1` 对齐）+ `flags: u8`（0，bit 0 = `FLIP_Y`，未知 bit 忽略）+ `reserved: u16`（0）+ `len: u32`（须严格等于 `width * height * 4`）+ `[u8; len]`；头部校验防半帧错位撕裂，格式自描述免 App 手动换通道。
   - **三层多 App 性能门控**：
     1. **源头停产**：`webapp-host` 与原生 App 收到 `lifecycle: blur / suspend` 立即停止采帧与写帧（后台常驻 App 0% CPU、0 字节传输、0 共享内存占用）。
     2. **前台唯一活跃直写**：任意时刻仅 `app_id == active_app_id` 的唯一流被放行，宿主将像素直接 `ReadFile` 写入 `Local\LarpPhoneStreamFB` 的下一空闲槽并原子翻页（仅叠加短暂系统透明浮层时走临时缓冲做 alpha 混合）；全链路仅 2 次 2 MiB 拷贝（与旧 App SHM 方案持平），60 FPS（120 MiB/s）单帧写入仅 ~0.3–0.5 ms。
     3. **非前台零分配丢弃 + 违规反压冻结**：非当前 App 在 `blur` 宽限期（`500 ms`）内的残余帧直接抽入复用 64 KiB 静态丢弃桶（零堆分配、不碰 `StreamFB`）；若超宽限期仍违规持续推帧，宿主**暂停读取该管道实例**（4 MiB 写满后自然反压冻结其渲染循环，避免后台空烧 CPU/GPU 拖垮 GTA VI），切回前台瞬间恢复读取、零重连秒出帧。

---

## 3. `app.json` 清单规范（默认 `runtime: "webapp"`）

省略 `runtime` 即默认 `"webapp"`；仅原生直推应用（如 `gba-emu`、`hghub`、`hongguo`）需显式声明 `"runtime": "native"`。

```jsonc
{
  "schema_version": 1,
  "id": "my-app",
  "version": "0.1.0",
  "min_phone_protocol": 1,
  // "runtime": "webapp" （默认可省略；仅原生直推 App 显式写 "native"）
  "name": "示例应用",
  "subtitle": "托管后端 + VirtualHost",
  "accent": "#ff3b5c",
  "icon": "icon.png",

  "capabilities": {
    "autostart": false,
    "background_audio": false,
    "disable_hold_exit": false,
    "key_release": false,
    "notifications": false
  },

  "webapp": {
    // 远程站点填 https://...；静态页/本地后端填相对路径（如 "/phone"，默认 "/"），自动映射 http://<id>.larpphone.local/...
    "url": "/phone",
    // 可选：桌面登录/管理窗入口（相对路径或完整 URL），非空时管理窗自动显示「打开登录窗口」按钮
    "login_url": "/settings",
    "login_window": { "title": "", "width": 520, "height": 900 },

    "static_dir": "",                    // 可选：包内静态目录（相对 App 根目录，如 "www"）
    "user_agent": "ios",                 // "ios" | "android" | "desktop" | 自定义 UA
    "autoplay": true,                    // 默认 true
    "fps": 30,                           // 1..=60，默认 30
    "auto_audio_focus": true,            // 默认 true
    "auto_mute_on_blur": true,           // 默认 true
    "scripts": ["scripts/app.js"],       // 相对路径，在 window.larpPhoneApp 之后注入
    "styles": ["styles/app.css"],        // 相对路径 CSS
    "reload_url_on_settings": [],        // 指定设置项变更时重新渲染 url 并导航

    "backend": {
      "cmd": "python",                   // 相对包内可执行文件（如 "bin/server.exe"）或系统命令（"python" / "node"）
      "args": ["server.py", "--port", "{{port}}"],
      "cwd": ".",
      "port": 0,                         // 0/省略 = 自动空闲端口；>0 = 指定固定端口
      "port_fallback": false,            // 固定端口被占时是否自动回退空闲端口
      "api_prefix": "",                  // 混合模式（static_dir + backend）时仅反代前缀，如 "/api"
      "ready_path": "/health",           // HTTP 就绪探针路径；省略则探测 TCP 端口
      "ready_timeout_ms": 15000,
      "start_in_login_mode": true,
      "env": { "PYTHONUNBUFFERED": "1" }
    }
  },

  "settings_schema": [
    { "key": "volume", "label": "音量 (%)", "type": "number", "min": 0, "max": 100, "default": 50 },
    { "key": "proxy", "label": "代理地址", "type": "string", "default": "" }
  ]
}
```

---

## 4. 统一前端 JS SDK（`window.larpPhoneApp`）

由 `crates/larp-webview` 自动预注入，经 Rust `ipc_handler` ↔ `\\.\pipe\LarpPhoneCtrl`（NDJSON）通信，**100% 免疫站点 CSP**：

```ts
type LogicalKey =
  | 'up' | 'down' | 'left' | 'right'
  | 'confirm' | 'back'
  | 'fn1' | 'fn2'
  | 'lb' | 'rb';

interface LarpPhoneAppSDK {
  readonly version: 1;
  readonly hostVersion: string;
  readonly features: readonly string[];
  readonly inputMode: 'gamepad' | 'kbm';
  readonly keyHints: Readonly<Record<string, string>>;
  readonly appId: string;
  readonly origin: string;
  readonly width: number;            // 512
  readonly height: number;           // 1024
  readonly mode: 'phone' | 'login';
  readonly focused: boolean;
  readonly profileSet: string;
  readonly profile: Readonly<Record<string, unknown>>;

  onInput(handler: (ev: { key: LogicalKey; phase: 'press' | 'repeat' | 'release'; repeat: boolean }) => void): () => void;
  onInputMode(handler: (mode: 'gamepad' | 'kbm', keyHints: Readonly<Record<string, string>>) => void): () => void;
  onLifecycle(handler: (state: 'focus' | 'blur' | 'suspend' | 'terminate') => void): () => void;
  onProfile(handler: (settings: Record<string, unknown>, profileSet: string) => void): () => void;

  exit(reason?: string): void;
  toast(text: string, durationMs?: number): void;
  audioFocus(action: 'acquire' | 'release'): void;
  notify(opts: { title: string; body?: string; badgeCount?: number; priority?: 'low' | 'normal' | 'high'; durationMs?: number; silent?: boolean; tag?: string }): void;
  navigate(urlOrPath: string): void;

  media: {
    applyVolume(percent?: number): void;
    pauseAll(mute?: boolean): void;
    setAutoAudioFocus(enabled: boolean): void;
  };
}

declare global {
  interface Window {
    readonly larpPhoneApp: LarpPhoneAppSDK;
  }
}
```

内置默认托管行为：自动音频焦点（监听 `<video>/<audio>` `play`/`pause`/`ended`）、按 `profile.volume` 同步媒体音量、`blur`/`suspend` 自动静音暂停（非 `background_audio`）、零脚本兜底导航（`up`/`down` 滚动、`back` 退出）。

---

## 5. Cargo Workspace 代码组织（单二进制 `larp-phone.exe`）

```text
src/larp-phone/
├── Cargo.toml                           # Workspace root + 唯一二进制 `larp-phone`
├── crates/
│   ├── larp-phone-protocol/             # 共享协议库（零 GUI）：
│   │   └── src/
│   │       ├── lib.rs                   # LPS1/LPST/LPHD、LPH1/LPF1、10 键与 NDJSON、AppManifest / WebAppSpec / BackendSpec
│   │       ├── shm.rs                   # 仅宿主 <-> larp.exe 专用：三槽无锁 ShmWriter (StreamFB) + StatusReader (LPST)
│   │       └── frame_pipe.rs            # LPH1 握手 + LPF1 帧编解码 + FramePipeClient（供 webapp-host 与 Rust 原生 App 复用）
│   └── larp-webview/                    # 统一 WebView2 渲染、VirtualHost 与托管运行时：
│       └── src/
│           ├── lib.rs                   # 隐形 ToolWindow / 可见桌面窗 / PerMonitorV2 512x1024 / 防遮挡封装
│           ├── router.rs                # VirtualHost Router + PAC（静态文件 / HTTP+SSE+Range+WS 反代 / os / manager）
│           ├── capture.rs               # trait FrameCaptureBackend + Phase 1 PrintWindow -> LPF1 FramePipeClient / OS ShmWriter
│           ├── backend.rs               # BackendSupervisor（自动/指定端口、探针、嵌套 Job Object、backend.log）
│           ├── bridge.rs                # Rust WS 客户端 + WebView IPC 桥接
│           ├── runner.rs                # `run_webapp_host(...)` 与 `run_manager_window(...)` 入口
│           └── sdk.js                   # 内置 `window.larpPhoneApp` SDK
└── src/
    ├── main.rs                          # CLI 路由：默认 OS / `webapp-host` / `manager` / `app install|list|remove`
    ├── frame_pipe.rs                    # 单入口多实例 FramePipeServer（前台直写 StreamFB / 64 KiB 丢弃桶 / 超宽限反压冻结）
    ├── os_ui.html                       # 游戏内手机 OS 前端（3x4 主屏 / 音乐+内嵌歌词 / 加载 / 透明浮层）
    ├── manager_ui.html                  # 桌面管理配置窗前端（App 商店 / 拖拽 .lpa / 音乐设置 / Profile 编辑）
    ├── config.rs / apps.rs / phone.rs   # Vice Phone 状态机、11 键输入、默认 webapp 调度、Job Object 托管
    └── input.rs / music.rs / server.rs  # 纯 XInput+键盘、音乐引擎（含 symphonia 内嵌歌词）、内部 HTTP+WS 服务
```

---

## 6. 实施计划（签字即开干）

1. **阶段 1 — Workspace 与共享内核**：搭建 `larp-phone-protocol`（`LPS1`/`LPST` + `LPH1`/`LPF1` Frame Pipe 编解码与客户端）+ `larp-webview`（PAC VirtualHost 静态/HTTP+WS+Range 反代、`BackendSupervisor` 端口/探针/嵌套 Job、隐形 WebView2 经 `LARP_PHONE_FRAME_PIPE` 推流且 `blur`/`suspend` 自动停采、`window.larpPhoneApp` SDK、桌面 `manager` 窗），跑通单元测试。
2. **阶段 2 — `larp-phone.exe` 全量重构**：合并为纯单二进制（`webapp-host` / `manager` / `app` 子命令，彻底移除 `phone-shm-sink.exe` / `shm-sink` 与每 App 独立 SHM）；落地单入口多实例 `FramePipeServer`（前台唯一流直写 `StreamFB` + 非前台 64 KiB 零分配丢弃 + 超宽限反压冻结）；删除 `src/render.rs`、`tiny-skia`、`ab_glyph`，接入 `os_ui.html`（3×4 主屏 + 音乐 + 内嵌歌词 + 透明按需浮层）与 `manager_ui.html`（100% 自有 WebView2 窗，彻底移除外部浏览器调用）；全量代码/API/配置切换为 `Vice Phone` / `Vice Phone App` / `app.json` / `.lpa` / `apps/`。
3. **阶段 3 — 应用全量迁移与三模式实测**：
   - `x-phone`、`tiktok-phone`、`bili-live` 转为纯声明式零 `.exe` `.lpa`（~10 KB）并全面迁移至 `window.larpPhoneApp`；
   - `gba-emu` 使用 `app.json`（显式 `"runtime": "native"`）+ `LARP_PHONE_CTRL_PIPE` + `LARP_PHONE_FRAME_PIPE`（零 `shm-sink`、零 Win32 SHM FFI）并打包 `.lpa`；`hongguo`、`hghub` 均为默认 `"runtime": "webapp"`（托管 Node / 混合 Rust API 后端）；
   - 新增纯静态 H5 示例 + Python 本地后端示例，端到端验证固定 Origin `http://<app_id>.larpphone.local/` 跨端口保留 Session、多 App 切换零后台开销与违规推流反压冻结、10 键控制与退出零残留。
4. **阶段 4 — Skill、校验脚本、工作区工具链与发布**：更新 `.agents/skills/larp-phone-app-adapter/`（`validate_lpa.py`、`mock_phone_verifier.py`）、`tools/launch-gta6.ps1`、`tools/build-bundle.ps1`、`tools/build-app-registry.ps1`、`AGENTS.md`、`README.md`，编译同步运行时，推送 `bramblex/vice-phone` 与 `bramblex/vice-phone-apps` 并更新 Releases。
