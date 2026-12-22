# LarpPhone 通知协议、原生胶囊 Overlay 与音乐/设置交互设计方案

> 本文档定义 **App 通知协议**、**`larp` 原生单行长胶囊 Overlay（歌词 + 通知）**、**音乐 App 双 Tab 重组** 以及 **手机内置系统设置** 的完整架构与交互契约。

---

## 1. 设计目标与职责划分

1. **三端视觉 100% 统一（GTA VI / Leonida 风格体系）**：
   - **游戏内手机 OS（`os_ui.html`）**、**桌面管理窗（`manager_ui.html`）**、**游戏顶部原生胶囊 Overlay（`larp` `Place::PhoneHud`）** 统一共享同一套配色与排版语言：
     - 主底色：深炭暗紫 `#0b0816` / `#12101e`
     - 强调色：Vice 霓虹粉 `#ff2e93`、日落金 `#ffb84d`、霓虹青 `#00e5ff`
     - 字体与层级：`Bahnschrift` 标题数字 + 高对比粗体白字 + 白底黑字 GTA 焦点行 + 彩色手柄按键徽章（绿 `A` / 红 `B` / 蓝 `X` / 黄 `Y`）。
   - **原生胶囊 Overlay 视觉对齐**：直接复用 `larp` 自带 GDI 中文字体与 GPU Alpha 混合管线（原生兼容 HDR PQ / scRGB、3440×1440 超宽屏与 2x/3x 帧生成），渲染为深紫黑半透明圆角长胶囊（约 88% 不透明）+ 细霓虹粉/App 强调色描边 + 左侧强调色来源标（歌词为 Vice 粉 `♫`、通知为 App 强调色 `[App名]`、高优先级通知高亮日落金边框）。
   - **桌面管理窗同步换肤**：同步将 `manager_ui.html` 从旧版蓝灰后台风改为 GTA VI Leonida 暗黑霓虹风，消除两端割裂感。
2. **开关职责彻底解耦**：
   - **LarpPhone 系统设置（手机内置「设置」App / 管理页）**：控制总开关 **`overlay.enabled`**（是否显示游戏内 Overlay 胶囊）以及胶囊位置/大小/勿扰等系统项。
   - **音乐 App → 「设置」Tab（或管理页）**：控制 **`overlay.show_lyrics`**（是否通过顶部胶囊显示音乐歌词）。
   - 两者独立：关闭总开关后歌词和通知均不显示；开启总开关但关闭歌词后，平时不显歌词、仅在来 App 通知时弹出胶囊。
3. **无打扰自动隐藏**：
   - 当玩家举起手机打开 LarpPhone（`PhoneHome` / `AppActive`）时，游戏大屏胶囊**自动隐藏**，避免与手机画面重叠；放下手机或切回原生游戏画面（`Closed` / `Native`）时生效。

---

## 2. 游戏内原生胶囊 Overlay 协议（`Local\LarpPhoneHud` / `LPHD` v1）

`larp-phone.exe` 与 `larp.exe` 之间新增一块 **4096 字节**共享内存 **`Local\LarpPhoneHud`**，仅传递 UTF-8 文本与布局参数（零像素拷贝），使用偶/奇版本号 seqlock 保证无撕裂读取。

### 2.1 二进制布局（全小端）

| 偏移 | 大小 | 字段 | 说明 |
|---|---|---|---|
| `0..4` | 4 B | `magic` | 固定 `b"LPHD"` |
| `4..8` | 4 B | `version` | `u32 = 1` |
| `8..16` | 8 B | `seq` | `u64` seqlock（写入中为奇数，发布完成后为偶数） |
| `16..24` | 8 B | `heartbeat_ms` | `u64` 保活心跳时间戳（每 500 ms 刷新；超时 3.5 s 自动隐藏防残留） |
| `24..28` | 4 B | `flags` | `bit 0`: `VISIBLE`；`bit 1`: `IS_NOTIFICATION` |
| `28` | 1 B | `anchor` | `0=top_center`（默认）, `1=top_left`, `2=top_right`, `3=bottom_center`, `4=bottom_left`, `5=bottom_right` |
| `29` | 1 B | `priority` | `0=low`, `1=normal`, `2=high` |
| `30..32` | 2 B | `scale_pct` | `u16` 缩放百分比（`50..=250`，默认 `100`） |
| `32..36` | 4 B | `offset_x` | `i32` 水平像素偏移（`-1200..=1200`，`+` 向右 / `-` 向左，默认 `0`） |
| `36..40` | 4 B | `offset_y` | `i32` 垂直像素偏移（`-1200..=1200`，`+` 向下 / `-` 向上，默认 `16`） |
| `40..44` | 4 B | `accent_rgb` | `u32`（`0x00RRGGBB`，`0` 回退 Vice 粉 `#ff2e93`） |
| `44..48` | 4 B | `line1_len` | `u32` 正文 UTF-8 字节长度 |
| `48..52` | 4 B | `line2_len` | `u32` 预留第二行长度（单行胶囊模式为 `0`） |
| `52..56` | 4 B | `tag_len` | `u32` 来源标签长度（如 App 名称或 `♫`） |
| `56..64` | 8 B | `reserved` | 保留归零 |
| `64..4096` | 4032 B | `payload` | 依次存放 `tag` + `line1` + `line2` UTF-8 字节 |

### 2.2 胶囊显示优先级状态机

```text
if !overlay.enabled || state in { PhoneHome, AppActive }:
    -> 隐藏 (visible = false)
else if overlay.show_notifications && active_notification 未过期:
    -> 显示单行通知胶囊: [App名称] 标题 · 正文（使用 App 的 accent 配色）
else if overlay.show_lyrics && music.playing:
    -> 显示单行歌词胶囊: ♫ 当前歌词（若当前曲目无歌词，直接显示 ♫ 歌名）
else:
    -> 隐藏 (visible = false)
```

### 2.3 锚点 + 偏移坐标计算与避让规则

- 基准原点（`out_w × out_h` 为游戏输出分辨率，`w × h` 为胶囊尺寸）：
  - `top_left`: `(0, 0)`；`top_center`: `((out_w - w)/2, 0)`；`top_right`: `(out_w - w, 0)`
  - `bottom_left`: `(0, out_h - h)`；`bottom_center`: `((out_w - w)/2, out_h - h)`；`bottom_right`: `(out_w - w, out_h - h)`
- 最终位置：`(base_x + offset_x).clamp(0, out_w - w)`，`(base_y + offset_y).clamp(0, out_h - h)`。
- **自动避让**：当 `anchor == top_center` 且 `larp` 原生 `Place::Top`（Shader/Pipeline 编译进度条）正在显示时，胶囊自动下移避让，不重叠遮挡。
- **零侵入刷新**：在 `larp-gpu/src/overlay.rs` 增加独立第 4 槽位 `Place::PhoneHud`，于 `overlay::shown()` 入口按 40 ms 节流读取 SHM；隐藏时仅读 1 个原子变量，0 渲染开销。

---

## 3. App 通知协议规范

所有 WebApp（`window.larpPhoneApp.notify(...)`）、Native App（`CtrlPipe` NDJSON）与外部本地调用（`POST /api/overlay/notify`）统一使用以下消息结构：

```jsonc
{
  "type": "notification",
  "title": "新消息",             // 标题（与 body 至少一项非空）
  "body": "Lucia: 晚上见",       // 正文（可选，单行胶囊中合并为 "标题 · 正文"）
  "badge_count": 3,              // 可选：指定桌面角标（0 清空；省略则非前台时 +1）
  "priority": "normal",          // 可选："low" | "normal" | "high"
  "duration_ms": 4000,           // 可选：停留时长（1000..=15000，默认读全局配置）
  "silent": false,               // 可选：true 仅更新角标，不弹大屏胶囊
  "tag": "dm-lucia"              // 可选：标识同类通知，新通知直接覆盖刷新
}
```

- **WebApp SDK**：`window.larpPhoneApp.notify({ title, body, badgeCount, priority, durationMs, silent, tag })` 经 Rust IPC → `CtrlPipe` 透传，100% 免疫站点 CSP。
- **管理页 / 外部脚本 API**：`POST /api/overlay/notify` 接受 `{ app_id?, app_name?, title, body?, priority?, duration_ms?, accent?, tag? }`，方便桌面管理页一键测试胶囊位置与大小。

---

## 4. 手机内交互重组

### 4.1 音乐 App：双 Tab 结构（`LB / RB` 切换）

将播放控制与设置彻底分离，避免按键拥挤：

- **顶部栏**：`VICE RADIO` + `LB [ 播放器 ] [ 设置 ] RB`
- **Tab 1 — 播放器（`player`）**：
  - 展示：旋转黑胶 + 歌名 + 进度条 + 3 行大字歌词 + 歌单列表。
  - 按键：
    - `↑ / ↓`：在歌单中选曲
    - `← / →`：上一首 / 下一首
    - `A`：聚焦在当前播放曲目时切换播/停，否则播放选中曲目
    - `X`：播放 / 暂停
    - `LB / RB`：切换到「设置」Tab
    - `B`：返回手机主屏
- **Tab 2 — 设置（`settings`）**：
  - 展示大字 GTA 菜单列表，所有复杂配置统一收敛在此：
    1. **游戏内顶部歌词**：`开启 / 关闭`（写入 `overlay.show_lyrics` 并实时生效）
    2. **播放模式**：`随机播放 / 列表循环 / 单曲循环`
    3. **音乐音量**：`0% – 100%`（`← / →` 每次 ±5%，带可视化进度条）
    4. **重新扫描本地曲库**：按 `A` 立即扫描
  - 按键：`↑ / ↓` 选设置项，`← / →` 或 `A` 修改，`LB / RB` 切回「播放器」Tab，`B` 返回手机主屏。

### 4.2 手机内置「设置」App（LarpPhone 系统设置，3 Tab `LB/RB` 切换）

手机桌面新增内置「设置」图标，按 `A` 进入 `screen-settings`。把所有适合在游戏内用手柄实时操作的配置（无需打字/选文件的项）全部收敛进来，按 **`LB / RB` 切换 3 个清爽 Tab**（与音乐 App 交互范式完全一致）：

- **Tab 1 — `悬浮胶囊`（Overlay）**：在游戏里边看实机画面边调位置和大小，免切回桌面
  1. **游戏内 Overlay 显示**：`开启 / 关闭`（总开关 `overlay.enabled`）
  2. **App 通知弹窗（勿扰）**：`开启 / 关闭`（`overlay.show_notifications`）
  3. **胶囊锚点位置**：`中上 / 左上 / 右上 / 中下 / 左下 / 右下`（切换自动给舒适默认边距）
  4. **胶囊大小缩放**：`50% – 250%`（`← / →` 每次 ±10%）
  5. **水平偏移 X**：`-1200 ~ +1200 px`（`← / →` 每次 ±10 px）
  6. **垂直偏移 Y**：`-1200 ~ +1200 px`（`← / →` 每次 ±10 px）
  7. **重置胶囊默认位置**：按 `A` 恢复 `中上 (0, 16)px · 100%`
- **Tab 2 — `手机系统`（System）**：外观与基础行为
  1. **手机壁纸主题**：`Leonida 日落 / Vice 午夜 / Keys 海岸金`（实时切换预览，持久化至 `larp-phone.json`）
  2. **举起默认打开 LarpPhone**：`开启 / 关闭`（`prefer_phone_on_open`）
  3. **场景配置 Profile**：`← / →` 切换已有 Profile 集合（`SwitchProfileSet`）
  4. **清空全部未读通知红点**：按 `A` 一键清零所有 App 桌面角标
- **Tab 3 — `应用管理`（Apps）**：游戏内后台进程救急与快捷调参
  1. 列出已安装 App（显示绿色 `运行中` 标记）：
     - 按 **`X`**：强制结束该后台常驻 App 进程（卡死重启或释放内存）
     - 按 **`A`**：展开该 App 的免打字快捷设置项（自动过滤 `settings_schema` 中的 `bool` / `select` / `number` 项，如短剧播放音量、画面填充 `contain/cover`、自动连播、快进步长等，改完立即热推送！）
  2. 列表底部项：**重新扫描已装应用**（`RescanApps`）

> **职责边界**：需要键盘打字或文件选择的重操作（拖拽安装 `.lpa`、浏览商店、修改音乐目录路径、输入代理/房间号/密码、网页登录窗、拖拽重排桌面图标）保留在桌面管理窗 `manager_ui.html`；高频开关、实机位置微调、换壁纸、后台杀进程与快捷数值调参全部可在手机内闭环完成。

---

## 5. 桌面管理页面配置（`manager_ui.html`）

新增「游戏内歌词与通知胶囊」配置面板，所有修改保存后立即写入 `larp-phone.json` 并实时同步到 `Local\LarpPhoneHud`：

- **开关区**：启用游戏内胶囊（`overlay.enabled`）、显示音乐歌词（`overlay.show_lyrics`）、显示 App 通知（`overlay.show_notifications`）。
- **位置控制（锚点 + 偏移）**：
  - 6 宫格锚点快选按钮（左上 / **中上** / 右上 / 左下 / 中下 / 右下），切换锚点自动填充舒适边距（如中上 `(0, 16)`、左上 `(16, 16)`、右上 `(-16, 16)`）。
  - `offset_x` / `offset_y` 拖动滑块 + 精确数字框，带 16:9 画面示意预览与「重置默认」按钮。
- **尺寸与时长**：`scale_pct` 滑块（`50% – 250%`）、通知默认停留时长（`1000 – 15000 ms`）。
- **实时测试**：「发送测试通知」按钮，调用 `POST /api/overlay/notify` 直接在游戏画面验证位置与大小。

---

## 6. 涉及模块与验证项

- **`src/larp-phone/crates/larp-phone-protocol`**：`AppToPhoneMessage::Notification` 扩展、`LPHD` 编解码与 `HudShmWriter` / `HudShmReader` + 单测。
- **`src/larp-phone/crates/larp-webview/src/sdk.js`**：`notify()` 补充 `silent` / `tag`。
- **`src/larp-phone/src/`**：`config.rs`（`OverlayConfig`）、`phone.rs`（双 Tab 音乐交互、系统设置页、HUD 胶囊状态机）、`server.rs`（`POST /api/overlay/notify`）、`os_ui.html`、`manager_ui.html`。
- **`src/larp/crates/larp-gpu/` + `larp-patch/`**：`overlay.rs`（`Place::PhoneHud` 单行胶囊渲染与锚点定位）、`phone_stream.rs`（`poll_hud_overlay()`）、`upstream.json` 与 `hooks.patch` 导出。
- **验收标准**：协议与 SHM 单测绿灯；`larp` overlay 与 `phone_stream` 单测绿灯；管理页调整锚点/偏移/缩放实时生效；手机音乐设置开关歌词、系统设置开关 Overlay 互不干扰；举起 LarpPhone 时顶部胶囊自动隐藏。
