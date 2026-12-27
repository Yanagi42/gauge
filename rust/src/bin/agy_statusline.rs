//! Fast native console bridge (`agy-statusline.exe`) for Antigravity CLI & Claude Code `/statusline`.
//!
//! Safety & Compliance:
//!   - Receives official session/quota JSON directly from `agy` or `claude` over `stdin`
//!     (zero network, zero credentials, zero proxy).
//!   - Atomically saves PII-stripped snapshots (`statusline_state.json` for Antigravity,
//!     `claude_statusline_state.json` for Claude Code) ONLY inside this executable's own directory
//!     so `gauge.exe` and `gauge-cli.exe` can display official remaining quotas & reset countdowns.
//!   - Reads display preferences (`pill` / `bar` / `compact` and metric toggles) from companion
//!     `statusline_config.json`, and extracts live TPS / cache-hit % strictly from plain-text
//!     `transcript.jsonl` files (zero SQLite, zero network, zero credentials).
//!   - Strictly read-only on `~/.gemini` and `~/.claude` during normal runs; only explicit
//!     `--install` / `--uninstall` commands edit `settings.json` (with backup & third-party protection).

use std::io::{self, Read};
use std::path::PathBuf;

use chrono::{DateTime, Utc};

use gauge::pricing::PricingCatalog;
use gauge::quota::{
    default_agy_cli_settings_path, default_claude_settings_path, default_statusline_config_path,
    format_claude_statusline_command_value, format_claude_statusline_settings_snippet,
    format_statusline_settings_snippet, format_tui_statusline_command, inspect_claude_statusline_at,
    inspect_cli_statusline_at, install_claude_statusline_at, install_cli_statusline_at,
    load_claude_statusline_state, load_statusline_config, load_statusline_state,
    merge_claude_statusline_state, merge_statusline_quota_with_burn,
    parse_claude_statusline_payload, parse_statusline_payload_with_meta,
    resolve_agy_statusline_exe_path, save_claude_statusline_state, save_statusline_state,
    uninstall_claude_statusline_at, uninstall_cli_statusline_at, with_state_file_lock,
    ClaudeCodeQuotaProvider, ClaudeStatuslineSnapshot, CliStatuslineStatus, QuotaBurnContext,
    StatuslineConfig, StatuslineSnapshot, StatuslineStdinMeta, StatuslineStyle,
};
use gauge::stats::{
    scan_antigravity_statusline_metrics_for_quota_cached_with_budget, IncrementalScanner,
    StatuslineLocalMetrics,
};

/// Cooperative wall-clock budget for local `brain/` transcript scanning during a statusline tick.
/// Combined with the 250 ms state-file mutex ceiling, worst-case in-process latency stays well
/// below host CLI statusline timeouts even under heavy `/swarm` disk/CPU contention.
const STATUSLINE_SCAN_BUDGET_MS: u64 = 450;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeProvider {
    Antigravity,
    ClaudeCode,
}

impl BridgeProvider {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agy" | "antigravity" => Some(Self::Antigravity),
            "claude" | "claude-code" | "claude_code" | "cc" => Some(Self::ClaudeCode),
            _ => None,
        }
    }

    fn detect_from_argv0() -> Self {
        let is_claude_bin = std::env::args()
            .next()
            .and_then(|s| {
                PathBuf::from(s)
                    .file_stem()
                    .map(|f| f.to_string_lossy().to_ascii_lowercase())
            })
            .is_some_and(|stem| stem.contains("claude"));
        if is_claude_bin {
            Self::ClaudeCode
        } else {
            Self::Antigravity
        }
    }
}

// Standard 24-bit foreground / background ANSI SGR constants (zero OSC sequences).
const SGR_RESET: &str = "\x1b[0m";
const SGR_FG_BRIGHT: &str = "\x1b[38;2;226;232;240m";
const SGR_FG_NORMAL: &str = "\x1b[38;2;203;213;225m";
const SGR_FG_MUTED: &str = "\x1b[38;2;148;163;184m";
const SGR_FG_DIM: &str = "\x1b[38;2;115;126;145m";
const SGR_FG_CHROME: &str = "\x1b[38;2;132;138;148m";
const SGR_FG_SEP: &str = "\x1b[38;2;96;108;126m";
const SGR_FG_GOOD: &str = "\x1b[38;2;52;211;153m";
const SGR_FG_INFO: &str = "\x1b[38;2;56;189;248m";
const SGR_FG_WARN: &str = "\x1b[38;2;251;191;36m";
const SGR_FG_DANGER: &str = "\x1b[38;2;248;113;113m";
const SGR_FG_MODE_AUTO: &str = "\x1b[38;2;234;179;8m";
const SGR_FG_MODE_PLAN: &str = "\x1b[38;2;192;132;252m";

// Proportionally-filled pill palette (dark charcoal track + muted saturated fill + crisp bright value).
const SGR_BG_TRACK: &str = "\x1b[48;2;36;40;50m";
const SGR_BG_BLUE: &str = "\x1b[48;2;34;74;132m";
const SGR_BG_GREEN: &str = "\x1b[48;2;24;98;68m";
const SGR_BG_WARN: &str = "\x1b[48;2;122;86;20m";
const SGR_BG_DANGER: &str = "\x1b[48;2;128;42;48m";
const SGR_FG_TRACK_LBL: &str = "\x1b[38;2;172;182;198m";
const SGR_FG_TRACK_VAL: &str = "\x1b[1;38;2;232;238;246m";
const SGR_FG_FILL_BLUE: &str = "\x1b[38;2;214;230;252m";
const SGR_FG_FILL_GREEN: &str = "\x1b[38;2;210;246;228m";
const SGR_FG_FILL_WARN: &str = "\x1b[38;2;254;240;199m";
const SGR_FG_FILL_DANGER: &str = "\x1b[38;2;254;224;226m";
const SGR_FG_FILL_VAL: &str = "\x1b[1;38;2;248;250;252m";

const BAR_EIGHTHS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
const BAR_TRACK_GLYPH: char = '⢕';

fn print_config_snippet(provider: BridgeProvider) {
    let exe = resolve_agy_statusline_exe_path();
    match provider {
        BridgeProvider::Antigravity => {
            println!("{}", format_statusline_settings_snippet(&exe));
            eprintln!(
                "\n提示：可使用 Gauge 面板「模型 → 预算 / 桥接」一键接入，或运行 agy-statusline.exe --install，\n\
                 也可在 agy TUI 内直接粘贴回车：\n  {}",
                format_tui_statusline_command(&exe)
            );
        }
        BridgeProvider::ClaudeCode => {
            println!("{}", format_claude_statusline_settings_snippet(&exe));
            eprintln!(
                "\n提示：将上述 statusLine 片段合并至 ~/.claude/settings.json，或显式运行：\n  agy-statusline.exe --provider claude --install"
            );
        }
    }
}

fn wrap_sgr(text: &str, sgr: &str, color: bool) -> String {
    if color {
        format!("{sgr}{text}{SGR_RESET}")
    } else {
        text.to_string()
    }
}

/// Terminal column width of a single Unicode scalar (CJK fullwidth = 2, ASCII / box / braille = 1).
fn char_display_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x20 || u == 0x7F {
        return 0;
    }
    if u < 0x7F {
        return 1;
    }
    // Common East Asian Wide / Fullwidth ranges (CJK Unified Ideographs, CJK Punctuation, Fullwidth forms).
    let wide = (0x1100..=0x115F).contains(&u)
        || (0x2E80..=0x303E).contains(&u)
        || (0x3040..=0x33FF).contains(&u)
        || (0x3400..=0x4DBF).contains(&u)
        || (0x4E00..=0x9FFF).contains(&u)
        || (0xA000..=0xA4CF).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFE10..=0xFE19).contains(&u)
        || (0xFE30..=0xFE6F).contains(&u)
        || (0xFF01..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u);
    if wide { 2 } else { 1 }
}

/// Visible terminal column width ignoring ANSI CSI SGR escape sequences.
fn display_width(s: &str) -> usize {
    let mut w = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for ec in chars.by_ref() {
                if ('@'..='~').contains(&ec) {
                    break;
                }
            }
            continue;
        }
        w += char_display_width(c);
    }
    w
}

/// Renders a proportionally filled 24-bit progress pill (` Ctx 36% `, ` G5h ~22% `):
/// the left `pct%` of cells carry the saturated fill background while the remainder carries a dark track.
fn render_proportional_pill(
    label: &str,
    pct: f64,
    pct_prefix: &str,
    suffix: &str,
    fill_bg: &str,
    fill_lbl_fg: &str,
    color: bool,
) -> String {
    let clamped = pct.clamp(0.0, 100.0);
    let pct_str = format!("{pct_prefix}{}%", clamped.round() as u32);
    if !color {
        return if suffix.is_empty() {
            format!("[{label} {pct_str}]")
        } else {
            format!("[{label} {pct_str}{suffix}]")
        };
    }

    let prefix = format!(" {label} ");
    let val_text = if suffix.is_empty() {
        format!("{pct_str} ")
    } else {
        format!("{pct_str}{suffix} ")
    };

    struct Cell {
        ch: char,
        w: usize,
        col: usize,
        is_val: bool,
    }
    let mut cells: Vec<Cell> = Vec::with_capacity(prefix.len() + val_text.len());
    let mut total_cols = 0usize;
    for ch in prefix.chars() {
        let w = char_display_width(ch).max(1);
        cells.push(Cell {
            ch,
            w,
            col: total_cols,
            is_val: false,
        });
        total_cols += w;
    }
    for ch in val_text.chars() {
        let w = char_display_width(ch).max(1);
        cells.push(Cell {
            ch,
            w,
            col: total_cols,
            is_val: true,
        });
        total_cols += w;
    }

    let exact_fill = (clamped / 100.0) * total_cols as f64;
    let last_idx = cells.len().saturating_sub(1);
    let mut out = String::with_capacity(total_cols * 20);
    let mut prev_filled: Option<bool> = None;
    let mut prev_val: Option<bool> = None;

    for (i, cell) in cells.iter().enumerate() {
        let mut is_filled = clamped > 0.0 && (cell.col as f64 + cell.w as f64 * 0.5) <= exact_fill;
        if i == 0 && clamped > 0.0 {
            is_filled = true;
        }
        if i == last_idx && clamped < 96.0 {
            is_filled = false;
        }
        if clamped >= 99.5 {
            is_filled = true;
        }
        if prev_filled != Some(is_filled) || prev_val != Some(cell.is_val) {
            // Reset before dropping bold so bold never bleeds into label cells.
            if prev_val == Some(true) && !cell.is_val {
                out.push_str(SGR_RESET);
            }
            out.push_str(if is_filled { fill_bg } else { SGR_BG_TRACK });
            out.push_str(match (is_filled, cell.is_val) {
                (true, true) => SGR_FG_FILL_VAL,
                (true, false) => fill_lbl_fg,
                (false, true) => SGR_FG_TRACK_VAL,
                (false, false) => SGR_FG_TRACK_LBL,
            });
            prev_filled = Some(is_filled);
            prev_val = Some(cell.is_val);
        }
        out.push(cell.ch);
    }
    out.push_str(SGR_RESET);
    out
}

/// Renders a zero-background, 1/8-block precision mini progress bar (`Ctx █▊⢕⢕⢕ 36%`).
fn render_precision_bar(
    label: &str,
    pct: f64,
    pct_prefix: &str,
    suffix: &str,
    fill_fg: &str,
    color: bool,
) -> String {
    let clamped = pct.clamp(0.0, 100.0);
    let width = 5usize;
    let exact_eighths = ((clamped / 100.0) * (width * 8) as f64).round() as usize;
    let full = (exact_eighths / 8).min(width);
    let rem = if full < width { exact_eighths % 8 } else { 0 };
    let empty = width.saturating_sub(full + usize::from(rem > 0));

    let mut filled = String::with_capacity(width * 3);
    for _ in 0..full {
        filled.push('█');
    }
    if rem > 0 {
        filled.push(BAR_EIGHTHS[rem]);
    }
    let mut track = String::with_capacity(empty * 3);
    for _ in 0..empty {
        track.push(BAR_TRACK_GLYPH);
    }
    let pct_str = format!("{pct_prefix}{}%{suffix}", clamped.round() as u32);
    if !color {
        return format!("{label} {filled}{track} {pct_str}");
    }
    if track.is_empty() {
        format!("{SGR_FG_MUTED}{label} {fill_fg}{filled} {SGR_FG_BRIGHT}{pct_str}{SGR_RESET}")
    } else {
        format!(
            "{SGR_FG_MUTED}{label} {fill_fg}{filled}{SGR_FG_DIM}{track} {SGR_FG_BRIGHT}{pct_str}{SGR_RESET}"
        )
    }
}

fn compact_countdown_short(secs: i64) -> String {
    let s = secs.max(0);
    if s >= 86_400 {
        format!("{}d", s / 86_400)
    } else if s >= 3600 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if h >= 3 || m < 10 {
            format!("{h}h")
        } else {
            format!("{h}h{m:02}")
        }
    } else if s >= 60 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

fn fmt_tps(tps: f64, compact: bool) -> String {
    if compact || tps >= 100.0 {
        format!("{:.0}t/s", tps)
    } else {
        format!("{:.1}t/s", tps)
    }
}

fn fmt_usd_short(usd: f64, compact: bool) -> String {
    if usd >= 100.0 {
        format!("${:.0}", usd)
    } else if compact || usd >= 10.0 {
        format!("${:.1}", usd)
    } else {
        format!("${:.2}", usd)
    }
}

fn build_left_chrome(meta: &StatuslineStdinMeta, short: bool, color: bool) -> String {
    let vim = meta.vim_mode.trim().to_ascii_uppercase();
    let txt = if short {
        if vim.is_empty() {
            "?".to_string()
        } else {
            format!("{vim} · ?")
        }
    } else if vim.is_empty() {
        "? for shortcuts".to_string()
    } else {
        format!("{vim} · ? for shortcuts")
    };
    wrap_sgr(&txt, SGR_FG_CHROME, color)
}

fn shorten_model_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(idx) = trimmed.find('(') {
        trimmed[..idx].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn build_right_chrome(
    snap: Option<&StatuslineSnapshot>,
    meta: &StatuslineStdinMeta,
    short: bool,
    color: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mode_raw = meta.cycle_mode.trim();
    if !mode_raw.is_empty() {
        let low = mode_raw.to_ascii_lowercase();
        let col = if low.contains("auto") || low.contains("yolo") {
            SGR_FG_MODE_AUTO
        } else if low.contains("plan") {
            SGR_FG_MODE_PLAN
        } else {
            SGR_FG_INFO
        };
        parts.push(wrap_sgr(&low, col, color));
    }
    if let Some(sl) = snap {
        if !sl.model_display.is_empty() {
            let m = if short {
                shorten_model_name(&sl.model_display)
            } else {
                sl.model_display.clone()
            };
            parts.push(wrap_sgr(&m, SGR_FG_CHROME, color));
        }
    }
    if !short && !meta.model_effort.is_empty() {
        let eff_low = meta.model_effort.to_ascii_lowercase();
        let already_in_model = snap
            .map(|s| s.model_display.to_ascii_lowercase().contains(&eff_low))
            .unwrap_or(false);
        if !already_in_model {
            parts.push(wrap_sgr(&eff_low, SGR_FG_CHROME, color));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    let sep = wrap_sgr(" · ", SGR_FG_CHROME, color);
    parts.join(&sep)
}

fn compose_three_column(left: &str, center: &str, right: &str, max_width: usize) -> Option<String> {
    let lw = display_width(left);
    let cw = display_width(center);
    let rw = display_width(right);
    if !left.is_empty() && !right.is_empty() {
        let free = max_width.checked_sub(lw + cw + rw)?;
        if free < 4 {
            return None;
        }
        let left_gap = free / 2;
        let right_gap = free - left_gap;
        return Some(format!(
            "{left}{}{center}{}{right}",
            " ".repeat(left_gap),
            " ".repeat(right_gap)
        ));
    }
    if !left.is_empty() {
        if lw + cw + 2 > max_width {
            return None;
        }
        let ideal_start = (lw + 2).max(max_width.saturating_sub(cw) / 2);
        let left_gap = (max_width - lw - cw).min(ideal_start - lw);
        return Some(format!("{left}{}{center}", " ".repeat(left_gap)));
    }
    if !right.is_empty() {
        let free = max_width.checked_sub(cw + rw)?;
        if free < 2 {
            return None;
        }
        return Some(format!("{center}{}{right}", " ".repeat(free)));
    }
    (cw <= max_width).then(|| center.to_string())
}

fn build_center_metrics(
    snap: Option<&StatuslineSnapshot>,
    meta: &StatuslineStdinMeta,
    local: &StatuslineLocalMetrics,
    cfg: StatuslineConfig,
    narrow: bool,
) -> String {
    let color = cfg.use_color;
    let style = cfg.style;
    let compact = style == StatuslineStyle::Compact;
    let now = Utc::now();

    let state_low = snap
        .map(|s| s.agent_state.to_ascii_lowercase())
        .unwrap_or_default();
    let is_waiting = meta.waiting_for_approval
        || state_low.contains("wait")
        || state_low.contains("approv")
        || state_low.contains("confirm")
        || state_low.contains("permission")
        || state_low == "ask";
    let active_sub_cnt = meta.active_subagents.max(local.session.active_workers);
    let is_running = !is_waiting
        && (matches!(
            state_low.as_str(),
            "running" | "streaming" | "executing" | "thinking" | "working" | "tool_use" | "generating"
        ) || local.session.active_workers > 0);

    let dot_col = if is_waiting {
        SGR_FG_WARN
    } else if is_running {
        SGR_FG_GOOD
    } else {
        SGR_FG_DIM
    };
    let mut dot = wrap_sgr("●", dot_col, color);
    if active_sub_cnt > 0 {
        let sub = format!("+{active_sub_cnt}");
        dot.push_str(&wrap_sgr(&sub, SGR_FG_INFO, color));
    }

    let mut text_parts: Vec<String> = Vec::new();
    let mut gauge_parts: Vec<String> = Vec::new();
    let mut tail_parts: Vec<String> = Vec::new();

    // 1) Generation speed (TPS) from plain-text active session transcript.
    if cfg.show_tps {
        if let Some(tps) = local.session.latest_tps.or(local.session.avg_tps) {
            let tps_col = if tps >= 45.0 {
                SGR_FG_GOOD
            } else if tps >= 20.0 {
                SGR_FG_BRIGHT
            } else {
                SGR_FG_WARN
            };
            text_parts.push(wrap_sgr(&fmt_tps(tps, compact), tps_col, color));
        }
    }

    // 2) Cache hit rate (active session latest turn -> session cumulative -> today aggregate).
    if cfg.show_cache_hit {
        let today_hit = (local.today.total_input() > 0).then(|| local.today.cache_hit_rate());
        let hit_opt = local
            .session
            .latest_cache_hit_pct
            .or(local.session.session_cache_hit_pct)
            .or(today_hit);
        if let Some(hit) = hit_opt {
            let hit_col = if hit >= 85.0 {
                SGR_FG_GOOD
            } else if hit >= 60.0 {
                SGR_FG_WARN
            } else {
                SGR_FG_DANGER
            };
            let hit_txt = if compact {
                format!("{:.0}%", hit)
            } else {
                format!("缓{:.0}%", hit)
            };
            text_parts.push(wrap_sgr(&hit_txt, hit_col, color));
        }
    }

    // 3) Context window usage (style-distinct: proportional pill / 1/8-block bar / ultra-compact).
    if let Some(pct) = snap.and_then(|s| s.context_used_pct) {
        match style {
            StatuslineStyle::Pill => {
                let (bg, fg) = if pct >= 80.0 {
                    (SGR_BG_DANGER, SGR_FG_FILL_DANGER)
                } else if pct >= 55.0 {
                    (SGR_BG_WARN, SGR_FG_FILL_WARN)
                } else {
                    (SGR_BG_BLUE, SGR_FG_FILL_BLUE)
                };
                gauge_parts.push(render_proportional_pill("Ctx", pct, "", "", bg, fg, color));
            }
            StatuslineStyle::Bar => {
                let fg = if pct >= 80.0 {
                    SGR_FG_DANGER
                } else if pct >= 55.0 {
                    SGR_FG_WARN
                } else {
                    SGR_FG_INFO
                };
                gauge_parts.push(render_precision_bar("Ctx", pct, "", "", fg, color));
            }
            StatuslineStyle::Compact => {
                let fg = if pct >= 80.0 {
                    SGR_FG_DANGER
                } else if pct >= 55.0 {
                    SGR_FG_WARN
                } else {
                    SGR_FG_INFO
                };
                text_parts.push(wrap_sgr(&format!("C{:.0}%", pct), fg, color));
            }
        }
    }

    // 4) Primary official quota pool (concise tag + live local `~` projection when ahead of official).
    if let Some(sl) = snap {
        if let Some(b) = sl.primary_bucket(None) {
            if let Some(rem_pct) = b.effective_remaining_pct() {
                let tag = b.compact_tag();
                let pct_prefix = if b.is_projected() { "~" } else { "" };
                let pace_mark = match b.pace_delta_pct(sl.captured_at_utc, now) {
                    Some(d) if d >= 18.0 => "▲",
                    Some(d) if d >= 8.0 => "▸",
                    _ => "",
                };
                let cd_suffix = if !compact && !narrow && rem_pct <= 50.0 {
                    b.live_remaining_secs(sl.captured_at_utc, now)
                        .map(|s| format!("·{}", compact_countdown_short(s)))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let full_suffix = format!("{cd_suffix}{pace_mark}");

                match style {
                    StatuslineStyle::Pill => {
                        let (bg, fg) = if rem_pct <= 10.0 {
                            (SGR_BG_DANGER, SGR_FG_FILL_DANGER)
                        } else if rem_pct <= 25.0 {
                            (SGR_BG_WARN, SGR_FG_FILL_WARN)
                        } else {
                            (SGR_BG_GREEN, SGR_FG_FILL_GREEN)
                        };
                        gauge_parts.push(render_proportional_pill(
                            &tag,
                            rem_pct,
                            pct_prefix,
                            &full_suffix,
                            bg,
                            fg,
                            color,
                        ));
                    }
                    StatuslineStyle::Bar => {
                        let fg = if rem_pct <= 10.0 {
                            SGR_FG_DANGER
                        } else if rem_pct <= 25.0 {
                            SGR_FG_WARN
                        } else {
                            SGR_FG_GOOD
                        };
                        gauge_parts.push(render_precision_bar(
                            &tag,
                            rem_pct,
                            pct_prefix,
                            &full_suffix,
                            fg,
                            color,
                        ));
                    }
                    StatuslineStyle::Compact => {
                        let fg = if rem_pct <= 10.0 {
                            SGR_FG_DANGER
                        } else if rem_pct <= 25.0 {
                            SGR_FG_WARN
                        } else {
                            SGR_FG_GOOD
                        };
                        text_parts.push(wrap_sgr(
                            &format!("{tag}{pct_prefix}{:.0}%{pace_mark}", rem_pct),
                            fg,
                            color,
                        ));
                    }
                }
            }
        }
    }

    // 5) Compact cost indicator (`日$60.5` for today's total across Antigravity; `$2.35` fallback if session-only).
    if cfg.show_today && !narrow {
        let (usd_opt, is_today) = if local.today.calls > 0 && local.today.cost.total_usd() > 0.0 {
            (Some(local.today.cost.total_usd()), true)
        } else if local.session.session_cost_usd > 0.0 {
            (Some(local.session.session_cost_usd), false)
        } else {
            (snap.and_then(|s| s.official_cost_usd), false)
        };
        if let Some(u) = usd_opt {
            if u > 0.004 {
                let raw = fmt_usd_short(u, compact);
                let txt = if is_today { format!("日{raw}") } else { raw };
                tail_parts.push(wrap_sgr(&txt, SGR_FG_MUTED, color));
            }
        }
    }

    if text_parts.is_empty() && gauge_parts.is_empty() && tail_parts.is_empty() {
        return format!("{dot} {}", wrap_sgr("AGY", SGR_FG_NORMAL, color));
    }

    match style {
        StatuslineStyle::Pill => {
            let dot_sep = wrap_sgr(" · ", SGR_FG_SEP, color);
            let mut blocks: Vec<String> = Vec::new();
            let mut head = dot;
            if !text_parts.is_empty() {
                head.push(' ');
                head.push_str(&text_parts.join(&dot_sep));
            }
            blocks.push(head);
            if !gauge_parts.is_empty() {
                blocks.push(gauge_parts.join(" "));
            }
            if !tail_parts.is_empty() {
                blocks.push(tail_parts.join(&dot_sep));
            }
            blocks.join("  ")
        }
        StatuslineStyle::Bar => {
            let pipe_sep = wrap_sgr(" │ ", SGR_FG_SEP, color);
            let mut all: Vec<String> = Vec::new();
            if let Some(first) = text_parts.first() {
                all.push(format!("{dot} {first}"));
                all.extend(text_parts.into_iter().skip(1));
            } else if let Some(first_g) = gauge_parts.first() {
                all.push(format!("{dot} {first_g}"));
                all.extend(gauge_parts.into_iter().skip(1));
                all.extend(tail_parts);
                return all.join(&pipe_sep);
            } else {
                all.push(dot);
            }
            all.extend(gauge_parts);
            all.extend(tail_parts);
            all.join(&pipe_sep)
        }
        StatuslineStyle::Compact => {
            let dot_sep = wrap_sgr("·", SGR_FG_SEP, color);
            let body = text_parts
                .into_iter()
                .chain(tail_parts)
                .collect::<Vec<_>>()
                .join(&dot_sep);
            format!("{dot} {body}")
        }
    }
}

fn render_statusline(
    snap: Option<&StatuslineSnapshot>,
    meta: &StatuslineStdinMeta,
    local: &StatuslineLocalMetrics,
    cfg: StatuslineConfig,
) -> String {
    let color = cfg.use_color;
    // Leave 1 column of headroom on the right edge to prevent ConPTY / terminal auto-wrap.
    let max_w = meta.terminal_width.map(|w| w.saturating_sub(1)).unwrap_or(0);
    let center_full = build_center_metrics(snap, meta, local, cfg, false);

    // If terminal width is unknown (e.g. piped test without terminal_width), emit pure center bar.
    if max_w == 0 {
        return center_full;
    }

    let left_full = build_left_chrome(meta, false, color);
    let right_full = build_right_chrome(snap, meta, false, color);
    if let Some(line) = compose_three_column(&left_full, &center_full, &right_full, max_w) {
        return line;
    }

    let left_short = build_left_chrome(meta, true, color);
    let right_short = build_right_chrome(snap, meta, true, color);
    if let Some(line) = compose_three_column(&left_short, &center_full, &right_short, max_w) {
        return line;
    }

    if let Some(line) = compose_three_column("", &center_full, &right_short, max_w) {
        return line;
    }

    let center_narrow = build_center_metrics(snap, meta, local, cfg, true);
    if let Some(line) = compose_three_column("", &center_narrow, &right_short, max_w) {
        return line;
    }

    if display_width(&center_full) <= max_w {
        center_full
    } else {
        center_narrow
    }
}

fn render_claude_statusline(
    snap: Option<&ClaudeStatuslineSnapshot>,
    cfg: StatuslineConfig,
    redact: bool,
    now_utc: DateTime<Utc>,
) -> String {
    let color = cfg.use_color;
    let style = cfg.style;
    let compact = style == StatuslineStyle::Compact;
    let dot = wrap_sgr("●", if snap.is_some() { SGR_FG_GOOD } else { SGR_FG_DIM }, color);

    let Some(sl) = snap else {
        return format!("{dot} {}", wrap_sgr("Claude", SGR_FG_NORMAL, color));
    };

    let mut text_parts: Vec<String> = Vec::new();
    let mut gauge_parts: Vec<String> = Vec::new();
    let mut tail_parts: Vec<String> = Vec::new();

    if !compact {
        let model_raw = if !sl.model_display.is_empty() {
            sl.model_display.as_str()
        } else {
            sl.model_id.as_str()
        };
        if !model_raw.is_empty() {
            text_parts.push(wrap_sgr(&shorten_model_name(model_raw), SGR_FG_BRIGHT, color));
        }
    }

    if let Some(pct) = sl.context_used_pct {
        match style {
            StatuslineStyle::Pill => {
                let (bg, fg) = if pct >= 80.0 {
                    (SGR_BG_DANGER, SGR_FG_FILL_DANGER)
                } else if pct >= 55.0 {
                    (SGR_BG_WARN, SGR_FG_FILL_WARN)
                } else {
                    (SGR_BG_BLUE, SGR_FG_FILL_BLUE)
                };
                gauge_parts.push(render_proportional_pill("Ctx", pct, "", "", bg, fg, color));
            }
            StatuslineStyle::Bar => {
                let fg = if pct >= 80.0 {
                    SGR_FG_DANGER
                } else if pct >= 55.0 {
                    SGR_FG_WARN
                } else {
                    SGR_FG_INFO
                };
                gauge_parts.push(render_precision_bar("Ctx", pct, "", "", fg, color));
            }
            StatuslineStyle::Compact => {
                let fg = if pct >= 80.0 {
                    SGR_FG_DANGER
                } else if pct >= 55.0 {
                    SGR_FG_WARN
                } else {
                    SGR_FG_INFO
                };
                text_parts.push(wrap_sgr(&format!("C{:.0}%", pct), fg, color));
            }
        }
    }

    let buckets = sl.to_quota_buckets(now_utc);
    for b in buckets.iter().filter(|b| !b.disabled).take(2) {
        if let Some(rem_pct) = b.remaining_pct() {
            let tag = b.compact_tag();
            let cd_suffix = if !compact && rem_pct <= 60.0 {
                b.live_remaining_secs(sl.captured_at_utc, now_utc)
                    .map(|s| format!("·{}", compact_countdown_short(s)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            match style {
                StatuslineStyle::Pill => {
                    let (bg, fg) = if rem_pct <= 10.0 {
                        (SGR_BG_DANGER, SGR_FG_FILL_DANGER)
                    } else if rem_pct <= 25.0 {
                        (SGR_BG_WARN, SGR_FG_FILL_WARN)
                    } else {
                        (SGR_BG_GREEN, SGR_FG_FILL_GREEN)
                    };
                    gauge_parts.push(render_proportional_pill(
                        &tag, rem_pct, "", &cd_suffix, bg, fg, color,
                    ));
                }
                StatuslineStyle::Bar => {
                    let fg = if rem_pct <= 10.0 {
                        SGR_FG_DANGER
                    } else if rem_pct <= 25.0 {
                        SGR_FG_WARN
                    } else {
                        SGR_FG_GOOD
                    };
                    gauge_parts.push(render_precision_bar(
                        &tag, rem_pct, "", &cd_suffix, fg, color,
                    ));
                }
                StatuslineStyle::Compact => {
                    let fg = if rem_pct <= 10.0 {
                        SGR_FG_DANGER
                    } else if rem_pct <= 25.0 {
                        SGR_FG_WARN
                    } else {
                        SGR_FG_GOOD
                    };
                    text_parts.push(wrap_sgr(&format!("{tag}{:.0}%", rem_pct), fg, color));
                }
            }
        }
    }

    if cfg.show_today && !redact {
        if let Some(u) = sl.session_cost_usd.filter(|v| v.is_finite() && *v > 0.004) {
            tail_parts.push(wrap_sgr(&fmt_usd_short(u, compact), SGR_FG_MUTED, color));
        }
    }

    if text_parts.is_empty() && gauge_parts.is_empty() && tail_parts.is_empty() {
        return format!("{dot} {}", wrap_sgr("Claude", SGR_FG_NORMAL, color));
    }

    match style {
        StatuslineStyle::Pill => {
            let dot_sep = wrap_sgr(" · ", SGR_FG_SEP, color);
            let mut blocks: Vec<String> = Vec::new();
            let mut head = dot;
            if !text_parts.is_empty() {
                head.push(' ');
                head.push_str(&text_parts.join(&dot_sep));
            }
            blocks.push(head);
            if !gauge_parts.is_empty() {
                blocks.push(gauge_parts.join(" "));
            }
            if !tail_parts.is_empty() {
                blocks.push(tail_parts.join(&dot_sep));
            }
            blocks.join("  ")
        }
        StatuslineStyle::Bar => {
            let pipe_sep = wrap_sgr(" │ ", SGR_FG_SEP, color);
            let mut all: Vec<String> = Vec::new();
            if let Some(first) = text_parts.first() {
                all.push(format!("{dot} {first}"));
                all.extend(text_parts.into_iter().skip(1));
            } else if let Some(first_g) = gauge_parts.first() {
                all.push(format!("{dot} {first_g}"));
                all.extend(gauge_parts.into_iter().skip(1));
                all.extend(tail_parts);
                return all.join(&pipe_sep);
            } else {
                all.push(dot);
            }
            all.extend(gauge_parts);
            all.extend(tail_parts);
            all.join(&pipe_sep)
        }
        StatuslineStyle::Compact => {
            let dot_sep = wrap_sgr("·", SGR_FG_SEP, color);
            let body = text_parts
                .into_iter()
                .chain(tail_parts)
                .collect::<Vec<_>>()
                .join(&dot_sep);
            format!("{dot} {body}")
        }
    }
}

fn run_status_cmd(provider: BridgeProvider) -> i32 {
    let exe = resolve_agy_statusline_exe_path();
    let cfg = default_statusline_config_path()
        .map(|p| load_statusline_config(&p))
        .unwrap_or_default();
    let (settings_path, label, status) = match provider {
        BridgeProvider::Antigravity => {
            let Some(p) = default_agy_cli_settings_path() else {
                eprintln!("无法定位 ~/.gemini/antigravity-cli/settings.json");
                return 1;
            };
            let st = inspect_cli_statusline_at(&p, &exe);
            (p, "Antigravity CLI", st)
        }
        BridgeProvider::ClaudeCode => {
            let Some(p) = default_claude_settings_path() else {
                eprintln!("无法定位 ~/.claude/settings.json");
                return 1;
            };
            let st = inspect_claude_statusline_at(&p, &exe);
            (p, "Claude Code", st)
        }
    };
    match status {
        CliStatuslineStatus::CliDirMissing => {
            println!("状态: 未检测到 {label} 配置目录 ({})", settings_path.display());
            2
        }
        CliStatuslineStatus::NotConfigured => {
            println!("状态: 未接入 {label} (style={})", cfg.style.as_str());
            0
        }
        CliStatuslineStatus::ManagedCurrent { command } => {
            println!(
                "状态: 已接入当前 Gauge ({command}) · 风格: {}",
                cfg.style.as_str()
            );
            0
        }
        CliStatuslineStatus::ManagedOtherPath { command } => {
            println!("状态: 已接入旧路径/旧格式 ({command})，建议运行 --install 更新");
            0
        }
        CliStatuslineStatus::ThirdParty { command } => {
            println!("状态: 检测到其他自定义 /statusline ({command})，默认已保护不覆盖");
            0
        }
        CliStatuslineStatus::ParseError(err) => {
            eprintln!("状态: settings.json 读取异常: {err}");
            1
        }
    }
}

fn main() {
    let mut provider = BridgeProvider::detect_from_argv0();
    let mut style_override: Option<StatuslineStyle> = None;
    let mut no_color_override = false;
    let mut no_today_override = false;
    let mut no_tps_override = false;
    let mut no_cache_override = false;
    let mut redact = false;
    let mut print_config = false;
    let mut print_command = false;
    let mut do_install = false;
    let mut force_install = false;
    let mut do_uninstall = false;
    let mut do_status = false;
    let mut state_path: Option<PathBuf> = None;
    let mut skip_scan = false;
    let mut no_save = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(st) = arg.strip_prefix("--style=") {
            if let Some(parsed) = StatuslineStyle::parse(st) {
                style_override = Some(parsed);
            }
            continue;
        }
        if let Some(pv) = arg.strip_prefix("--provider=") {
            if let Some(parsed) = BridgeProvider::parse(pv) {
                provider = parsed;
            }
            continue;
        }
        match arg.as_str() {
            "--provider" => {
                if let Some(v) = args.next() {
                    if let Some(parsed) = BridgeProvider::parse(&v) {
                        provider = parsed;
                    }
                }
            }
            "--style" => {
                if let Some(v) = args.next() {
                    if let Some(parsed) = StatuslineStyle::parse(&v) {
                        style_override = Some(parsed);
                    }
                }
            }
            "--compact" => style_override = Some(StatuslineStyle::Compact),
            "--no-color" => no_color_override = true,
            "--no-today" => no_today_override = true,
            "--no-tps" => no_tps_override = true,
            "--no-cache" => no_cache_override = true,
            "--redact" => redact = true,
            "--print-config" => print_config = true,
            "--print-command" => print_command = true,
            "--install" => do_install = true,
            "--force-install" => {
                do_install = true;
                force_install = true;
            }
            "--uninstall" => do_uninstall = true,
            "--status" => do_status = true,
            "--no-scan" => skip_scan = true,
            "--no-save" => no_save = true,
            "--state" => {
                if let Some(v) = args.next() {
                    state_path = Some(PathBuf::from(v));
                }
            }
            "--help" | "-h" => {
                println!(
                    "agy-statusline — Zero-credential /statusline bridge for Gauge (Antigravity CLI & Claude Code)\n\
                     \n\
                     Usage:\n\
                       agy-statusline.exe [--provider agy|claude] [--style pill|bar|compact] [--no-tps] [--no-cache] [--no-today] [--no-color] [--redact] [--state <path>] [--no-scan] [--no-save]\n\
                       agy-statusline.exe [--provider agy|claude] --install [--force-install] | --uninstall | --status\n\
                       agy-statusline.exe [--provider agy|claude] --print-command | --print-config\n"
                );
                return;
            }
            _ => {}
        }
    }

    if print_config {
        print_config_snippet(provider);
        return;
    }
    if print_command {
        let exe = resolve_agy_statusline_exe_path();
        match provider {
            BridgeProvider::Antigravity => println!("{}", format_tui_statusline_command(&exe)),
            BridgeProvider::ClaudeCode => println!("{}", format_claude_statusline_command_value(&exe)),
        }
        return;
    }
    if do_status {
        std::process::exit(run_status_cmd(provider));
    }
    if do_install {
        let exe = resolve_agy_statusline_exe_path();
        match provider {
            BridgeProvider::Antigravity => {
                let Some(settings_path) = default_agy_cli_settings_path() else {
                    eprintln!("错误：无法定位 ~/.gemini/antigravity-cli/settings.json");
                    std::process::exit(1);
                };
                match install_cli_statusline_at(&settings_path, &exe, force_install) {
                    Ok(out) => {
                        if out.already_current {
                            println!("已接入当前 Gauge /statusline，无需重复写入。");
                        } else {
                            if let Some(bak) = out.backup_path {
                                println!("已备份原配置至: {}", bak.display());
                            }
                            println!("已接入 Antigravity CLI /statusline -> {}", exe.display());
                        }
                    }
                    Err(err) => {
                        eprintln!("接入失败：{err}");
                        std::process::exit(1);
                    }
                }
            }
            BridgeProvider::ClaudeCode => {
                let Some(settings_path) = default_claude_settings_path() else {
                    eprintln!("错误：无法定位 ~/.claude/settings.json");
                    std::process::exit(1);
                };
                match install_claude_statusline_at(&settings_path, &exe, force_install) {
                    Ok(out) => {
                        if out.already_current {
                            println!("已接入当前 Gauge Claude Code statusLine，无需重复写入。");
                        } else {
                            if let Some(bak) = out.backup_path {
                                println!("已备份原配置至: {}", bak.display());
                            }
                            println!(
                                "已接入 Claude Code statusLine -> {} --provider claude",
                                exe.display()
                            );
                        }
                    }
                    Err(err) => {
                        eprintln!("接入失败：{err}");
                        std::process::exit(1);
                    }
                }
            }
        }
        return;
    }
    if do_uninstall {
        match provider {
            BridgeProvider::Antigravity => {
                let Some(settings_path) = default_agy_cli_settings_path() else {
                    eprintln!("错误：无法定位 ~/.gemini/antigravity-cli/settings.json");
                    std::process::exit(1);
                };
                match uninstall_cli_statusline_at(&settings_path) {
                    Ok(true) => println!("已安全移除 Gauge /statusline 配置。"),
                    Ok(false) => println!("未发现 Gauge /statusline 配置，无需移除。"),
                    Err(err) => {
                        eprintln!("移除失败：{err}");
                        std::process::exit(1);
                    }
                }
            }
            BridgeProvider::ClaudeCode => {
                let Some(settings_path) = default_claude_settings_path() else {
                    eprintln!("错误：无法定位 ~/.claude/settings.json");
                    std::process::exit(1);
                };
                match uninstall_claude_statusline_at(&settings_path) {
                    Ok(true) => println!("已安全移除 Gauge Claude Code statusLine 配置。"),
                    Ok(false) => println!("未发现 Gauge Claude Code statusLine 配置，无需移除。"),
                    Err(err) => {
                        eprintln!("移除失败：{err}");
                        std::process::exit(1);
                    }
                }
            }
        }
        return;
    }

    let mut cfg = default_statusline_config_path()
        .map(|p| load_statusline_config(&p))
        .unwrap_or_default();
    if let Some(st) = style_override {
        cfg.style = st;
    }
    if no_color_override {
        cfg.use_color = false;
    }
    if no_today_override {
        cfg.show_today = false;
    }
    if no_tps_override {
        cfg.show_tps = false;
    }
    if no_cache_override {
        cfg.show_cache_hit = false;
    }

    let mut raw_stdin = String::new();
    let _ = io::stdin().read_to_string(&mut raw_stdin);
    let trimmed = raw_stdin.trim();
    let now = Utc::now();

    if provider == BridgeProvider::ClaudeCode {
        let parsed = if !trimmed.is_empty() {
            parse_claude_statusline_payload(trimmed, now)
        } else {
            None
        };
        let target_state = state_path.or_else(ClaudeCodeQuotaProvider::default_path);
        let effective = update_claude_statusline_state(
            target_state.as_deref(),
            parsed.as_ref(),
            redact,
            no_save,
            now,
        );
        let line = render_claude_statusline(effective.as_ref(), cfg, redact, now);
        println!("{line}");
        return;
    }

    let (parsed_snap, stdin_meta) = if !trimmed.is_empty() {
        match parse_statusline_payload_with_meta(trimmed, now) {
            Some((snap, meta)) => (Some(snap), meta),
            None => (None, StatuslineStdinMeta::default()),
        }
    } else {
        (None, StatuslineStdinMeta::default())
    };

    let target_state = state_path.or_else(gauge::quota::StatuslineReader::default_path);
    let existing_state = target_state.as_deref().and_then(load_statusline_state);
    let incoming_had_buckets = parsed_snap.as_ref().is_some_and(|s| !s.buckets.is_empty());

    let need_quota_burn = incoming_had_buckets
        || existing_state
            .as_ref()
            .is_some_and(|s| !s.buckets.is_empty());
    let need_scan =
        !skip_scan && (cfg.show_today || cfg.show_tps || cfg.show_cache_hit || need_quota_burn);
    // Keep transcript scanning strictly OUTSIDE the state-file lock.
    let metrics_cache_path = if !no_save {
        target_state
            .as_deref()
            .and_then(|p| p.parent().map(|d| d.join("statusline_metrics_cache.json")))
    } else {
        None
    };
    let local_metrics = if need_scan {
        let pricing = PricingCatalog::new(PricingCatalog::default_override_path());
        scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
            &IncrementalScanner::default_antigravity_dirs(),
            &pricing,
            stdin_meta.conversation_id.as_deref(),
            cfg.show_today || cfg.show_cache_hit || need_quota_burn,
            existing_state.as_ref(),
            parsed_snap.as_ref(),
            metrics_cache_path.as_deref(),
            Some(std::time::Duration::from_millis(STATUSLINE_SCAN_BUDGET_MS)),
        )
    } else {
        StatuslineLocalMetrics::default()
    };

    // Never feed partial/truncated local burn into quota anchor or calibration persistence;
    // official stdin quota is still saved and rendered cleanly.
    let burn_ctx_opt = (need_scan && !local_metrics.truncated).then_some(&local_metrics.burn_ctx);
    let mut effective_snap = update_antigravity_statusline_state(
        target_state.as_deref(),
        parsed_snap.as_ref(),
        existing_state.as_ref(),
        burn_ctx_opt,
        no_save,
    );

    if let (Some(snap), Some(bctx)) = (effective_snap.as_mut(), burn_ctx_opt) {
        snap.apply_local_projection(|day_key, fam| bctx.query_since_day(day_key, fam), now);
    }

    let line = render_statusline(effective_snap.as_ref(), &stdin_meta, &local_metrics, cfg);
    println!("{line}");
}

fn claude_window_approx_eq(
    a: Option<&gauge::quota::ClaudeRateLimitWindow>,
    b: Option<&gauge::quota::ClaudeRateLimitWindow>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            (x.used_percentage - y.used_percentage).abs() <= 0.05
                && x.resets_at_utc == y.resets_at_utc
        }
        _ => false,
    }
}

fn claude_statusline_state_needs_persist(
    latest: Option<&ClaudeStatuslineSnapshot>,
    merged: &ClaudeStatuslineSnapshot,
) -> bool {
    let Some(prev) = latest else {
        return true;
    };
    let dt = (merged.captured_at_utc - prev.captured_at_utc).num_seconds();
    if !(-60..STATE_HEARTBEAT_WRITE_INTERVAL_SECS).contains(&dt) {
        return true;
    }
    if prev.model_id != merged.model_id
        || prev.model_display != merged.model_display
        || prev.plan_tier != merged.plan_tier
        || prev.context_window_size != merged.context_window_size
        || prev.total_api_duration_ms != merged.total_api_duration_ms
        || prev.total_duration_ms != merged.total_duration_ms
        || !opt_f64_approx_eq(prev.context_used_pct, merged.context_used_pct, 0.05)
        || !opt_f64_approx_eq(prev.session_cost_usd, merged.session_cost_usd, 1e-4)
        || !claude_window_approx_eq(prev.five_hour.as_ref(), merged.five_hour.as_ref())
        || !claude_window_approx_eq(prev.seven_day.as_ref(), merged.seven_day.as_ref())
        || prev.extra_windows.len() != merged.extra_windows.len()
    {
        return true;
    }
    for (name, mw) in &merged.extra_windows {
        let Some((_, pw)) = prev.extra_windows.iter().find(|(n, _)| n == name) else {
            return true;
        };
        if !claude_window_approx_eq(Some(pw), Some(mw)) {
            return true;
        }
    }
    false
}

fn update_claude_statusline_state(
    target_state: Option<&std::path::Path>,
    parsed: Option<&ClaudeStatuslineSnapshot>,
    redact: bool,
    no_save: bool,
    now: DateTime<Utc>,
) -> Option<ClaudeStatuslineSnapshot> {
    let apply = |existing_state: Option<ClaudeStatuslineSnapshot>| {
        let mut effective = match (parsed, existing_state.as_ref()) {
            (Some(inc), prev) => Some(merge_claude_statusline_state(inc, prev, now)),
            (None, Some(prev)) => Some(prev.clone()),
            (None, None) => None,
        };
        if redact {
            if let Some(ref mut s) = effective {
                s.plan_tier.clear();
                s.session_cost_usd = None;
            }
        }
        (effective, existing_state.is_none())
    };
    if let (Some(path), Some(inc)) = (target_state, parsed) {
        if !no_save {
            if let Some(effective) = with_state_file_lock(path, || {
                let latest = load_claude_statusline_state(path);
                let (effective, had_no_existing) = apply(latest.clone());
                if inc.has_any_window() || had_no_existing {
                    if let Some(snap) = effective.as_ref() {
                        if claude_statusline_state_needs_persist(latest.as_ref(), snap) {
                            let _ = save_claude_statusline_state(path, snap);
                        }
                    }
                }
                effective
            }) {
                return effective;
            }
        }
    }
    let existing = target_state.and_then(load_claude_statusline_state);
    apply(existing).0
}

const STATE_HEARTBEAT_WRITE_INTERVAL_SECS: i64 = 30;

fn opt_f64_approx_eq(a: Option<f64>, b: Option<f64>, eps: f64) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => (x - y).abs() <= eps,
        _ => false,
    }
}

/// Returns `true` when `merged` should be written to `statusline_state.json`.
/// Skips redundant temp-file + `MoveFileExW` disk writes (and Windows Defender scans / Gauge
/// watcher wakeups) when all quota, context, model, observation, and calibration fields are
/// unchanged and the previous heartbeat is less than 30s old.
fn statusline_state_needs_persist(
    latest: Option<&StatuslineSnapshot>,
    merged: &StatuslineSnapshot,
) -> bool {
    let Some(prev) = latest else {
        return true;
    };
    let dt = (merged.captured_at_utc - prev.captured_at_utc).num_seconds();
    if !(-60..STATE_HEARTBEAT_WRITE_INTERVAL_SECS).contains(&dt) {
        return true;
    }
    if prev.plan_tier != merged.plan_tier
        || prev.model_display != merged.model_display
        || prev.agent_state != merged.agent_state
        || prev.context_window_size != merged.context_window_size
        || !opt_f64_approx_eq(prev.context_used_pct, merged.context_used_pct, 0.05)
        || !opt_f64_approx_eq(prev.official_cost_usd, merged.official_cost_usd, 1e-4)
        || prev.buckets.len() != merged.buckets.len()
    {
        return true;
    }
    let elapsed = dt.max(0);
    for mb in &merged.buckets {
        let Some(pb) = prev.buckets.iter().find(|b| b.id == mb.id) else {
            return true;
        };
        if pb.disabled != mb.disabled
            || pb.reset_time_utc != mb.reset_time_utc
            || pb.observed_at_utc != mb.observed_at_utc
            || pb.anchor_day_key != mb.anchor_day_key
            || pb.calib_samples != mb.calib_samples
            || pb.calib_ref_day_key != mb.calib_ref_day_key
            || pb.rebound_since_utc != mb.rebound_since_utc
            || pb.rebound_count != mb.rebound_count
            || !opt_f64_approx_eq(pb.remaining_fraction, mb.remaining_fraction, 5e-5)
            || !opt_f64_approx_eq(pb.remaining_amount, mb.remaining_amount, 1e-4)
            || !opt_f64_approx_eq(pb.anchor_day_units, mb.anchor_day_units, 5e-5)
            || !opt_f64_approx_eq(pb.pct_per_usd, mb.pct_per_usd, 5e-5)
            || !opt_f64_approx_eq(pb.calib_ref_fraction, mb.calib_ref_fraction, 5e-5)
            || !opt_f64_approx_eq(pb.calib_ref_day_units, mb.calib_ref_day_units, 5e-5)
        {
            return true;
        }
        // Countdown-only buckets (no absolute `reset_time_utc`) must still persist rollovers.
        if pb.reset_time_utc.is_none() && mb.reset_time_utc.is_none() {
            match (pb.reset_in_seconds, mb.reset_in_seconds) {
                (None, None) => {}
                (Some(prev_rem), Some(new_rem)) => {
                    let expected = prev_rem.saturating_sub(elapsed).max(0);
                    if new_rem.abs_diff(expected) > 5 {
                        return true;
                    }
                }
                _ => return true,
            }
        }
    }
    false
}

fn update_antigravity_statusline_state(
    target_state: Option<&std::path::Path>,
    parsed_snap: Option<&StatuslineSnapshot>,
    preloaded_existing: Option<&StatuslineSnapshot>,
    burn_ctx_opt: Option<&QuotaBurnContext>,
    no_save: bool,
) -> Option<StatuslineSnapshot> {
    let inc = parsed_snap?;
    let incoming_had_buckets = !inc.buckets.is_empty();
    if let Some(path) = target_state {
        if !no_save {
            if let Some(merged) = with_state_file_lock(path, || {
                let latest = load_statusline_state(path);
                let merged = merge_statusline_quota_with_burn(inc, latest.as_ref(), burn_ctx_opt);
                if (incoming_had_buckets || latest.is_none())
                    && statusline_state_needs_persist(latest.as_ref(), &merged)
                {
                    let _ = save_statusline_state(path, &merged);
                }
                merged
            }) {
                return Some(merged);
            }
        }
    }
    Some(merge_statusline_quota_with_burn(inc, preloaded_existing, burn_ctx_opt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Local};
    use gauge::stats::{
        scan_antigravity_statusline_metrics, scan_antigravity_statusline_metrics_for_quota,
        scan_antigravity_today_totals, SessionLiveMetrics, SourceKind, TokenCounts,
    };

    #[test]
    fn test_statusline_styles_are_distinct_compact_and_sanitized() {
        let now = Utc::now();
        let raw = r#"{
            "terminal_width": 120,
            "email": "secret@example.com",
            "cwd": "C:\\Users\\secret\\proj",
            "cycle_mode": "auto",
            "agent_state": "working",
            "model": { "display_name": "Gemini 4 Neon", "effort": "xhigh" },
            "context_window": { "used_percentage": 36.0 },
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.74, "reset_in_seconds": 7200 },
                "gemini-weekly": { "remaining_fraction": 0.92, "reset_in_seconds": 300000 }
            }
        }"#;
        let (snap, meta) = parse_statusline_payload_with_meta(raw, now).unwrap();
        assert_eq!(meta.terminal_width, Some(120));
        assert_eq!(meta.cycle_mode, "auto");
        assert_eq!(meta.model_effort, "xhigh");

        let mut today = TokenCounts::default();
        today.calls = 12;
        today.input_tokens = 60_000;
        today.cache_read_tokens = 940_000;
        today.output_tokens = 50_000;
        today.cost.output_usd = 2.35;
        let local = StatuslineLocalMetrics {
            today,
            session: SessionLiveMetrics {
                latest_tps: Some(42.3),
                avg_tps: Some(38.1),
                latest_cache_hit_pct: Some(94.2),
                session_cache_hit_pct: Some(93.5),
                session_cost_usd: 0.85,
                session_turns: 8,
                active_workers: 0,
            },
            burn_ctx: Default::default(),
            truncated: false,
        };

        // 1) Proportional pill style: uses both fill BG and charcoal track BG, zero OSC, 3-column fit.
        let pill_color = render_statusline(
            Some(&snap),
            &meta,
            &local,
            StatuslineConfig {
                style: StatuslineStyle::Pill,
                show_tps: true,
                show_cache_hit: true,
                show_today: true,
                use_color: true,
            },
        );
        assert!(pill_color.contains(SGR_BG_BLUE));
        assert!(pill_color.contains(SGR_BG_GREEN));
        assert!(pill_color.contains(SGR_BG_TRACK));
        assert!(!pill_color.contains("\x1b]"));
        assert!(display_width(&pill_color) <= 120);
        assert!(!pill_color.contains("secret"));

        // 2) Bar style: zero background codes, 1/8 block glyphs & braille track, vertical pipes.
        let bar_color = render_statusline(
            Some(&snap),
            &meta,
            &local,
            StatuslineConfig {
                style: StatuslineStyle::Bar,
                show_tps: true,
                show_cache_hit: true,
                show_today: true,
                use_color: true,
            },
        );
        assert!(!bar_color.contains("\x1b[48;2;"), "bar style must have transparent bg");
        assert!(bar_color.contains('⢕'));
        assert!(bar_color.contains('│'));
        assert!(bar_color.contains("42.3t/s"));
        assert!(bar_color.contains("缓94%"));
        assert!(display_width(&bar_color) <= 120);

        // 3) Compact style: ultra-narrow center without progress bars or background blocks.
        let compact_plain = render_statusline(
            Some(&snap),
            &StatuslineStdinMeta::default(),
            &local,
            StatuslineConfig {
                style: StatuslineStyle::Compact,
                show_tps: true,
                show_cache_hit: true,
                show_today: true,
                use_color: false,
            },
        );
        assert!(compact_plain.contains("42t/s"));
        assert!(compact_plain.contains("94%"));
        assert!(compact_plain.contains("C36%"));
        assert!(compact_plain.contains("G5h74%"));
        assert!(compact_plain.contains("日$2.4"));
        assert!(
            display_width(&compact_plain) <= 40,
            "compact center too wide ({}): {compact_plain}",
            display_width(&compact_plain)
        );
    }

    #[test]
    fn test_today_totals_and_live_tps_cache_metrics_from_plain_text() {
        let base = std::env::temp_dir().join(format!(
            "agy_statusline_fast_parity_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let cli_dir = base.join("antigravity-cli");
        let app_dir = base.join("antigravity");

        let now_utc = Utc::now();
        let today_ts = now_utc.to_rfc3339();
        let generic_ts = (now_utc + Duration::seconds(10)).to_rfc3339();
        let two_days_ago_ts = (now_utc - Duration::days(2)).to_rfc3339();

        let s1_logs = cli_dir
            .join("brain")
            .join("sess-multi")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&s1_logs).unwrap();
        let s1_jsonl = [
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{two_days_ago_ts}","model":"gemini-4-neon-xhigh","input_tokens":50000,"cache_read_tokens":10000,"output_tokens":500}}"#
            ),
            format!(
                r#"{{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{today_ts}","model":"gemini-4-neon-xhigh","input_tokens":10000,"cache_read_tokens":190000,"output_tokens":500,"tool_calls":[{{"name":"read_file","args":{{"huge":"blob"}}}}]}}"#
            ),
            format!(
                r#"{{"step_index":3,"type":"GENERIC","status":"DONE","created_at":"{generic_ts}","content":"\"input_tokens\":999999"}}"#
            ),
            format!(
                r#"{{"step_index":4,"type":"CHECKPOINT","status":"DONE","created_at":"{today_ts}","input_tokens":20000,"cache_read_tokens":50000,"output_tokens":400}}"#
            ),
        ]
        .join("\n");
        std::fs::write(s1_logs.join("transcript.jsonl"), format!("{s1_jsonl}\n")).unwrap();

        let dup_logs = app_dir
            .join("brain")
            .join("sess-multi")
            .join(".system_generated")
            .join("logs");
        let s2_logs = app_dir
            .join("brain")
            .join("sess-app-only")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&dup_logs).unwrap();
        std::fs::create_dir_all(&s2_logs).unwrap();
        std::fs::write(
            dup_logs.join("transcript.jsonl"),
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{today_ts}","model":"claude-opus-5-5","input_tokens":999,"cache_read_tokens":0,"output_tokens":111}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            s2_logs.join("transcript.jsonl"),
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{today_ts}","model":"claude-opus-5-5","input_tokens":10000,"cache_read_tokens":0,"output_tokens":2000}}"#
            ),
        )
        .unwrap();

        let sources = vec![(SourceKind::Cli, cli_dir), (SourceKind::App, app_dir)];
        let pricing = PricingCatalog::new(None);

        let fast = scan_antigravity_today_totals(&sources, &pricing);
        let live = scan_antigravity_statusline_metrics(&sources, &pricing, Some("sess-multi"), true);
        let mut scanner = IncrementalScanner::new_multi(sources, None, None, None, None, false);
        let snap = scanner.scan();
        let today_key = Local::now().date_naive().format("%Y-%m-%d").to_string();
        let full = snap.agg.by_day.get(&today_key).copied().unwrap_or_default();

        assert_eq!(fast.calls, full.calls);
        assert_eq!(fast.calls, 3);
        assert_eq!(live.today.calls, full.calls);
        assert_eq!(fast.input_tokens, full.input_tokens);
        assert_eq!(fast.cache_read_tokens, full.cache_read_tokens);
        assert_eq!(fast.output_tokens, full.output_tokens);
        // Step 2: 500 output tokens over 10s -> 50.0 tok/s, cache hit = 190k / 200k = 95.0%
        assert!((live.session.latest_tps.unwrap() - 50.0).abs() < 0.05);
        assert!((live.session.latest_cache_hit_pct.unwrap() - 95.0).abs() < 0.05);

        let diff = (fast.cost.total_usd() - full.cost.total_usd()).abs();
        assert!(diff < 1e-6, "fast=${:.9} vs full=${:.9}", fast.cost.total_usd(), full.cost.total_usd());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_projected_tilde_rendering_and_swarm_worker_live_takeover() {
        let now = Utc::now();
        let raw = r#"{
            "terminal_width": 120,
            "cycle_mode": "auto",
            "agent_state": "idle",
            "model": { "display_name": "Gemini 4 Neon (XHigh)" },
            "context_window": { "used_percentage": 18.0 },
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.34, "reset_in_seconds": 14400 }
            }
        }"#;
        let (mut snap, meta) = parse_statusline_payload_with_meta(raw, now).unwrap();
        snap.buckets[0].projected_remaining_fraction = Some(0.22);

        let local = StatuslineLocalMetrics {
            today: TokenCounts::default(),
            session: SessionLiveMetrics {
                latest_tps: Some(64.2),
                avg_tps: Some(60.0),
                latest_cache_hit_pct: Some(92.0),
                session_cache_hit_pct: Some(91.0),
                session_cost_usd: 1.5,
                session_turns: 4,
                active_workers: 3,
            },
            burn_ctx: Default::default(),
            truncated: false,
        };

        let pill = render_statusline(
            Some(&snap),
            &meta,
            &local,
            StatuslineConfig {
                style: StatuslineStyle::Pill,
                use_color: false,
                ..Default::default()
            },
        );
        assert!(pill.contains("G5h ~22%"), "pill missing projected tilde: {pill}");
        assert!(pill.contains("+3"), "pill missing active worker count: {pill}");

        let bar = render_statusline(
            Some(&snap),
            &meta,
            &local,
            StatuslineConfig {
                style: StatuslineStyle::Bar,
                use_color: false,
                ..Default::default()
            },
        );
        assert!(bar.contains("~22%"), "bar missing projected tilde: {bar}");

        let compact = render_statusline(
            Some(&snap),
            &StatuslineStdinMeta::default(),
            &local,
            StatuslineConfig {
                style: StatuslineStyle::Compact,
                use_color: false,
                ..Default::default()
            },
        );
        assert!(compact.contains("G5h~22%"), "compact missing projected tilde: {compact}");

        // Verify active swarm worker takeover when explicit coordinator transcript is >30s idle.
        let base = std::env::temp_dir().join(format!(
            "agy_statusline_swarm_takeover_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let cli_dir = base.join("antigravity-cli");
        let coord_logs = cli_dir
            .join("brain")
            .join("coord-sess")
            .join(".system_generated")
            .join("logs");
        let worker_logs = cli_dir
            .join("brain")
            .join("worker-sess")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&coord_logs).unwrap();
        std::fs::create_dir_all(&worker_logs).unwrap();

        let t_old = (now - Duration::seconds(120)).to_rfc3339();
        let t_old_end = (now - Duration::seconds(110)).to_rfc3339();
        let t_new = (now - Duration::seconds(12)).to_rfc3339();
        let t_new_end = (now - Duration::seconds(2)).to_rfc3339();

        let coord_file = coord_logs.join("transcript.jsonl");
        std::fs::write(
            &coord_file,
            format!(
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{t_old}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":50000,\"cache_read_tokens\":50000,\"output_tokens\":200,\"tool_calls\":[{{\"name\":\"swarm\"}}]}}\n\
                 {{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"{t_old_end}\"}}\n"
            ),
        )
        .unwrap();
        // Backdate coordinator file mtime by 120s so it simulates an idle waiting coordinator.
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&coord_file) {
            let _ = f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120));
        }

        // Fresh active swarm worker: 800 output tokens over 10s = 80.0 t/s, cache hit = 90%.
        std::fs::write(
            worker_logs.join("transcript.jsonl"),
            format!(
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{t_new}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":10000,\"cache_read_tokens\":90000,\"output_tokens\":800,\"tool_calls\":[{{\"name\":\"read_file\"}}]}}\n\
                 {{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"{t_new_end}\"}}\n"
            ),
        )
        .unwrap();

        let pricing = PricingCatalog::new(None);
        let metrics = scan_antigravity_statusline_metrics_for_quota(
            &[(SourceKind::Cli, cli_dir.clone())],
            &pricing,
            Some("coord-sess"),
            true,
            None,
            Some(&snap),
        );
        assert_eq!(metrics.session.active_workers, 1);
        assert!((metrics.session.latest_tps.unwrap() - 80.0).abs() < 0.1);
        assert!((metrics.session.latest_cache_hit_pct.unwrap() - 90.0).abs() < 0.1);
        assert!(metrics.burn_ctx.today_burn.gemini > 0.0);

        // When no explicit active_cid is supplied, the sole fresh CLI session is the primary session
        // (not a background worker), so active_workers must be 0 instead of falsely showing `+1`.
        let implicit = scan_antigravity_statusline_metrics_for_quota(
            &[(SourceKind::Cli, cli_dir)],
            &pricing,
            None,
            true,
            None,
            Some(&snap),
        );
        assert_eq!(implicit.session.active_workers, 0);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_claude_statusline_render_invalid_and_redaction() {
        let now = Utc::now();
        let reset_5h = (now + Duration::hours(2)).timestamp();
        let reset_7d = (now + Duration::days(4)).timestamp();
        let raw = format!(
            r#"{{
                "session_id": "secret-session-id",
                "transcript_path": "C:\\Users\\secret\\proj\\session.jsonl",
                "cwd": "C:\\Users\\secret\\proj",
                "model": {{ "id": "claude-opus-4-6", "display_name": "Opus 4.6" }},
                "context_window": {{ "used_percentage": 42.0, "context_window_size": 200000 }},
                "cost": {{ "total_cost_usd": 1.35, "total_api_duration_ms": 14200 }},
                "rate_limits": {{
                    "five_hour": {{ "used_percentage": 22.0, "resets_at": {reset_5h} }},
                    "seven_day": {{ "used_percentage": 9.0, "resets_at": {reset_7d} }}
                }}
            }}"#
        );
        let snap = parse_claude_statusline_payload(&raw, now).expect("valid claude payload");

        let pill = render_claude_statusline(
            Some(&snap),
            StatuslineConfig {
                style: StatuslineStyle::Pill,
                use_color: false,
                ..Default::default()
            },
            false,
            now,
        );
        assert!(pill.contains("Opus 4.6"), "pill: {pill}");
        assert!(pill.contains("Ctx 42%"), "pill: {pill}");
        assert!(pill.contains("C5h 78%"), "pill: {pill}");
        assert!(pill.contains("C7d 91%"), "pill: {pill}");
        assert!(pill.contains("$1.35"), "pill: {pill}");
        assert!(!pill.contains("secret"));

        // Redact mode suppresses dollar amount and never leaks PII.
        let redacted = render_claude_statusline(
            Some(&snap),
            StatuslineConfig {
                style: StatuslineStyle::Bar,
                use_color: false,
                ..Default::default()
            },
            true,
            now,
        );
        assert!(!redacted.contains('$'), "redacted should omit cost: {redacted}");
        assert!(!redacted.contains("secret"));
        assert!(redacted.contains("C5h"));

        // Invalid / empty JSON falls back gracefully without panicking.
        assert!(parse_claude_statusline_payload("{not-json", now).is_none());
        let empty_line = render_claude_statusline(
            None,
            StatuslineConfig {
                style: StatuslineStyle::Compact,
                use_color: false,
                ..Default::default()
            },
            false,
            now,
        );
        assert!(empty_line.contains("Claude"));
    }

    #[test]
    fn test_concurrent_statusline_updates_never_rollback_quota() {
        use std::sync::{Arc, Barrier};

        let base = std::env::temp_dir().join(format!(
            "gauge_statusline_lock_race_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let claude_path = base.join("claude_statusline_state.json");
        let agy_path = base.join("statusline_state.json");

        let now = Utc::now();
        let reset = now + Duration::hours(3);
        let mk_claude = |used: f64| ClaudeStatuslineSnapshot {
            captured_at_utc: now,
            model_id: "claude-opus-4-6".into(),
            model_display: "Opus 4.6".into(),
            plan_tier: "Pro".into(),
            context_used_pct: Some(25.0),
            context_window_size: Some(200_000),
            session_cost_usd: Some(1.0),
            total_api_duration_ms: Some(2000),
            total_duration_ms: Some(3000),
            five_hour: Some(gauge::quota::ClaudeRateLimitWindow {
                used_percentage: used,
                resets_at_utc: Some(reset),
            }),
            seven_day: None,
            extra_windows: Vec::new(),
        };

        // Run multiple synchronized rounds so both commit orders are exercised.
        for _ in 0..6 {
            save_claude_statusline_state(&claude_path, &mk_claude(10.0)).unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let b1 = Arc::clone(&barrier);
            let b2 = Arc::clone(&barrier);
            let p1 = claude_path.clone();
            let p2 = claude_path.clone();
            let s80 = mk_claude(80.0);
            let s20 = mk_claude(20.0);

            let t1 = std::thread::spawn(move || {
                b1.wait();
                let _ = update_claude_statusline_state(Some(&p1), Some(&s80), false, false, now);
            });
            let t2 = std::thread::spawn(move || {
                b2.wait();
                let _ = update_claude_statusline_state(Some(&p2), Some(&s20), false, false, now);
            });
            t1.join().unwrap();
            t2.join().unwrap();

            let final_state = load_claude_statusline_state(&claude_path).expect("saved state");
            assert!(
                (final_state.five_hour.unwrap().used_percentage - 80.0).abs() < 1e-6,
                "concurrent commit must never roll back 80% -> 20%"
            );
        }

        // Same race guard for Antigravity statusline_state.json (remaining_fraction 0.20 vs 0.80 -> 0.20 wins).
        let mk_agy = |rem: f64| {
            let raw = format!(
                r#"{{"plan_tier":"Pro","quota":{{"gemini-5h":{{"remaining_fraction":{rem},"reset_time":"{}"}}}}}}"#,
                reset.to_rfc3339()
            );
            parse_statusline_payload_with_meta(&raw, now).unwrap().0
        };
        for _ in 0..4 {
            save_statusline_state(&agy_path, &mk_agy(0.90)).unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let b1 = Arc::clone(&barrier);
            let b2 = Arc::clone(&barrier);
            let p1 = agy_path.clone();
            let p2 = agy_path.clone();
            let s20 = mk_agy(0.20);
            let s80 = mk_agy(0.80);

            let t1 = std::thread::spawn(move || {
                b1.wait();
                let _ = update_antigravity_statusline_state(Some(&p1), Some(&s20), None, None, false);
            });
            let t2 = std::thread::spawn(move || {
                b2.wait();
                let _ = update_antigravity_statusline_state(Some(&p2), Some(&s80), None, None, false);
            });
            t1.join().unwrap();
            t2.join().unwrap();

            let final_state = load_statusline_state(&agy_path).expect("saved agy state");
            let rem = final_state.buckets[0].remaining_fraction.unwrap();
            assert!(
                (rem - 0.20).abs() < 1e-4,
                "concurrent AGY commit must keep tighter 0.20 remaining, got {rem}"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_statusline_state_needs_persist_throttles_identical_writes_and_commits_changes() {
        let now = Utc::now();
        let reset = now + Duration::hours(4);
        let mk = |t: DateTime<Utc>, rem: f64, ctx: f64| {
            let raw = format!(
                r#"{{"plan_tier":"Ultra","model":{{"display_name":"Gemini 4"}},"agent_state":"idle","context_window":{{"used_percentage":{ctx},"context_window_size":1048576}},"quota":{{"gemini-5h":{{"remaining_fraction":{rem},"reset_time":"{}"}}}}}}"#,
                reset.to_rfc3339()
            );
            parse_statusline_payload_with_meta(&raw, t).unwrap().0
        };
        let s0 = mk(now, 0.90, 20.0);
        assert!(statusline_state_needs_persist(None, &s0));

        // Identical payload 5s later -> skip disk write!
        let s_same_5s = mk(now + Duration::seconds(5), 0.90, 20.0);
        assert!(!statusline_state_needs_persist(Some(&s0), &s_same_5s));

        // Quota drop 2s later -> persist immediately!
        let s_quota_drop = mk(now + Duration::seconds(2), 0.89, 20.0);
        assert!(statusline_state_needs_persist(Some(&s0), &s_quota_drop));

        // Context change 2s later -> persist immediately!
        let s_ctx_chg = mk(now + Duration::seconds(2), 0.90, 21.0);
        assert!(statusline_state_needs_persist(Some(&s0), &s_ctx_chg));

        // Heartbeat >= 30s later -> persist to keep Gauge freshness alive!
        let s_heartbeat = mk(now + Duration::seconds(30), 0.90, 20.0);
        assert!(statusline_state_needs_persist(Some(&s0), &s_heartbeat));

        // Backward NTP clock jump > 60s -> persist so heartbeat never stalls.
        let s_clock_back = mk(now - Duration::seconds(120), 0.90, 20.0);
        assert!(statusline_state_needs_persist(Some(&s0), &s_clock_back));

        // Countdown-only bucket rollover (10s -> 18000s with identical fraction) -> persist!
        let mk_cd = |t: DateTime<Utc>, reset_in: i64| {
            let raw = format!(
                r#"{{"plan_tier":"Ultra","quota":{{"gemini-5h":{{"remaining_fraction":1.0,"reset_in_seconds":{reset_in}}}}}}}"#
            );
            parse_statusline_payload_with_meta(&raw, t).unwrap().0
        };
        let cd0 = mk_cd(now, 10);
        let cd_same = mk_cd(now + Duration::seconds(3), 7);
        assert!(!statusline_state_needs_persist(Some(&cd0), &cd_same));
        let cd_rollover = mk_cd(now + Duration::seconds(3), 18_000);
        assert!(statusline_state_needs_persist(Some(&cd0), &cd_rollover));

        // Extreme / corrupted i64 countdown bounds must never overflow or panic.
        let cd_min = mk_cd(now, i64::MIN);
        let cd_max = mk_cd(now + Duration::seconds(5), i64::MAX);
        assert!(statusline_state_needs_persist(Some(&cd_min), &cd_max));
        let cd_max0 = mk_cd(now, i64::MAX);
        let cd_min1 = mk_cd(now + Duration::seconds(5), i64::MIN);
        assert!(statusline_state_needs_persist(Some(&cd_max0), &cd_min1));
        let cd_max_same = mk_cd(now + Duration::seconds(2), i64::MAX - 2);
        assert!(!statusline_state_needs_persist(Some(&cd_max0), &cd_max_same));
    }
}
