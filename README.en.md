<div align="center">

<img src="rust/assets/app.svg" width="76" height="76" alt="Gauge logo" />

<h1>Gauge</h1>

<p>
  <strong>Native Windows token, API cost, quota &amp; system monitor for AI coding agents.</strong><br />
  Parses local plain-text logs from Antigravity, Claude Code, OpenAI Codex CLI, and Grok Build at <strong>4.6 MB</strong> idle RAM.
</p>

<p>
  <a href="https://github.com/Yanagi42/gauge/releases/latest"><img src="https://img.shields.io/badge/⬇_Download_Latest_Windows_Portable_ZIP-Latest_Release-D96B2C?style=for-the-badge" alt="Download Latest Windows Portable ZIP" /></a>
</p>

<p>
  <a href="https://github.com/Yanagi42/gauge/releases/latest"><img src="https://img.shields.io/github/v/release/Yanagi42/gauge?style=flat-square&color=D96B2C&label=Release" alt="Latest Release" /></a>
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-1B1B20?style=flat-square" alt="Windows 10/11 x64" />
  <img src="https://img.shields.io/badge/Rust%20%2B%20Direct2D-4.6%20MB%20Idle-4A8768?style=flat-square" alt="Rust + Direct2D, 4.6 MB Idle" />
  <img src="https://img.shields.io/badge/Access-Read--Only%20%C2%B7%20No%20SQLite-5C7992?style=flat-square" alt="Read-Only, No SQLite" />
  <img src="https://img.shields.io/badge/CLI-Native%20Rust%20gauge--cli-1B1B20?style=flat-square" alt="Native Rust gauge-cli" />
  <a href="https://linux.do"><img src="https://img.shields.io/badge/LINUX%20DO-Community-D96B2C?style=flat-square" alt="LINUX DO Community" /></a>
</p>

<p>
  <a href="README.md">简体中文</a> · <strong>English</strong>
</p>

<p>
  <a href="#download--install">Download</a> ·
  <a href="#why-gauge">Why Gauge</a> ·
  <a href="#preview">Preview</a> ·
  <a href="#components--benchmarks">Benchmarks</a> ·
  <a href="#read-only-boundary">Security</a> ·
  <a href="#configuration--shortcuts">Docs</a>
</p>

<br />

<img src="docs/assets/hero-themes.png" alt="Gauge Obsidian dark and Warm Paper light themes" width="96%" />

<sub>Obsidian dark and Warm Paper light themes, synchronized across the desktop capsule, panel, and Windows 11 titlebar.</sub>

</div>

<br />

> [!NOTE]
> **UI Language**: The Windows desktop GUI (capsule, tray menu, and dashboard panels) is currently in **Simplified Chinese (`简体中文`)**. All CLI flags, JSON/CSV field names, and `gauge-cli` reports are in English.

## Download & Install

### Option 1: Portable ZIP (recommended, zero terminal needed)

1. **Download this single file** 👉 Open **[GitHub Releases (Latest)](https://github.com/Yanagi42/gauge/releases/latest)** and download **`gauge-vX.Y.Z-windows-x64.zip`** (~1.6 MB).
2. Extract to any folder and double-click **`gauge.exe`** (uses built-in Windows DLLs only; no runtime install required). Want to preview on a fresh machine with no agent logs yet? Run `gauge.exe --demo` for a strictly zero-disk showcase.
3. If Windows SmartScreen warns on first launch, click **More info → Run anyway** (unsigned open-source build).

> [!NOTE]
> On the [Releases page](https://github.com/Yanagi42/gauge/releases/latest), `Source code` archives and standalone `.exe` files are optional—regular users only need the portable `gauge-vX.Y.Z-windows-x64.zip` archive.

### Option 2: One-line PowerShell install / upgrade (Start Menu shortcut + PATH, no admin)

```powershell
irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1 | iex
```

Downloads the latest release, verifies `SHA256SUMS.txt`, installs to `%LOCALAPPDATA%\Gauge` (preserving existing configs & archive JSON on upgrades), adds it to user `PATH`, and creates a `Gauge` Start Menu shortcut.

<details>
<summary><b>Uninstall, CLI flags &amp; build from source</b></summary>

<br />

**Uninstall** (keeps user configs by default; add `-Purge` to remove everything):

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/Yanagi42/gauge/main/install.ps1))) -Uninstall
```

**Common CLI usage**:

```powershell
# Desktop capsule + tray (auto-discovers all installed agents)
gauge.exe
gauge.exe --dock top-center --top-auto-hide  # Top-center island, collapses to a slim hover strip
gauge.exe --tray-hover                       # Show capsule only when hovering the tray icon
gauge.exe --agents claude,codex,grok         # Filter specific agents (or --agy-only)
gauge.exe --mini --light --cost --redact     # Compact, Warm Paper, USD view, redacted
gauge.exe --demo                             # Zero-disk demo mode (synthetic multi-agent showcase)

# Zero-credential /statusline bridge for Antigravity CLI & Claude Code
agy-statusline.exe --install                 # Connect Antigravity CLI (backs up settings.json; guards third-party configs)
agy-statusline.exe --provider claude --install  # Connect Claude Code native rate_limits statusLine bridge
agy-statusline.exe --provider claude --print-config  # Print ~/.claude/settings.json snippet for manual merge
agy-statusline.exe --status                  # Inspect bridge status & active style (pill/bar/compact)

# Native Rust CLI (strictly read-only; tables, JSON/CSV exports, cost modes & budget exit codes)
gauge-cli --today --human
gauge-cli --compact
gauge-cli --cost-mode auto --today           # Cost modes: auto (native costUSD first) | calculate | display
gauge-cli --litellm-pricing model_prices_and_context_window.json --view pricing
gauge-cli --view sources --days 7 --human
gauge-cli --budget-daily 30 --budget-weekly 150 --check-budget  # exit: 0 ok / 10 warn / 20 crit
```

**Build from source** (supports both Rust GNU + `windres` and Rust MSVC + Windows SDK `rc.exe`):

```powershell
cd rust
cargo test --all-targets
cargo build --release
copy target\release\gauge.exe ..\gauge.exe
copy target\release\gauge-cli.exe ..\gauge-cli.exe
copy target\release\agy-statusline.exe ..\agy-statusline.exe
```

</details>

## Why Gauge

- **4.6 MB resident RAM with zero static D2D/DWrite imports**: The floating capsule draws on a CPU-SDF + GDI surface (with a single lightweight async background scan worker so scanning never blocks the UI pump; `d2d1.dll` and `dwrite.dll` are absent from the binary's static PE import table and loaded lazily via `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` only inside `--dashboard-only`). Closing the dashboard exits the child process and returns 100% of graphics memory to Windows.
- **Four coding agents aggregated in one place + one-key terminal resume**: Auto-discovers **Antigravity (CLI / App / IDE)**, **Claude Code**, **OpenAI Codex CLI**, and **Grok Build** (plus read-only Gemini CLI compatibility). Groups subagent trees automatically and resumes any CLI session via `Enter` (`agy --conversation`, `claude --resume`, `codex resume`, `grok --resume`), with automatic Windows Terminal profile discovery.
- **Strict read-only plain-text access**: Opens only whitelisted JSONL/text logs and verifies canonical handle paths via `GetFinalPathNameByHandleW` against symlink escape. Never opens live SQLite databases (avoiding Windows lock contention on active agent sessions), reads credentials, makes network calls, or injects into host `app.asar` / CDP ports. `gauge-cli.exe` also enforces strictly read-only archive access so it runs safely alongside desktop `gauge.exe`.
- **Side-channel-safe redaction (`P`)**: Press `P` before sharing screenshots or exports to replace titles, projects, session IDs, and username-bearing paths with stable aliases across the UI, live search box (matching only redacted text), clipboard, and CSV/JSON exports.
- **Dual Token / USD cost view (`D`) + zero-credential `/statusline` bridge (Antigravity & Claude Code)**: Reads native log `costUSD` fields with `ccusage`-compatible `--cost-mode` (`auto` / `calculate` / `display`), ships built-in rates for major global & Chinese models (DeepSeek, Qwen, GLM, Kimi, MiniMax, Doubao), and supports offline import of standard LiteLLM `model_prices_and_context_window.json` merged with `pricing.json`. The same zero-credential, zero-network stdin bridge syncs official rolling quotas (`5h` / `7d` remaining % and reset countdowns) from both Antigravity CLI and Claude Code (`--provider claude`), with backup and third-party config protection.
- **Honest TPS accounting (zero fabricated TTFT)**: Uses unified 0.1 s precision and thresholds, clearly distinguishing Antigravity end-to-end throughput (prefill + thinking included) from Claude Code multi-chunk streaming decode speed (TTFT deducted).
- **Flexible top-bar / edge docking, tray-hover & monthly sharded local archive**: Right-click *Dock position* to snap to Top Center (island style), Top Right (clears window buttons), Top Left, Bottom Right, or Bottom Left, or drag near any edge for magnetic snapping. Turn on **Top-edge auto-hide** to collapse into a slim 4 px hover strip, or use `--tray-hover` to pop out from the taskbar tray. Tracks live CPU/RAM and keeps compact turn summaries in monthly shards (`archive/YYYY-MM.json`, dirty-month-only writes with zero idle disk I/O; legacy monolithic `archive.json` migrates automatically with verification and backup to `archive.json.bak`) so wiped upstream folders remain searchable without double-counting.

## Preview

Click any screenshot to inspect full resolution. The dashboard covers 6 views (`1` Overview, `2` Daily & Heatmap, `3` Weekly/Monthly, `4`/`B` Models & Pricing/Budget, `5` Sessions, `L` Call Log, `6` System Monitor), all with draggable scrollbars.

<table>
  <tr>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/multi-agent-hub.png" alt="Multi-agent aggregation across Antigravity, Claude Code, Codex CLI, and Grok Build" width="100%" />
      <br /><sub><b>Multi-Agent Hub</b><br />Auto-aggregates Antigravity, Claude Code, Codex CLI &amp; Grok Build</sub>
    </td>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/tray-flyout.png" alt="Windows 11 tray-hover floating capsule" width="100%" />
      <br /><sub><b>Tray-Hover Mode (<code>--tray-hover</code>)</b><br />Pins to the taskbar and floats out on hover at 4.6 MB idle</sub>
    </td>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/overview-obsidian.png" alt="Overview tab in Obsidian dark theme" width="100%" />
      <br /><sub><b>Overview &amp; Quotas (<code>1</code>)</b><br />Hourly stacks, official pools, 4-way rankings &amp; live CPU/RAM</sub>
    </td>
  </tr>
  <tr>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/overview-cost.png" alt="USD cost breakdown view" width="100%" />
      <br /><sub><b>USD Cost View (<code>D</code>)</b><br />Input / cache-read / output spend, savings &amp; budget bars</sub>
    </td>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/sessions-paper.png" alt="Session search and one-key resume in Warm Paper theme" width="100%" />
      <br /><sub><b>Search &amp; Resume (<code>/</code> · <code>Enter</code>)</b><br />Subagent grouping, per-turn cost bars &amp; terminal resume</sub>
    </td>
    <td width="33.3%" align="center" valign="top">
      <img src="docs/assets/sessions-redacted.png" alt="One-key privacy redaction mode" width="100%" />
      <br /><sub><b>One-Key Redaction (<code>P</code>)</b><br />Masks UI, search box, clipboard &amp; CSV/JSON exports together</sub>
    </td>
  </tr>
</table>

## Components & Benchmarks

Three local tools share the exact same read-only parsing rules and run completely offline:

| Binary | Size / Runtime | Measured Footprint | Role |
|---|---|---|---|
| `gauge.exe` | single binary (Rust) | Zero static D2D/DWrite IAT · 100% panel RAM reclaimed (`4.6 MB` idle on 234 sessions / `8.1 MB` on 806 sessions & 10.5B tokens) | Floating capsule, tray-hover flyout, 6-view dashboard & system load |
| `gauge-cli.exe` | single binary (Rust) | ~`270–310 ms` `--compact` across 806 sessions · zero Python runtime | Native console CLI (via `gauge-cli.cmd`): tables, JSON/CSV exports & budget exit codes |
| `agy-statusline.exe` | `670 KiB` single binary (Rust) | `33–38 ms` end-to-end · `5.3 MB` peak RSS | Official Antigravity CLI `/statusline` 3-column bar & quota bridge |

<details>
<summary><b>Full benchmark breakdown &amp; architecture diagram</b></summary>

<br />

Measured on Windows 11 against real daily logs (baseline comparison on 234 sessions / 190 MiB logs; verified on 806 sessions / 10.49B tokens with `pill_idle_mb=8.1 MB`, `hide_priv_mb=8.2 MB`, `pill_d2d_loaded=false`, `pill_dwrite_loaded=false`). All Rust unit tests pass with zero compiler warnings.

| Metric | Baseline | Current | Delta |
|---|---:|---:|---|
| Resident capsule RAM (`pill_idle_mb`) | 20.0 MB | **4.6 MB** | **-77.0% (4.35× lower)** |
| Dashboard panel RAM (`dash_open_mb`) | 75.5 MB | **26.9 MB** | **-64.4% (2.81× lower)** |
| Capsule + dashboard total | 75.5 MB | **31.5 MB** | **-58.3% (combined)** |
| After closing panel (`hide_priv_mb`) | 36.9 MB | **4.7 MB** | **-87.3% (100% reclaimed)** |
| Cold scan 190 MiB logs (`cold_scan_ms`) | 259.0 ms | **117.1 ms** | **2.21× faster** |
| Incremental scan (`cached_ms`) | 22.82 ms | **9.51 ms** | **2.40× faster** |
| `agy-statusline.exe` end-to-end | 49.71 ms | **33–38 ms** (incl. live TPS & cache-hit scan) | **1.4× faster** |
| Native Rust CLI (`gauge-cli.exe`) `--compact` | 594.7 ms (legacy Python) | **~270–310 ms** (806 sessions, zero Python runtime) | **Native console exit codes** |

```mermaid
flowchart LR
  Logs["Read-only logs: Antigravity / Claude / Codex / Grok"] --> Pill["Resident capsule: gauge.exe (4.6 MB, CPU-SDF + GDI, async scan worker)"]
  Logs --> Dash["On-demand panel: --dashboard-only (26.9 MB, HwndRenderTarget)"]
  Logs --> SL["Statusline bridge: agy-statusline.exe (35 ms)"]
  Logs --> CLI["Native console CLI: gauge-cli.exe (read-only, zero D2D)"]
  Pill <-->|"IPC sync; exits on close to reclaim 100% RAM"| Dash
  SL -->|"Sanitized atomic write & anti-rollback merge"| State["App-local state: archive / pricing / budget / statusline_state"]
  Pill <--> State
  Dash <--> State
```

Key engineering choices:
1. **Zero-GPU-stack resident pill + out-of-process dashboard**: The capsule renders via CPU-SDF rounded corners and 2× supersampled GDI text (with a single async background scan worker keeping scans and archive flushes off the UI pump; zero static PE imports of `d2d1.dll` or `dwrite.dll`). Opening the dashboard starts `--dashboard-only` (about 239 ms first open), which dynamically loads Direct2D/DirectWrite via `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` and exits completely on close so WARP worker threads never linger in the background.
2. **Software `ID2D1HwndRenderTarget` for the dashboard**: Keeps WARP threads down to 17 (versus 38–62 on `ID2D1DCRenderTarget`) and avoids the +26.9 MB iGPU memory mapping overhead measured on the same machine.
3. **Streaming summary pass & monthly sharded archive**: The pill never retains 20K+ historical turns in memory; the dashboard packs `TurnRecord` into `72 B` (`Copy`), interns tool names into per-session `StrId(u16)` pools, compresses `CallRow` to `12 B`, and persists dirty months only into `archive/YYYY-MM.json` shards (zero idle writes; automatic verified migration from legacy `archive.json` with backup to `archive.json.bak`).
4. **Event-driven watching & lock-screen sleep**: Uses `ReadDirectoryChangesW` with a 64 KiB buffer and pauses token polling while the workstation is locked or the display is off.

</details>

## Read-Only Boundary

Gauge makes zero network requests, keeps routine scanning strictly read-only on all agent folders, and validates every opened handle against its canonical root (`GetFinalPathNameByHandleW`). `~/.gemini/antigravity-cli/settings.json` is never modified silently: only an explicit user-confirmed click on *1-Click Connect* (or `agy-statusline.exe --install`) updates its `statusLine` key after creating `settings.json.gauge.bak` and guarding third-party entries:

| Agent Family | Root Directory | Whitelisted Plain-Text Files | Never Touched |
|---|---|---|---|
| **Antigravity** (CLI / App / IDE) | `~/.gemini/antigravity{,-cli,-ide}` | `brain/<id>/.system_generated/logs/transcript.jsonl` (fallback `transcript_full.jsonl`), `annotations/<id>.pbtxt`, `cache/conversation_metadata.json` | `conversations/*.db` or any SQLite DB |
| **Claude Code** | `$CLAUDE_CONFIG_DIR` or `~/.claude` / `~/.config/claude` | `projects/<proj>/<uuid>.jsonl`, `subagents/agent-*.jsonl`, optional `sessions-index.json` & `agent-*.meta.json` | `settings*.json`, `.credentials.json`, `auth*`, `history.jsonl` |
| **OpenAI Codex CLI** | `$CODEX_HOME` or `~/.codex` | `sessions/YYYY/MM/DD/rollout-*.jsonl`, `archived_sessions/rollout-*.jsonl`, optional `session_index.jsonl` | `*.sqlite*` (incl. WAL/SHM), `auth.json`, `config.toml`, `history.jsonl` |
| **Grok Build** | `$GROK_HOME` or `~/.grok` | `sessions/<cwd>/<id>/usage.json`, `summary.json`, `events.jsonl`, optional `subagents/<id>/meta.json` | `session_search.sqlite`, `worktrees.db`, `auth.json`, `config.toml`, `models_cache.json`, `prompt_history.jsonl` |
| **Gemini CLI** *(compat)* | `$GEMINI_CLI_HOME` or `~/.gemini` | `tmp/<proj>/chats/session-*.{json,jsonl}`, optional `.project_root` & `projects.json` | `oauth_creds.json`, `google_accounts.json`, `jetski-standalone-oauth-token`, `settings.json` |

## Configuration & Shortcuts

<details>
<summary><b>Views, capsule slots, official <code>/statusline</code> bridge &amp; terminal resume</b></summary>

<br />

- **6 dashboard views**: `1` Overview (hourly/daily stacks, official quota pools, model/project/tool/source rankings with click-to-drill-down), `2` Daily (30-day bar chart + 20-week terracotta calendar heatmap), `3` Weekly/Monthly (full ISO calendar periods with WoW delta), `4`/`B` Models (cache hit & tok/s comparison, inline USD price editor, daily/weekly budget thresholds & quota bridge), `5` Sessions (grouped subagents, `/` search, active duration, thinking ratio, per-turn bars & terminal resume), `L` Call Log (flat reverse-chronological model calls with end-to-end duration / tok/s; no traffic interception, so no TTFT), `6` System Monitor (90 s CPU & RAM charts, hardware rings, active source roots & cache status).
- **Composable capsule & docking**: Right-click *Dock position* to switch between 5 anchors (Top Center, Top Right with titlebar-button clearance, Top Left, Bottom Right, Bottom Left), toggle *Top-edge auto-hide*, or drag near screen corners/top bar to snap automatically. Right-click *Capsule items* to mix any subset of 8 indicators (Today Tokens, Today USD, Official Quota, Non-cached Delta, Cache Hit %, Active Context, CPU sparkline, RAM ring), plus non-admin autostart via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Gauge`.
- **Official `/statusline` bridge**: Right-click the tray/capsule (*Official Quota Bridge...*) or press `B` to connect/disconnect Antigravity CLI `/statusline` with one click, copy the TUI `/statusline` command, toggle metrics (`TPS`, `Cache Hit %`, `Daily Cost`), and preview 3 distinct single-line 3-column terminal styles (`Pill` proportionally filled bars, `Bar` zero-bg 1/8-block bars, `Compact` ultra-narrow text — stored locally in `statusline_config.json`). Quota buckets merge across concurrent sessions to prevent stale rollbacks (`Official Live` / `Official Cached` / `Local Estimate`), while daily/weekly USD budgets and pill/header totals aggregate all discovered agents.
- **Configurable resume terminal**: Defaults to Windows Terminal + PowerShell 7 (`pwsh.exe`, falling back to Windows PowerShell), loads `$PROFILE`, and keeps the shell open after exit. Auto-discovers installed terminals and compatible Windows Terminal profiles (filtering WSL / Azure Cloud Shell) and supports named profiles or custom templates in `terminal.json`.

</details>

<details>
<summary><b>App-local files (<code>pricing.json</code> · <code>/statusline</code> · <code>terminal.json</code> · <code>budget.json</code>)</b></summary>

<br />

All state and user configs stay next to `gauge.exe` (never written into `~/.gemini`, `~/.claude`, `~/.codex`, or `~/.grok`):

- `archive/YYYY-MM.json` — lightweight monthly sharded historical turn archive (dirty-month-only writes, zero idle disk writes; auto-migrates legacy `archive.json` to `archive.json.bak`; disable with `--no-archive`).
- `budget.json` — daily/weekly USD caps and warn/critical alert percentages (editable in-app under `B`).
- `statusline_state.json` / `claude_statusline_state.json` — PII-stripped official quota snapshots written atomically by `agy-statusline.exe` for Antigravity CLI and Claude Code with cross-session anti-rollback merging.
- `statusline_metrics_cache.json` *(optional cache)* — PII-free (FNV-1a hashed-key, zero paths/UUIDs) cache written atomically under a non-blocking lock by `agy-statusline.exe` for settled (at least 90s untouched) same-day transcripts.
- `model_prices_and_context_window.json` *(optional)* — drop in an offline LiteLLM pricing table for automatic merging (`pricing.json` > offline LiteLLM > built-in defaults; strictly zero network calls).
- `statusline_config.json` — terminal statusline style (`pill` / `bar` / `compact`) and metric toggles (`show_tps`, `show_cache_hit`, `show_today`), synced directly from the UI without touching `~/.gemini`.
- `session_meta.json` — pinned session flags.
- `pricing.json` — hot-reloaded USD / 1M token overrides (exact model name takes precedence over prefix match):
  ```json
  {
    "models": {
      "gemini-4-neon": { "input": 3.0, "cache_read": 0.15, "output": 15.0 },
      "claude-opus-5-5": { "input": 4.0, "cache_read": 0.20, "cache_write": 5.0, "output": 20.0 }
    }
  }
  ```
- **Antigravity CLI `/statusline` snippet** (merge manually into `~/.gemini/antigravity-cli/settings.json` or run `/statusline C:\path\to\agy-statusline.exe` inside `agy`; omit extra inner double quotes on Windows):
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
- `terminal.json` (optional; placeholders `{dir}` `{exe}` `{arg}` `{cid}` `{title}` `{cmd}` `{pwsh}`):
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
<summary><b>Desktop keyboard shortcuts</b></summary>

<br />

| Key | Action | Key | Action |
|---|---|---|---|
| `1` – `5` | Switch Overview / Daily / Weekly / Models / Sessions | `D` | Toggle Tokens / USD (`Tok \| $`) |
| `L` | Switch to Call Log | `P` | Toggle privacy redaction mode |
| `6` | Switch to System Monitor | `T` | Toggle total / non-cached delta |
| `B` | Jump to Models → Budget & Bridge | `Enter` | Resume selected session in terminal |
| `/` | Focus search box (Sessions / Call Log) | `Ctrl+Shift+C` | Copy resume command |
| `↑` / `↓` | Select previous / next row | `O` | Open session workspace folder |
| `Backspace` | Clear active drill-down filter | `S` | Pin / unpin selected session |
| `R` / `F5` | Refresh data now | `Ctrl+C` | Copy current summary |
| `Esc` | Exit input or close panel | — | — |

</details>

## Community

Shared with the [LINUX DO](https://linux.do) community — feedback, bug reports, and new CLI log parser suggestions are always welcome.
