# Phone Hub Plugin Ecosystem, Packaging & WebApp Spec

本文档统一规范 `larp-phone-hub` 的首批插件矩阵、全量 `.lpp` 打包与发布约定、WebApp 类插件（X / TikTok 等）的外部登录与自闭环数据隔离机制，以及后续扩展插件规划。

协议底层细节见 [plugin-protocol.md](plugin-protocol.md)，宿主微内核架构见 [architecture.md](architecture.md)。

---

## 1. 首批插件矩阵（`bramblex/larp-phone-hub-plugins`）

| 插件 ID | 名称 | 技术栈 | 打包形态与实测体积 | 核心特性 / 协议能力 | 许可证说明 |
|---|---|---|---|---|---|
| `hghub` | 黄果短剧 | Tauri 2 + Rust 内置 `LPS1` SHM | 自包含 `.lpp`（~4.9 MB） | 内置 33 个脱敏片源首次自动初始化并全开、桌面 `--login` 管理订阅、Profile 热调音量/步长/填充模式 | `PolyForm-Noncommercial-1.0.0`（保留原版权，非商用） |
| `hongguo` | 红果短剧 | Electron 离屏渲染 + 内嵌 `phone-shm-sink.exe`（三槽无锁三缓冲） | 全量便携 `.lpp`（~160 MB） | 完整后台无窗口渲染、Profile 热调音量/步长/默认频道/FPS、数据自闭环在 `plugins/hongguo/data/` | `GPL-3.0-only`（同步保留 `LICENSE`） |
| `gba-emu` | GBA 掌机 | 纯 Rust（`rustboyadvance-ng` + `rodio` + `LPS1`） | 自包含 `.lpp`（~0.5 MB） | `disable_hold_exit` + `key_release` 动作游戏模式、`LB`/`RB` 实体 `L`/`R` 键、长按 `R3/H` 强退、内置 HLE BIOS + 测试卡带、`.sav` 电池存档 + 即时存档 | `GPL-3.0-only` / `MIT` 依赖 |
| `tiktok-phone` | TikTok | Tauri 2 WebView2 共享壳 + 注入脚本 | 自包含 `.lpp`（~0.4 MB） | `--login` 外部登录、`plugins/tiktok-phone/data/webview2` 登录态隔离、代理配置、10 键刷视频 | `GPL-3.0-only` |
| `x-phone` | X (Twitter) | Tauri 2 WebView2 共享壳 + 注入脚本 | 自包含 `.lpp`（~0.4 MB） | `--login` 外部登录、`plugins/x-phone/data/webview2` 登录态隔离、代理配置、10 键刷时间线/看视频/收藏 | `GPL-3.0-only` |

---

## 2. 全量 `.lpp` 打包与宿主配套规范

### 2.1 `.lpp` 包结构规范
`.lpp` 本质为标准 `.zip` 压缩包，解压后直接对应 `plugins/<id>/`：

```text
<plugin-id>.lpp (ZIP)
├── plugin.json          # 必须位于根目录（或单层包裹目录），禁止写死本机绝对盘符路径
├── icon.png             # 128x128 透明背景 PNG 图标
├── LICENSE              # 对应项目开源许可证（必需）
└── ...                  # 自包含可执行文件与只读运行时资源（严禁打入运行时 data/ 缓存或个人存档）
```

**强约束**：
- 发布包中的 `entry.cmd` 与 `entry.cwd` 必须使用相对路径（如 `"cmd": "huangguo-client.exe"`, `"cwd": "."` 或 `"cmd": "app/红果开源播放器.exe"`, `"cwd": "app"`）。
- 所有插件运行期可写数据（Cookie、WebView2/Electron 用户目录、片源、数据库、存档、日志）统一写入宿主注入的 `LARP_PHONE_DATA_DIR`（`plugins/<id>/data/`）或 `WEBVIEW2_USER_DATA_FOLDER`（`plugins/<id>/data/webview2/`），**严禁污染系统 `%APPDATA%` / `%LOCALAPPDATA%`**；打包 `.lpp` 时严禁包含 `data/`。
- WebUI 参数覆写存储在 `profiles/<active_profile>/<id>.json`。

### 2.2 宿主侧（`phone-hub`）配套约定
1. **上传体上限扩展**：`POST /api/plugins/install-lpp` 的 `MAX_LPP_UPLOAD_BYTES` 为 **`256 MiB`**，支持浏览器直接拖拽安装 Electron 全量包（如 `hongguo.lpp`）。
2. **升级原子保留 `data/` 与 `roms/`**：`install_lpp_bytes` 在覆盖升级 `plugins/<id>/` 时，自动保留已有 `plugins/<id>/data/` 与 `plugins/<id>/roms/`（含 Windows 软链接 / Junction）以及 `profiles/<set>/<id>.json`，升级零数据丢失。
3. **共享推流器与自闭环环境注入**：`phone-hub` 拉起插件进程（及 `--login` 窗口）时，自动注入 `LARP_PHONE_PLUGIN_DIR`、`LARP_PHONE_DATA_DIR`、`WEBVIEW2_USER_DATA_FOLDER`、`LARP_PHONE_PROFILE_PATH`，以及同级存在时的 `LARP_PHONE_SHM_SINK`（内置三槽无锁三缓冲 `ShmWriter`）。
4. **Windows Job Object 进程树托管**：所有拉起的插件与 `--login` 窗口统一加入 Windows Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`），`phone-hub` 退出时先发 `terminate` 等待最多 `800 ms` 落盘，再彻底清理整个进程树，绝不遗留 Electron/WebView2 僵尸进程。
5. **外部登录入口声明（可选 Manifest 字段）**：
   在 `plugin.json` 的 `entry` 中声明可选 `login_args`（例如 `["--login"]`）：
   ```json
   "entry": {
     "cmd": "x-phone.exe",
     "args": ["--gta6-phone"],
     "login_args": ["--login"],
     "cwd": "."
   }
   ```
   当 `login_args` 非空时，`phone-hub` WebUI 自动在该插件卡片渲染 **「打开登录窗口」** 按钮（调用 `POST /api/plugins/{id}/login` 以非隐藏窗口拉起该进程供用户在游戏外完成登录）。

### 2.3 静态插件目录（`registry.json`）
官方静态插件目录托管于 `https://github.com/bramblex/larp-phone-hub-plugins`（`registry.json` + GitHub Releases `.lpp` 资产 + `SHA256SUMS.txt`），供 WebUI「插件商店」一键校验下载与热加载：

```json
[
  {
    "id": "hghub",
    "name": "黄果短剧",
    "subtitle": "插件短剧",
    "description": "黄果短剧多源聚合插件...",
    "version": "0.1.0",
    "accent": "#f59e0b",
    "download_url": "https://github.com/bramblex/larp-phone-hub-plugins/releases/download/v0.1.0/hghub.lpp",
    "sha256": "<64-hex-sha256>",
    "size_bytes": 5155067,
    "has_login": true
  }
]
```

---

## 3. WebApp 类插件统一架构（X / TikTok 共享 Tauri v2 底座）

相比容易被风控/改接口打挂的逆向镜像（如 Nitter、ProxiTok），X 与 TikTok 统一采用 **「轻量 Tauri v2 (WebView2) 共享壳 + 移动版视口 (`512×1024`) + Rust 侧 WS 客户端 + 站点专属 10 键注入脚本 + Rust `LPS1` SHM 推流」**。

### 3.1 双启动模式（外部登录 + 游戏推流）
同一可执行文件支持两种启动模式：

1. **外部登录模式（`--login`）**：
   - 弹出常规带标题栏的桌面窗口（默认 `520×900`，可缩放，不隐藏任务栏）。
   - **不连接 Phone Hub WS、不开启 SHM 推流、不拦截键盘输入**。
   - 用户直接在窗口内完成账密登录、扫码或人机验证，登录完毕关闭窗口即可。
   - 触发方式：WebUI 点击「打开登录窗口」按钮，或直接运行 `<plugin>.exe --login`。
2. **游戏推流模式（`--gta6-phone`，默认由 Phone Hub 拉起）**：
   - 固定 `512×1024` 移动版 User-Agent 渲染目标站点，注入站点 10 键焦点导航脚本；WS 客户端运行在 Rust 侧，不受目标站点 `Content-Security-Policy` 限制。
   - `blur`/`suspend` 时立即停推帧（`frame_seq = 0`）并暂停页面音视频、释放 `audio_focus`。
   - **未登录自动引导**：注入脚本若检测到页面跳转到登录页（如 `x.com/i/flow/login` 或 TikTok 登录拦截），立即向 Hub 发送 `toast`：`"尚未登录，请在桌面 WebUI 点击「打开登录窗口」完成登录"`。

### 3.2 登录态自闭环持久化
- WebView2 的 `user_data_folder` 绑定到宿主注入的 `WEBVIEW2_USER_DATA_FOLDER`（即 `plugins/<id>/data/webview2/`），手动直接运行 `--login` 时回退到同级 `<exe_dir>/data/webview2/`：
  1. `--login` 与 `--gta6-phone` 共享同一份 Cookie / LocalStorage，游戏外登一次，游戏内即用；
  2. 升级 `.lpp` 覆盖 `plugins/<id>/` 时 Hub 自动迁移保留 `data/`，绝不丢登录态；
  3. 整个插件目录便携自闭环，不向系统 `%LOCALAPPDATA%` 写任何垃圾。

### 3.3 通用 Profile Schema（含代理配置）
X 与 TikTok 的 `plugin.json` 共用以下 `settings_schema` 基础项：

```json
"settings_schema": [
  { "key": "proxy", "label": "代理地址 (留空跟随系统)", "type": "string", "default": "" },
  { "key": "volume", "label": "播放音量 (%)", "type": "number", "min": 0, "max": 100, "default": 50 },
  { "key": "auto_mute_on_blur", "label": "切回桌面自动静音暂停", "type": "bool", "default": true }
]
```

> 说明：`proxy`（如 `http://127.0.0.1:7890` 或 `socks5://127.0.0.1:7890`）会在 WebView2 启动参数（`--proxy-server=...`）中生效，外部登录模式与游戏推流模式保持一致。

### 3.4 站点 10 键映射规范

| 逻辑键 | TikTok (`tiktok-phone`) | X / Twitter (`x-phone`) |
|---|---|---|
| `up` / `down` | 上一条 / 下一条短视频 | 上一条 / 下一条推文（卡片焦点框高亮并平滑居中） |
| `left` / `right` | 视频快退 5s / 快进 5s | 切换顶栏（For You / Following / 书签） |
| `lb` / `rb` | 备用切栏/快速跳转 | 快速切换顶栏标签 |
| `confirm` (`A`/`Enter`) | 播放 / 暂停 | 展开推文详情或播放/暂停当前推文内视频 |
| `back` (`B`/`Backspace`) | 退出回 Phone Hub 桌面 | 详情页返回时间线；时间线根节点退出回桌面 |
| `fn1` (`X`) | 点赞当前视频 | 点赞当前推文 |
| `fn2` (`Y`) | 收藏 / 静音切换 | 书签收藏当前推文 |

---

## 4. 后续可扩展插件方向

| 插件方向 | 依赖能力 | 说明 |
|---|---|---|
| 通用 WGC 窗口投屏器 | 基础协议 + `settings_schema` | 捕获任意本机窗口裁剪至 `512×1024`，配置 10 键到快捷键/点击坐标映射 |
| 竖屏漫画 / 轻小说阅读器 | 基础协议（静态按需推帧） | 本地 CBZ/EPUB/TXT 或 Komga，翻页才更新 `frame_seq`，几乎零性能开销 |
| GTA VI 伴侣仪表盘 / 游戏相册 | 基础协议 | 读取 NVML 显卡状态、`playtime.json` 游玩时长或截图目录 |
| 在线音乐 / 全球网络电台 | `background_audio` | 切回游戏或收起手机后继续后台播音，与内置音乐互斥竞争 `audio_focus` |
| 现实通知中心 / 行情告警 | `notification` + `autostart` | 接入 Windows 通知中心或行情 API，非前台推送浮条与磁贴未读红点角标 |
