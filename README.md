<div align="center">

<img src="rust/assets/app.svg" width="84" height="84" alt="Gauge logo" />

<h1>Gauge</h1>

<p>
  <strong>Windows 本地多 Agent Token 用量、API 费用估算、官方配额与系统负载仪表盘</strong><br />
  直接读取 Antigravity、Claude Code、OpenAI Codex CLI 与 Grok Build 的纯文本日志，悬浮球常驻仅 <strong>4.6 MB</strong>。
</p>

<p>
  <a href="https://github.com/Yanagi42/gauge/releases/latest"><img src="https://img.shields.io/github/v/release/Yanagi42/gauge?style=flat-square&color=D96B2C&label=Release" alt="Latest Release" /></a>
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011-1B1B20?style=flat-square" alt="Windows 10/11" />
  <img src="https://img.shields.io/badge/Core-Rust%20%2B%20Direct2D-D96B2C?style=flat-square" alt="Rust + Direct2D" />
  <img src="https://img.shields.io/badge/Idle%20RAM-4.6%20MB-4A8768?style=flat-square" alt="Idle RAM 4.6 MB" />
  <img src="https://img.shields.io/badge/Access-Read--Only%20%C2%B7%20No%20SQLite-5C7992?style=flat-square" alt="Read-Only, No SQLite" />
  <img src="https://img.shields.io/badge/CLI-Python%20Stdlib%20Only-1B1B20?style=flat-square" alt="Python Stdlib Only" />
</p>

<p>
  <a href="#界面预览">界面预览</a> ·
  <a href="#实测性能">实测性能</a> ·
  <a href="#架构设计">架构设计</a> ·
  <a href="#核心功能">核心功能</a> ·
  <a href="#安全与只读边界">安全与只读边界</a> ·
  <a href="#快速开始">快速开始</a>
</p>

<br />

<img src="docs/assets/hero-themes.png" alt="Gauge 暖炭黑 Obsidian 与浅色纸感 Warm Paper 双主题对比" width="100%" />

<sub>内置暖炭黑（Obsidian）与浅色纸感（Warm Paper）双主题，支持一键切换并同步 Win11 标题栏与桌面悬浮胶囊。</sub>

</div>

<br />

## 组件一览

Gauge 由三个共享同一套只读解析规则的本地程序组成，全部离线运行，单机直接可用：

| 组件 | 体积 / 运行环境 | 实测开销 | 用途 |
|---|---|---|---|
| `gauge.exe` | `2.43 MiB` 单文件（Rust） | 悬浮球常驻 `4.6 MB` · 展开 `26.9 MB` | 右下角抗锯齿胶囊、系统托盘、六视图详情面板与系统负载监控 |
| `agy-statusline.exe` | `519 KiB` 单文件（Rust） | 冷启动中位数 `27 ms` · 峰值 RSS `5.3 MB` | 对接 Antigravity CLI 官方 `/statusline` 协议，同步剩余配额与重置倒计时 |
| `gauge_stats.py` | Python 标准库（无第三方依赖） | `--compact` `374 ms` · 全量 `1.70 s` | 终端表格、单行摘要、JSON / CSV 导出与脚本化预算退出码检查 |

<p align="center">
  <img src="docs/assets/multi-agent-hub.png" alt="自动聚合 Antigravity、Claude Code、Codex CLI 与 Grok Build 四端日志" width="100%" />
</p>

## 界面预览

### 悬浮胶囊与托盘悬停模式

右下角胶囊采用逐像素透明抗锯齿绘制，不占任务栏也不抢焦点，支持跨屏拖拽记忆与全屏应用自动避让。切换到**托盘悬停模式**（`--tray-hover`）后，胶囊不再常占桌面空间，Gauge 会自动将托盘图标固定在任务栏右下角，指针掠过即在任务栏上方浮出实时状态；切回常驻模式时自动收回折叠区。

<p align="center">
  <img src="docs/assets/tray-flyout.png" alt="Windows 11 任务栏托盘悬停浮出胶囊预览" width="100%" />
</p>

### Token 与美元费用双视图（快捷键 `D`）

按 `D` 随时在 Token 数量与 API 估算费用（USD）之间切换。费用模式下，分时/按日/按周柱图与逐轮剖析全部按缓存读、新输入、输出拆解堆叠，同时实时汇总缓存命中省下的美元金额。

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/assets/overview-obsidian.png" alt="概览视图 Token 模式（Obsidian）" width="100%" />
      <br /><sub><b>Token 视图</b>：今日分时堆叠、官方配额池、四源占比与最近会话</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/assets/overview-cost.png" alt="概览视图美元费用模式（Obsidian）" width="100%" />
      <br /><sub><b>费用视图（D）</b>：美元成本拆解、全源预算进度与缓存节省金额</sub>
    </td>
  </tr>
</table>

### 跨端实时检索、一键续聊与一键脱敏（快捷键 `/` · `P`）

会话页自动归组同 Agent 家族的子代理会话，支持按标题、项目、模型、工具名与来源别名（如 `claude`、`codex`、`grok`、`agy`）实时检索，选中即可一键在终端恢复会话。截图或导出前按 `P` 进入脱敏模式，标题、项目名、会话 ID 与含本机用户名的路径会替换为稳定代号，且搜索框不会通过匹配原敏感词泄露信息。

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/assets/sessions-paper.png" alt="会话视图实时搜索与一键继续终端（Warm Paper）" width="100%" />
      <br /><sub><b>会话检索与恢复（/）</b>：子会话归组、逐轮费用柱图与一键继续</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/assets/sessions-redacted.png" alt="一键脱敏模式预览（Warm Paper）" width="100%" />
      <br /><sub><b>一键脱敏（P）</b>：同步覆盖界面、搜索框、剪贴板与 CSV / JSON 导出</sub>
    </td>
  </tr>
</table>

## 实测性能

以下数据在同一台 Windows 11 机器上针对真实日常日志采集（234 个会话、约 2.28 万回合、55.9 亿 Tokens、239 个活跃 transcript 文件共 `190 MiB`、`archive.json` `3.66 MiB`，均为 5 次连续实测中位数）：

### 桌面版与状态栏（Rust）

| 指标 | 基线版本 | 当前版本 | 变化 |
|---|---:|---:|---|
| 悬浮球常驻内存 (`pill_idle_mb`) | 20.0 MB | **4.6 MB** | **-77.0% (4.35× 更低)** |
| 展开面板内存 (`dash_open_mb`) | 75.5 MB | **26.9 MB** | **-64.4% (2.81× 更低)** |
| 悬浮球 + 面板总计 (`pill+dash`) | 75.5 MB | **31.5 MB** | **-58.3% (双进程合计)** |
| 关闭面板后常驻 (`hide_priv_mb`) | 36.9 MB | **4.7 MB** | **-87.3% (100% 系统回收)** |
| 浅色主题 (`pill / dash / hide`) | 19.1 / 80.1 / 36.8 MB | **4.8 / 25.6 / 5.0 MB** | 合计低至 **30.4 MB** |
| 冷扫描 190 MiB 日志 (`cold_scan_ms`) | 259.0 ms | **117.1 ms** | **2.21× 更快** |
| 增量扫描 (`cached_ms`) | 22.82 ms | **9.51 ms** | **2.40× 更快** |
| `agy-statusline.exe` 端到端耗时 | 49.71 ms | **26.98 ms**（p95 `37.58 ms`） | **1.84× 更快** |
| 可执行文件体积 (`gauge` / `statusline`) | 2.09 MiB / 489.5 KiB | **2.43 MiB / 519.0 KiB** | 全局 `opt-level = "s"` + 3 热点库 `= 3` |

### Python 命令行版（`gauge_stats.py`，Python 3.14）

| 命令模式 | 基线耗时 | 当前耗时 | 峰值 RSS | 提速 |
|---|---:|---:|---:|---|
| `--compact` | 594.7 ms | **373.7 ms** | 38.0 MB | **1.59×** |
| `--today --human` | 651.4 ms | **401.9 ms** | 38.3 MB | **1.62×** |
| `--days 7 --human` | 2744.6 ms | **1684.3 ms** | 39.7 MB | **1.63×** |
| `--view all --human` | 2735.9 ms | **1701.8 ms** | 40.0 MB | **1.61×** |
| `--format json` | 2658.6 ms | **1672.8 ms** | 39.9 MB | **1.59×** |

所有 6 组输出模式均通过与基线严格 0-diff 校验；Rust 单元测试 `140/140`（0 警告）与 Python 单元测试 `29/29`（含 AST 只读审计）全部通过。

## 架构设计

```mermaid
flowchart LR
  Logs["只读日志源 · Antigravity / Claude / Codex / Grok"] --> Pill["常驻悬浮球进程 · gauge.exe (4.6 MB · CPU-SDF + GDI · 4 线程)"]
  Logs --> Dash["按需详情面板 · --dashboard-only (26.9 MB · HwndRenderTarget)"]
  Logs --> SL["状态栏桥接 · agy-statusline.exe (27 ms)"]
  Logs --> CLI["零依赖 CLI · gauge_stats.py (AST 只读校验)"]
  Pill <-->|"IPC 同步 · 关闭即退出回收 100% 内存"| Dash
  SL -->|"脱敏原子写入"| State["程序同目录状态 · archive / pricing / budget / statusline_state"]
  Pill <--> State
  Dash <--> State
```

围绕“长时间常驻桌面尽量低占用”这个目标，桌面版做了四处关键工程取舍：

1. **零图形栈常驻悬浮球 + 独立面板子进程**：悬浮球进程使用纯 CPU-SDF 抗锯齿圆角与 2× 超采样 GDI 灰度文字渲染，全程不初始化 Direct2D、DirectWrite 或 WARP（运行时实测仅加载 33 个系统模块、恒定 4 个线程）。点击展开面板时拉起独立的 `--dashboard-only` 子进程，并行完成窗口初始化与日志扫描（首次展开约 `239 ms`）；关闭面板时子进程直接退出，由 Windows 100% 回收图形栈与堆内存，避免 WARP 线程池在常驻进程内滞留 17–27 MB。
2. **面板选用软件 `ID2D1HwndRenderTarget`**：相对早期的 `ID2D1DCRenderTarget`，将面板 WARP 线程从 38–62 个压到 17 个；同机实测也证明核显硬件加速模式反而会多占 `26.9 MB` 显存映射且首帧更慢，因此保持软件渲染目标更轻量。
3. **流式摘要扫描与紧凑数据结构**：常驻进程仅做流式汇总，不把历史两万多条逐轮记录留驻堆中；面板全量扫描时，`TurnRecord` 压缩到 `72 B`（`Copy`、无需 Drop），工具名通过全局 `StrId(u16)` 驻留于会话扁平 `tool_pool`（活跃堆分配从约 2.8 万次降到 8,329 次），调用记录行 `CallRow` 压到 `12 B` 并在离开页签时立刻释放缓存。`archive.json` 刷盘采用字节区间流式透传，残余堆增长为 `0 MB`。
4. **事件驱动监听与锁屏休眠**：日志目录监听使用 `16 KiB` 缓冲的 `ReadDirectoryChangesW`；系统锁屏或息屏时暂停 Token 刷新定时器，减少后台唤醒。

## 核心功能

### 多 Agent 自动发现与轻量归档

- 启动即自动发现并汇总本机已安装的 **Antigravity（CLI / App / IDE）**、**Claude Code**、**OpenAI Codex CLI** 与 **Grok Build** 日志（同时保留对 Gemini CLI 企业版 / API Key 及历史日志的只读兼容），也可通过 `--agy-only` 或 `--agents claude,codex,grok` 指定范围。
- 仅存在 Antigravity 日志时界面保持简洁（仅区分 `[App]` / `[IDE]`）；检测到多个 Agent 时，在会话表、调用记录与托盘快捷菜单中自动带上单色来源前缀 `[AGY]` / `[App]` / `[IDE]` / `[Claude]` / `[Codex]` / `[Grok]`。
- 扫描结果会自动以轻量轮次摘要持久化到程序同目录 `archive.json`（按 Agent 家族隔离键值）。历史日志目录被清理后自动回填并标示 `[归档]`，活文件始终优先覆盖、不重复计数（可用 `--no-archive` 关闭）。

### 六大视图与交互细节

| 视图 | 快捷键 | 主要内容 |
|---|---|---|
| **概览** | `1` | 智能趋势柱图（今日分时 / 多日近 7–14 天）、官方额度与本周同比切换、模型 / 项目 / 工具 / 来源四维排行（点击任意柱体或条目直接钻取）、最近活跃会话表 |
| **按天** | `2` | 始终基于全量历史展示；内置「按天柱图 / 活跃热力图」切换，含近 30 天柱图、20 周 × 7 天陶土色阶日历热力图与全量每日明细表，点击任意日期格直接钻取 |
| **按周** | `3` | 基于完整自然周期聚合（避免窄范围截断首尾周），支持「按周 (ISO) / 按月」切换，展示周环比、活跃天、日均与估算费用 |
| **模型** | `4` / `B` | 「缓存对比 / 单价表 ($) / 预算与桥接」三合一：横向对比命中率与输出速度（tok/s）、在线编辑模型单价、配置全源预算阈值与查看 Antigravity 配额池 |
| **会话** | `5` | 自动按同 Agent 家族归组子代理（`归组 / 独立`），内置 `/` 实时关键词搜索，底部剖析卡展示有效活跃时长、Thinking 占比、高频工具、逐轮柱图与一键恢复 |
| **调用记录** | `L` | 按时间倒序平铺全部带 Token 计数的模型调用，展示端到端总耗时 / tok/s、Token 拆解、命中率与费用（不拦截流量，不含 TTFT；无耗时记录的日志显示为 `-`） |
| **系统监控** | `6` | 90 秒 CPU 与物理内存渐变折线图（悬停回看）、双圆环硬件表、全部活跃只读来源目录及增量缓存命中状态 |

- **全视图可拖拽垂直滚动条**：会话、调用及按天 / 按周 / 模型 / 价格等长列表均配备统一右侧垂直滚动条，支持指针按住滑块精确拖拽与点击轨道快速跳转，松手不误触行点击。
- **自定义日期与原生导出**：支持 `今日` / `7天` / `30天` / `全部` / `自定义`（`YYYY-MM-DD`）；顶栏「导出」支持保存完整 JSON 快照（含 `by_agent`）、会话列表 CSV（UTF-8 BOM）、调用记录 CSV、每日汇总 CSV 或复制 `/statusline` 配置片段。
- **胶囊自由定制**：右键「胶囊显示内容」支持自由组合 8 项指标（今日总 Token、今日估算费用 `$`、官方配额 `Q · AGY`、非缓存增量 `Δ`、缓存命中率 `%`、活跃上下文 `Ctx`、CPU 波形、内存环），并支持免提权开机自启（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Gauge`）。

### 跨 Agent 终端恢复与置顶管理

- 在会话详情顶栏、会话右键菜单或托盘「最近会话」中可一键继续终端会话或复制恢复命令，按来源自动分派：
  - Antigravity CLI：`agy --conversation <id>`
  - Claude Code：`claude --resume <id>`
  - OpenAI Codex CLI：`codex resume <id>`
  - Grok Build：`grok --resume <id>`（同时兼容 `gemini --resume <id>`）
- 自动解析 `.exe` / `.cmd` / `.bat`（兼容 npm `.cmd` shim）并做会话 ID 白名单校验；子会话自动关联父会话，桌面 App / IDE 与归档会话给出明确原因提示；置顶状态保存在同目录 `session_meta.json`，不影响统计汇总。
- **可配置恢复终端**：默认通过 **Windows Terminal + PowerShell 7（`pwsh.exe`）** 启动（未安装时自动回退 Windows PowerShell），加载用户 `$PROFILE` 且退出会话后保留交互 Shell。右键「恢复终端」仅显示本机实际已安装的终端预设，并自动只读发现本机兼容的 Windows Terminal Profiles（过滤 WSL / Azure Cloud Shell，标注默认、管理员及非 PowerShell 仅外观环境 Profile），也可通过 `terminal.json` 定义多套可一键切换的命名 `profiles` 与自定义终端模板。

### 官方 `/statusline` 桥接与全源预算预警

- **边界清晰**：`/statusline` 仅用于桥接 **Antigravity CLI（`agy`）** 官方剩余配额池与重置倒计时；而每日 / 每周美元预算以及胶囊与顶栏统计会自动汇总全部已发现 Agent。
- 接入 `agy-statusline.exe` 后，桌面版自动热读本地 `statusline_state.json`，界面明确标注数据来源（`官方实时` / `官方缓存` / `本地估算`）。
- 在「模型 → 预算 / 桥接」（`B`）中可设定每日 / 每周美元预算与预警、临界阈值（存入 `budget.json`）；触发阈值或官方配额偏低时，胶囊与托盘图标自动切换警示色并按去重窗口发送系统通知。

## 安全与只读边界

Gauge 对所有本地 Agent 数据目录坚持**只读访问、单次句柄打开后校验规范路径边界（`GetFinalPathNameByHandleW` / `nt._getfinalpathname`）、拒绝符号链接越界**，全程无网络请求，也绝不读取账号凭证或活跃 SQLite 数据库：

| Agent 家族 | 扫描根目录 | 仅读纯文本白名单 | 严禁触碰（红线） |
|---|---|---|---|
| **Antigravity** (CLI / App / IDE) | `~/.gemini/antigravity{,-cli,-ide}` | `brain/<id>/.system_generated/logs/transcript.jsonl`（缺失回退 `transcript_full.jsonl`）、`annotations/<id>.pbtxt`、`cache/conversation_metadata.json` | `conversations/*.db` 及任何 SQLite 文件 |
| **Claude Code** | `$CLAUDE_CONFIG_DIR` 或 `~/.claude` / `~/.config/claude` | `projects/<proj>/<uuid>.jsonl`、`subagents/agent-*.jsonl`、可选 `sessions-index.json` 与 `agent-*.meta.json` | `settings*.json`、`.credentials.json`、`auth*`、`history.jsonl` |
| **OpenAI Codex CLI** | `$CODEX_HOME` 或 `~/.codex` | `sessions/YYYY/MM/DD/rollout-*.jsonl`、`archived_sessions/rollout-*.jsonl`、可选 `session_index.jsonl` | `*.sqlite*`（含 WAL/SHM）、`auth.json`、`config.toml`、`history.jsonl` |
| **Grok Build** | `$GROK_HOME` 或 `~/.grok` | `sessions/<cwd>/<id>/usage.json`、`summary.json`、`events.jsonl`、可选 `subagents/<id>/meta.json` | `session_search.sqlite`、`worktrees.db`、`auth.json`、`config.toml`、`models_cache.json`、`prompt_history.jsonl` |
| **Gemini CLI** *(兼容)* | `$GEMINI_CLI_HOME` 或 `~/.gemini` | `tmp/<proj>/chats/session-*.{json,jsonl}`、可选 `.project_root` 与 `projects.json` | `oauth_creds.json`、`google_accounts.json`、`jetski-standalone-oauth-token`、`settings.json` |

Python CLI（`gauge_stats.py`）通过 `test_gauge_stats.py` 中的 AST 静态检查强制验证源码无写文件调用、无 `sqlite3` 导入且无网络模块导入。

<details>
<summary><b>展开查看：程序同目录状态与配置文件说明（/statusline · pricing.json · terminal.json）</b></summary>

<br />

所有本地状态与自定义配置均仅读写于 `gauge.exe` 同目录，绝不写入 `~/.gemini`、`~/.claude`、`~/.codex` 或 `~/.grok`：

- `archive.json`：历史轮次轻量归档（可用 `--no-archive` 禁用）。
- `budget.json`：全源每日 / 每周美元预算与预警、临界百分比（可在「模型 → 预算 / 桥接」在线编辑）。
- `statusline_state.json`：由 `agy-statusline.exe` 原子写入的 Antigravity 官方配额脱敏缓存（自动剥离工作区路径、会话 ID 与对话正文）。
- `session_meta.json`：会话置顶标记。
- `pricing.json`：自定义模型单价热覆盖（可在「模型 → 单价表」在线编辑，精确模型名优先于前缀匹配，单位 USD / 1M tokens）：
  ```json
  {
    "models": {
      "gemini-4-neon": { "input": 3.0, "cache_read": 0.15, "output": 15.0 },
      "claude-opus-5-5": { "input": 4.0, "cache_read": 0.20, "cache_write": 5.0, "output": 20.0 }
    }
  }
  ```
- **Antigravity CLI `/statusline` 配置片段**（通过面板「复制 `/statusline` 配置」或 `.\agy-statusline.cmd --print-config` 生成后手动合并到 `~/.gemini/antigravity-cli/settings.json`，Gauge 不会自动改写该文件）：
  ```json
  {
    "statusLine": {
      "type": "command",
      "command": "\"C:\\path\\to\\agy-statusline.exe\"",
      "stack_with_default": false
    }
  }
  ```
- `terminal.json`（可选，右键「恢复终端 → 打开 / 生成 terminal.json...」创建；支持 `wt_profile`、自定义 `wt_settings_path`、显式覆写 `shell_exe`、多套命名 `profiles` 以及 `custom` 模板占位符 `{dir}` `{exe}` `{arg}` `{cid}` `{title}` `{cmd}` `{pwsh}`）：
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

## 快速开始

### 一行安装（推荐，Windows 10 / 11 x64，免管理员权限）

```powershell
irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1 | iex
```

脚本会自动从 [GitHub Releases](https://github.com/Yanagi42/gauge/releases/latest) 下载最新版本、核验 `SHA256SUMS.txt`、安装到 `%LOCALAPPDATA%\Gauge`（升级时保留已有配置与归档 JSON）、加入用户 `PATH` 并创建开始菜单快捷方式 `Gauge`。如需卸载：

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1))) -Uninstall
```

也可以直接前往 [GitHub Releases](https://github.com/Yanagi42/gauge/releases/latest) 手动下载 `gauge-v*-windows-x64.zip` 解压到任意目录双击 `gauge.exe` 运行（仅依赖 Windows 系统自带 DLL，无需额外运行时）。由于未购买商业代码签名证书，手动下载后首次双击若遇到 Windows SmartScreen 提示，点击「更多信息 → 仍要运行」即可，或使用上方 `install.ps1` / 从源码自行编译。

### 从源码编译（Rust GNU 工具链 + MinGW `windres`）

```powershell
cd rust
cargo test --all-targets
cargo build --release
copy target\release\gauge.exe ..\gauge.exe
copy target\release\agy-statusline.exe ..\agy-statusline.exe
```

### 运行桌面版与状态栏

```powershell
# 启动桌面悬浮胶囊与系统托盘（默认自动发现全部已安装 Agent）
.\gauge.exe

# 按来源过滤或指定单个目录
.\gauge.exe --agy-only
.\gauge.exe --agents claude,codex,grok
.\gauge.exe --data-dir "$env:USERPROFILE\.gemini\antigravity-cli"

# 常用启动选项：托盘悬停 / 极简角标 / 浅色纸感 / 费用视图 / 脱敏模式 / 禁用归档 / 副屏 / 单价表
.\gauge.exe --tray-hover
.\gauge.exe --mini --light --cost --redact
.\gauge.exe --no-archive --monitor 1 --pricing .\pricing.json

# 生成 Antigravity CLI 官方 /statusline 配置片段
.\agy-statusline.cmd --print-config
```

### 运行 Python 零依赖命令行版

```powershell
# 可直接使用 python gauge_stats.py 或 .\gauge-cli.cmd
python gauge_stats.py --today --human
python gauge_stats.py --view sources --human
python gauge_stats.py --agy-only --today --human
python gauge_stats.py --agent claude,codex,grok --days 7 --human
python gauge_stats.py --compact
python gauge_stats.py --view tools --days 7
python gauge_stats.py --view weekly --sort cost --human
python gauge_stats.py --view all --redact
python gauge_stats.py --format json --redact

# 脚本化全源预算检查（退出码：0 正常 / 10 预警 / 20 临界）
python gauge_stats.py --budget-daily 30 --budget-weekly 150 --check-budget
```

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
