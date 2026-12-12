<div align="center">

<img src="rust/assets/app.svg" width="76" height="76" alt="Gauge logo" />

<h1>Gauge</h1>

<p>
  <strong>Windows 本地多 Agent Token 用量、API 费用、官方配额与系统负载仪表盘</strong><br />
  纯 Rust + Direct2D 直接只读 Antigravity、Claude Code、OpenAI Codex CLI 与 Grok Build 文本日志，悬浮胶囊常驻仅 <strong>4.6 MB</strong>。
</p>

<p>
  <a href="https://github.com/Yanagi42/gauge/releases/latest"><img src="https://img.shields.io/badge/⬇_前往下载最新_Windows_便携包-Latest_Release-D96B2C?style=for-the-badge" alt="前往下载最新 Windows 便携包" /></a>
</p>

<p>
  <a href="https://github.com/Yanagi42/gauge/releases/latest"><img src="https://img.shields.io/github/v/release/Yanagi42/gauge?style=flat-square&color=D96B2C&label=Release" alt="Latest Release" /></a>
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-1B1B20?style=flat-square" alt="Windows 10/11 x64" />
  <img src="https://img.shields.io/badge/Rust%20%2B%20Direct2D-4.6%20MB%20常驻-4A8768?style=flat-square" alt="Rust + Direct2D 4.6 MB 常驻" />
  <img src="https://img.shields.io/badge/Access-严格只读%20%C2%B7%20零%20SQLite-5C7992?style=flat-square" alt="严格只读 · 零 SQLite" />
  <img src="https://img.shields.io/badge/CLI-Rust%20原生%20gauge--cli-1B1B20?style=flat-square" alt="Rust 原生 gauge-cli" />
  <a href="https://linux.do"><img src="https://img.shields.io/badge/LINUX%20DO-社区交流-D96B2C?style=flat-square" alt="LINUX DO 社区" /></a>
</p>

<p>
  <strong>简体中文</strong> · <a href="README.en.md">English</a>
</p>

<p>
  <a href="#下载与安装">下载与安装</a> ·
  <a href="#核心亮点">核心亮点</a> ·
  <a href="#界面预览">界面预览</a> ·
  <a href="#组件与实测性能">实测性能</a> ·
  <a href="#安全与只读边界">安全边界</a> ·
  <a href="#进阶配置与快捷键">配置与快捷键</a>
</p>

<br />

<img src="docs/assets/hero-themes.png" alt="Gauge 暖炭黑 Obsidian 与浅色纸感 Warm Paper 双主题对比" width="96%" />

<sub>内置暖炭黑（Obsidian）与浅色纸感（Warm Paper）双主题，一键切换并同步 Win11 标题栏与桌面悬浮胶囊。</sub>

</div>

<br />

## 下载与安装

### 方式一：直接下载便携包，解压即用（推荐，无需敲命令）

1. **只下这一个文件即可** 👉 打开 **[GitHub Releases 最新版本](https://github.com/Yanagi42/gauge/releases/latest)**，下载其中的 **`gauge-vX.Y.Z-windows-x64.zip`**（约 1.6 MB）。
2. 解压到任意文件夹，双击 **`gauge.exe`** 即可启动桌面悬浮胶囊和系统托盘（免安装、零额外运行时依赖；无本机 Agent 日志的新机也可运行 `gauge.exe --demo` 零落盘体验）。
3. 首次运行若弹出 Windows SmartScreen 提示，点「**更多信息 → 仍要运行**」即可（个人开源软件未购买商业签名）。

> [!NOTE]
> 在 [Releases 页面](https://github.com/Yanagi42/gauge/releases/latest) 里，`Source code` 是源代码，单独列出的 `.exe` 仅供手动替换，普通用户**无需下载**，直接下载对应版本的 `gauge-vX.Y.Z-windows-x64.zip` 就包含全部程序。

### 方式二：PowerShell 一键安装 / 原地升级（自动建开始菜单图标）

如果你希望自动装到 `%LOCALAPPDATA%\Gauge`、添加开始菜单「Gauge」图标并方便以后随时升级（升级会自动保留你的配置与历史归档），打开 PowerShell 粘贴回车即可（免管理员权限）：

```powershell
irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1 | iex
```

<details>
<summary><b>展开查看：卸载命令、命令行参数与从源码编译</b></summary>

<br />

**卸载命令**（默认保留用户配置；加 `-Purge` 连同配置与注册表一并清除）：

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1))) -Uninstall
```

**常用启动与 CLI 参数**（图形化用户可以直接在悬浮球右键菜单和面板内完成全部操作）：

```powershell
# 桌面悬浮胶囊与系统托盘（默认自动发现全部已安装 Agent）
gauge.exe
gauge.exe --dock top-center --top-auto-hide  # 顶部居中灵动岛，平时缩为顶边细条、碰顶展开
gauge.exe --tray-hover                       # 托盘悬停模式，不占桌面空间
gauge.exe --agents claude,codex,grok         # 仅监控指定来源（或 --agy-only）
gauge.exe --mini --light --cost --redact     # 极简角标 / 浅色纸感 / 费用视图 / 脱敏模式
gauge.exe --demo                             # 零落盘演示模式（不读取本机日志与注册表）

# Antigravity CLI & Claude Code 官方 /statusline 零凭证桥接（Antigravity 也可在面板按 B 一键接入）
agy-statusline.exe --install                 # 接入 Antigravity CLI（写入前自动备份，保护第三方配置）
agy-statusline.exe --provider claude --install  # 接入 Claude Code 官方 rate_limits 状态栏桥接
agy-statusline.exe --provider claude --print-config  # 输出可手动合并至 ~/.claude/settings.json 的片段
agy-statusline.exe --status                  # 查看当前接入状态与底栏风格（pill/bar/compact）

# 原生 Rust 终端 CLI（严格只读；支持表格 / JSON / CSV 导出、计费口径切换与预算退出码）
gauge-cli --today --human
gauge-cli --compact
gauge-cli --cost-mode auto --today           # 费用口径：auto(原生costUSD优先) | calculate(本地重算) | display(仅原生)
gauge-cli --litellm-pricing model_prices_and_context_window.json --view pricing
gauge-cli --view sources --days 7 --human
gauge-cli --budget-daily 30 --budget-weekly 150 --check-budget  # 退出码：0 正常 / 10 预警 / 20 临界
```

**从源码编译**（兼容 Rust GNU + `windres` 与 Rust MSVC + Windows SDK `rc.exe`）：

```powershell
cd rust
cargo test --all-targets
cargo build --release
copy target\release\gauge.exe ..\gauge.exe
copy target\release\gauge-cli.exe ..\gauge-cli.exe
copy target\release\agy-statusline.exe ..\agy-statusline.exe
```

</details>

## 核心亮点

- **4.6 MB 桌面常驻，关掉面板即归还 100% 内存**：常驻悬浮胶囊用纯 CPU-SDF + GDI 渲染（配单条轻量异步后台扫描线程，不阻塞 UI 消息泵；二进制静态导入表不含 `d2d1.dll` / `dwrite.dll`，仅在展开详情面板的独立 `--dashboard-only` 子进程中通过 `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` 按需动态加载），关窗即退出并由系统完全回收图形栈内存。
- **四端 AI 编程 Agent 自动聚合 + 跨端一键续聊**：启动自动发现 **Antigravity（CLI / App / IDE）**、**Claude Code**、**OpenAI Codex CLI** 与 **Grok Build** 日志（兼顾 Gemini CLI 只读兼容），自动归组子代理，选中历史会话按 `Enter` 按来源唤起终端继续（`agy --conversation` / `claude --resume` / `codex resume` / `grok --resume`），并自动识别本机 Windows Terminal Profiles。
- **严格只读纯文本，不锁库、不碰凭证、不注入宿主**：仅打开白名单文本日志，打开句柄后校验 `GetFinalPathNameByHandleW` 拒绝符号链接越界；不访问活跃 SQLite（避免 Windows 锁库影响宿主会话）、不读账号凭证、无网络请求、不改 `app.asar` 也不开 CDP 调试端口。`gauge-cli.exe` 对归档同样采用严格只读模式，与常驻桌面 `gauge.exe` 并发运行零冲突。
- **按 `P` 一键脱敏，截图与导出无侧信道**：一键把会话标题、项目名、会话 ID 与含本机用户名的路径替换成稳定代号，同步覆盖面板、搜索框（仅匹配脱敏后文本，不泄露原关键词）、剪贴板与 CSV/JSON 导出。
- **美元费用双视图（`D`）+ 官方 `/statusline` 零凭证桥接（Antigravity & Claude Code）**：支持读取日志原生 `costUSD` 费用与三种口径（`--cost-mode auto|calculate|display`），内置主流与国产模型单价（含 DeepSeek、Qwen、GLM、Kimi、MiniMax、Doubao）并支持离线导入标准 LiteLLM `model_prices_and_context_window.json` 与 `pricing.json` 热覆盖。通过同一套零凭证、零网络 stdin 状态栏桥接同时接收 Antigravity CLI 与 Claude Code 原生 `rate_limits`（5h / 7d 窗口与重置倒计时），写入前自动备份并保护第三方配置。
- **诚实速度口径，零伪造 TTFT**：统一使用 0.1 s 精度与一致阈值，区分标注 Antigravity **端到端均速（含等待/思考）**与 Claude Code 多块流式 **流式解码均速（扣首字）**，绝不抓包或伪造 TTFT。
- **多锚点顶栏停靠、顶边自动隐藏与按月分片归档**：右键「停靠位置」可一键切到顶部居中（灵动岛）、顶部右上（自动避让窗口关闭按钮）、顶部左上、右下角或左下角，手拖靠近屏幕边缘或顶栏自动磁吸对齐；开启「顶边自动隐藏」后平时缩成 4 px 呼吸细条、鼠标碰顶即展开，也可切 `--tray-hover` 隐入托盘。胶囊同步集成 CPU 波形与内存环，本地归档按月分片存储在 `archive/YYYY-MM.json`（仅脏月份写盘、空闲零写入，旧版单体 `archive.json` 首次启动自动无损拆分并备份为 `archive.json.bak`），在宿主清理旧目录后仍自动回填 `[归档]` 且不重复计数。

## 界面预览

点击任意缩略图可查看原图。详情面板内置六大视图（`1` 概览 · `2` 按天热力图 · `3` 按周/月 · `4`/`B` 模型与单价/预算 · `5` 会话 · `L` 调用记录 · `6` 系统监控），长列表均配备可拖拽滚动条。

<table>
  <tr>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/multi-agent-hub.png" alt="自动聚合 Antigravity、Claude Code、Codex CLI 与 Grok Build 四端日志" width="100%" />
      <br /><sub><b>四端自动聚合</b><br />一屏汇总 Antigravity、Claude Code、Codex 与 Grok</sub>
    </td>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/tray-flyout.png" alt="Windows 11 任务栏托盘悬停浮出胶囊预览" width="100%" />
      <br /><sub><b>托盘悬停模式（<code>--tray-hover</code>）</b><br />固定至任务栏右下角，指针掠过即浮出</sub>
    </td>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/overview-obsidian.png" alt="概览视图 Token 模式（Obsidian）" width="100%" />
      <br /><sub><b>概览与官方配额（<code>1</code>）</b><br />分时堆叠、官方配额池、四维排行与实时硬件负载</sub>
    </td>
  </tr>
  <tr>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/overview-cost.png" alt="概览视图美元费用模式（Obsidian）" width="100%" />
      <br /><sub><b>美元费用视图（<code>D</code>）</b><br />新入 / 缓存读 / 输出成本拆解、省钱统计与预算条</sub>
    </td>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/sessions-paper.png" alt="会话视图实时搜索与一键继续终端（Warm Paper）" width="100%" />
      <br /><sub><b>检索与一键续聊（<code>/</code> · <code>Enter</code>）</b><br />子代理归组、逐轮柱图与跨端终端恢复</sub>
    </td>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/sessions-redacted.png" alt="一键脱敏模式预览（Warm Paper）" width="100%" />
      <br /><sub><b>一键脱敏（<code>P</code>）</b><br />同步覆盖界面、搜索框、剪贴板与 CSV/JSON 导出</sub>
    </td>
  </tr>
</table>

## 组件与实测性能

三个本地组件共享同一套只读解析规则，全程离线运行：

| 组件 | 体积 / 运行环境 | 实测开销 | 用途 |
|---|---|---|---|
| `gauge.exe` | 单文件（Rust） | 零静态 D2D/DWrite IAT · 关窗即 100% 回收面板内存（234 会话常驻 `4.6 MB` / 806 会话 10.5B Tok 常驻 `8.1 MB`） | 桌面胶囊、托盘悬停浮出、六视图详情面板与系统监控 |
| `gauge-cli.exe` | 单文件（Rust） | `--compact` 约 `270–310 ms`（806 会话全量只读）· 零 Python 依赖 | 原生控制台 CLI（兼容 `gauge-cli.cmd`）：表格 / JSON / CSV 导出与预算退出码脚本 |
| `agy-statusline.exe` | `670 KiB` 单文件（Rust） | 端到端 `33–38 ms` · 峰值 RSS `5.3 MB` | 对接 Antigravity CLI 官方 `/statusline` 协议，渲染三栏底栏与配额同步 |

<details>
<summary><b>展开查看：完整实测基准对照表与架构设计</b></summary>

<br />

采集自 Windows 11 真实日常日志（基线对照为 234 会话 / 190 MiB 实测中位数；当前 806 会话 / 10.49B Tokens 实测 `pill_idle_mb=8.1 MB`、`hide_priv_mb=8.2 MB`、`pill_d2d_loaded=false`、`pill_dwrite_loaded=false`）。全量 Rust 单元测试全部通过（0 警告）。

| 指标 | 基线版本 | 当前版本 | 变化 |
|---|---:|---:|---|
| 悬浮球常驻内存 (`pill_idle_mb`) | 20.0 MB | **4.6 MB** | **-77.0% (4.35× 更低)** |
| 展开面板内存 (`dash_open_mb`) | 75.5 MB | **26.9 MB** | **-64.4% (2.81× 更低)** |
| 悬浮球 + 面板总计 (`pill+dash`) | 75.5 MB | **31.5 MB** | **-58.3% (双进程合计)** |
| 关闭面板后常驻 (`hide_priv_mb`) | 36.9 MB | **4.7 MB** | **-87.3% (100% 回收)** |
| 冷扫描 190 MiB 日志 (`cold_scan_ms`) | 259.0 ms | **117.1 ms** | **2.21× 更快** |
| 增量扫描 (`cached_ms`) | 22.82 ms | **9.51 ms** | **2.40× 更快** |
| `agy-statusline.exe` 端到端耗时 | 49.71 ms | **33–38 ms**（含实时 TPS & 缓存率扫描） | **1.4× 更快** |
| 原生 Rust CLI (`gauge-cli.exe`) `--compact` | 594.7 ms (旧 Python) | **~270–310 ms**（806 会话全量，零 Python 依赖） | **原生同步退出码** |

```mermaid
flowchart LR
  Logs["只读日志源 · Antigravity / Claude / Codex / Grok"] --> Pill["常驻悬浮球进程 · gauge.exe (4.6 MB · CPU-SDF + GDI · 异步后台扫描)"]
  Logs --> Dash["按需详情面板 · --dashboard-only (26.9 MB · HwndRenderTarget)"]
  Logs --> SL["状态栏桥接 · agy-statusline.exe (35 ms)"]
  Logs --> CLI["原生控制台 CLI · gauge-cli.exe (严格只读 · 零 D2D)"]
  Pill <-->|"IPC 同步 · 关闭即退出回收 100% 内存"| Dash
  SL -->|"脱敏原子写入 · 多会话防回退"| State["程序同目录状态 · archive / pricing / budget / statusline_state"]
  Pill <--> State
  Dash <--> State
```

四处关键工程取舍：
1. **零图形栈常驻悬浮球 + 独立面板子进程**：悬浮球纯 CPU-SDF 抗锯齿圆角 + 2× 超采样 GDI 灰度文字（配单条异步后台扫描线程避免扫描与归档落盘阻塞 UI；PE 静态 IAT 彻底零 `d2d1.dll` / `dwrite.dll` 导入）。展开面板拉起 `--dashboard-only` 后按需 `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` 加载图形栈（首开约 239 ms），关闭即退出，避免 WARP 线程池在常驻进程滞留 17–27 MB。
2. **面板选用软件 `ID2D1HwndRenderTarget`**：相对早期 `ID2D1DCRenderTarget` 将 WARP 线程从 38–62 压到 17，并避开核显硬件加速额外 26.9 MB 显存映射开销。
3. **流式摘要与按月分片归档**：常驻进程不留历史逐轮记录；面板将 `TurnRecord` 压到 `72 B`（`Copy`），工具名驻留会话 `StrId(u16)` 池，`CallRow` 压到 `12 B`；本地归档按月分片存储在 `archive/YYYY-MM.json`（仅变更月份原子直通落盘、空闲周期零写盘，旧单体 `archive.json` 启动时自动校验迁移并备份为 `archive.json.bak`）。
4. **事件驱动监听与锁屏休眠**：`64 KiB` 缓冲的 `ReadDirectoryChangesW` 监听日志变化；锁屏或息屏时暂停 Token 刷新定时器。

</details>

## 安全与只读边界

Gauge 无任何网络请求，日常统计扫描对所有 Agent 目录严格只读，并逐句柄校验规范路径（`GetFinalPathNameByHandleW`）。程序绝不静默改动 `~/.gemini/antigravity-cli/settings.json`：仅在用户主动点击面板「一键接入」并弹窗确认（或运行 `agy-statusline.exe --install`）时，才会先自动备份为 `settings.json.gauge.bak` 并在保护第三方配置的前提下更新 `statusLine` 字段：

| Agent 家族 | 扫描根目录 | 仅读纯文本白名单 | 严禁触碰（红线） |
|---|---|---|---|
| **Antigravity** (CLI / App / IDE) | `~/.gemini/antigravity{,-cli,-ide}` | `brain/<id>/.system_generated/logs/transcript.jsonl`（缺失回退 `transcript_full.jsonl`）、`annotations/<id>.pbtxt`、`cache/conversation_metadata.json` | `conversations/*.db` 及任何 SQLite 文件 |
| **Claude Code** | `$CLAUDE_CONFIG_DIR` 或 `~/.claude` / `~/.config/claude` | `projects/<proj>/<uuid>.jsonl`、`subagents/agent-*.jsonl`、可选 `sessions-index.json` 与 `agent-*.meta.json` | `settings*.json`、`.credentials.json`、`auth*`、`history.jsonl` |
| **OpenAI Codex CLI** | `$CODEX_HOME` 或 `~/.codex` | `sessions/YYYY/MM/DD/rollout-*.jsonl`、`archived_sessions/rollout-*.jsonl`、可选 `session_index.jsonl` | `*.sqlite*`（含 WAL/SHM）、`auth.json`、`config.toml`、`history.jsonl` |
| **Grok Build** | `$GROK_HOME` 或 `~/.grok` | `sessions/<cwd>/<id>/usage.json`、`summary.json`、`events.jsonl`、可选 `subagents/<id>/meta.json` | `session_search.sqlite`、`worktrees.db`、`auth.json`、`config.toml`、`models_cache.json`、`prompt_history.jsonl` |
| **Gemini CLI** *(兼容)* | `$GEMINI_CLI_HOME` 或 `~/.gemini` | `tmp/<proj>/chats/session-*.{json,jsonl}`、可选 `.project_root` 与 `projects.json` | `oauth_creds.json`、`google_accounts.json`、`jetski-standalone-oauth-token`、`settings.json` |

## 进阶配置与快捷键

<details>
<summary><b>展开查看：六大视图、胶囊定制、官方 <code>/statusline</code> 桥接与恢复终端</b></summary>

<br />

- **六大视图**：`1` 概览（分时/近 7–14 天堆叠柱图、官方额度与同比、模型/项目/工具/来源四维钻取排行、最近活跃会话）；`2` 按天（全量历史近 30 天柱图 + 20 周 × 7 天陶土色阶热力图）；`3` 按周/月（按完整自然周期聚合，周环比与日均）；`4`/`B` 模型（命中率与 tok/s 对比、在线单价表、全源预算与配额桥接）；`5` 会话（子代理归组、`/` 实时检索、活跃时长与 Thinking 占比、逐轮柱图与一键恢复）；`L` 调用记录（倒序平铺全部模型调用的端到端总耗时与 tok/s；不拦截流量，不含 TTFT）；`6` 系统监控（90 秒 CPU 与物理内存折线图、双圆环硬件表、数据源与缓存命中状态）。
- **胶囊停靠与自由组合**：右键「停靠位置」支持 5 个锚点预设（顶部居中灵动岛、顶部右上避让窗口关闭按钮、顶部左上、右下角、左下角）和「顶边自动隐藏（鼠标碰顶展开）」，手动拖拽靠近四角或顶边也会自动磁吸对齐；右键「胶囊显示内容」可任意开关 8 项指标（今日总 Token、估算费用 `$`、官方配额 `Q · AGY`、非缓存增量 `Δ`、缓存命中率 `%`、活跃上下文 `Ctx`、CPU 波形、内存环），支持免提权开机自启（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Gauge`）。
- **官方 `/statusline` 图形化桥接**：从托盘/胶囊右键点击「官方配额桥接 (`/statusline`)…」或面板按 `B`，可一键接入/取消接入 Antigravity CLI，勾选底栏显示指标（`速度 t/s` / `缓存率` / `日费用`），并通过面板实时预览条切换三种风格：`胶囊`（双色比例填充条）、`进度条`（无底色 1/8 精细刻度条）与 `极简`（超窄纯文字，约 30 列）（写入同目录 `statusline_config.json`，后续调整不碰 `~/.gemini`）。配额池支持多会话防回退合并，仅桥接 `agy` 官方余量（标注 `官方实时` / `官方缓存` / `本地估算`），每日/每周美元预算及胶囊、顶栏统计自动汇总全部已发现 Agent。
- **可配置恢复终端**：默认通过 Windows Terminal + PowerShell 7（`pwsh.exe`，缺失回退 Windows PowerShell）启动，加载用户 `$PROFILE` 且退出会话后保留交互 Shell；右键自动展示本机已安装终端与兼容的 Windows Terminal Profiles（过滤 WSL / Azure Cloud Shell），也支持 `terminal.json` 多配置与自定义模板。

</details>

<details>
<summary><b>展开查看：程序同目录状态与配置示例（<code>pricing.json</code> · <code>/statusline</code> · <code>terminal.json</code>）</b></summary>

<br />

所有状态与配置均仅保存在 `gauge.exe` 同目录，绝不写入 `~/.gemini`、`~/.claude`、`~/.codex` 或 `~/.grok`：

- `archive/YYYY-MM.json`：按 Agent 家族隔离、按月分片的轻量轮次归档（仅脏月份写盘，空闲零 I/O；检测到旧版 `archive.json` 时自动校验拆分并备份为 `archive.json.bak`；可用 `--no-archive` 关闭）。
- `budget.json`：全源每日/每周美元预算与预警、临界阈值（可在 `B` 页在线编辑）。
- `statusline_state.json` / `claude_statusline_state.json`：`agy-statusline.exe` 原子写入的脱敏官方配额缓存（分别对应 Antigravity CLI 与 Claude Code，自动剥离工作区路径、会话 ID 与对话正文，多会话同周期自动合并防回退）。
- `statusline_metrics_cache.json`（可选缓存）：`agy-statusline.exe` 使用非阻塞锁原子写入的免 PII 哈希键缓存（仅存 64 位哈希键，不含路径与会话 UUID），缓存 90 秒以上未变动的当日静止日志汇总以加速状态栏刷新。
- `model_prices_and_context_window.json`（可选）：离线放入标准 LiteLLM 价目表文件即可自动合并加载（优先级：`pricing.json` > LiteLLM 离线表 > 内置默认表，全程零网络请求）。
- `statusline_config.json`：终端底栏显示风格（`pill` / `bar` / `compact`）与指标开关（`show_tps` / `show_cache_hit` / `show_today`），在图形面板点选后即时写入本目录。
- `session_meta.json`：会话置顶标记。
- `pricing.json`：自定义模型单价热覆盖（精确模型名优先于前缀匹配，单位 USD / 1M tokens）：
  ```json
  {
    "models": {
      "gemini-4-neon": { "input": 3.0, "cache_read": 0.15, "output": 15.0 },
      "claude-opus-5-5": { "input": 4.0, "cache_read": 0.20, "cache_write": 5.0, "output": 20.0 }
    }
  }
  ```
- **Antigravity CLI `/statusline` 配置片段**（手动合并到 `~/.gemini/antigravity-cli/settings.json`，或在 `agy` TUI 运行 `/statusline C:\path\to\agy-statusline.exe`；Windows 下勿额外包裹双引号）：
  ```json
  {
    "statusLine": {
      "type": "command",
      "command": "C:\\path\\to\\agy-statusline.exe",
      "padding": 0,
      "stack_with_default": false
    }
  }
  ```
- `terminal.json`（可选，占位符 `{dir}` `{exe}` `{arg}` `{cid}` `{title}` `{cmd}` `{pwsh}`）：
  ```json
  {
    "preset": "wt_pwsh",
    "wt_profile": "",
    "wt_settings_path": "",
    "shell_exe": "",
    "wt_new_window": false,
    "keep_shell_open": true,
    "active_profile": "",
    "profiles": [
      { "name": "PowerShell (proxy)", "preset": "wt_pwsh", "wt_profile": "PowerShell (proxy)" },
      { "name": "WezTerm", "preset": "wezterm", "keep_shell_open": true }
    ],
    "custom": {
      "exe": "",
      "args": ["--working-directory", "{dir}", "-e", "{pwsh}", "-NoLogo", "-NoExit", "-Command", "{cmd}"]
    }
  }
  ```

</details>

<details>
<summary><b>展开查看：桌面端完整快捷键</b></summary>

<br />

| 快捷键 | 操作 | 快捷键 | 操作 |
|---|---|---|---|
| `1` – `5` | 切换 概览 / 按天 / 按周 / 模型 / 会话 | `D` | 切换 Token / 美元费用（`Tok \| $`）视图 |
| `L` | 切换到调用记录视图 | `P` | 开启 / 关闭一键脱敏模式 |
| `6` | 切换到系统监控视图 | `T` | 切换总计 / 仅非缓存增量 |
| `B` | 直达「模型 → 预算 / 桥接」 | `Enter` | 在终端恢复当前选中会话 |
| `/` | 聚焦关键词搜索框（会话 / 调用页） | `Ctrl+Shift+C` | 复制选中会话的终端恢复命令 |
| `↑` / `↓` | 切换上一条 / 下一条会话或调用 | `O` | 打开选中会话的工作区目录 |
| `Backspace` | 清除当前钻取筛选条件 | `S` | 置顶 / 取消置顶选中会话 |
| `R` / `F5` | 手动立即刷新数据 | `Ctrl+C` | 复制当前摘要 |
| `Esc` | 退出输入框或关闭详情面板 | — | — |

</details>

## 社区

本项目发布于 [LINUX DO](https://linux.do) 社区，欢迎在社区交流使用体验、反馈问题或提交适配建议。
