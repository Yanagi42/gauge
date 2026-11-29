//! Fast native console bridge (`agy-statusline.exe`) for Antigravity CLI `/statusline`.
//!
//! Safety & Compliance:
//!   - Receives official session/quota JSON directly from `agy` over `stdin`
//!     (per https://antigravity.google/docs/cli/statusline).
//!   - Atomically saves a PII-stripped snapshot (`statusline_state.json`) ONLY inside
//!     this executable's own directory so `gauge.exe` and `gauge_stats.py`
//!     can display official remaining quotas & reset countdowns.
//!   - Reads display preferences (`pill` / `bar` / `compact`) from companion `statusline_config.json`.
//!   - Strictly read-only on `~/.gemini` during normal runs; only explicit `--install` / `--uninstall`
//!     commands modify `~/.gemini/antigravity-cli/settings.json` (with backup & third-party protection).

use std::io::{self, Read};
use std::path::PathBuf;

use chrono::Utc;

use gauge::pricing::PricingCatalog;
use gauge::quota::{
    default_agy_cli_settings_path, default_statusline_config_path, fmt_countdown,
    format_statusline_settings_snippet, format_tui_statusline_command, inspect_cli_statusline_at,
    install_cli_statusline_at, load_statusline_config, parse_statusline_payload_with_width,
    resolve_agy_statusline_exe_path, save_statusline_state, uninstall_cli_statusline_at,
    CliStatuslineStatus, StatuslineConfig, StatuslineSnapshot, StatuslineStyle,
};
use gauge::stats::{fmt_compact, scan_antigravity_today_totals, IncrementalScanner};

fn print_config_snippet() {
    let exe = resolve_agy_statusline_exe_path();
    println!("{}", format_statusline_settings_snippet(&exe));
    eprintln!(
        "\n提示：可使用 Gauge 面板「模型 → 预算 / 桥接」一键接入，或运行 agy-statusline.exe --install，\n\
         也可在 agy TUI 内直接粘贴回车：\n  {}",
        format_tui_statusline_command(&exe)
    );
}

fn ansi(s: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

fn render_pill_badge(text: &str, bg_rgb: &str, fg_rgb: &str, color: bool) -> String {
    if color {
        format!("\x1b[48;2;{bg_rgb};38;2;{fg_rgb}m {text} \x1b[0m")
    } else {
        format!("[{text}]")
    }
}

fn render_mini_bar(pct: f64, width: usize) -> String {
    let clamped = pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let mut s = String::with_capacity(width * 3);
    for i in 0..width {
        s.push(if i < filled { '█' } else { '░' });
    }
    s
}

fn render_statusline(
    snap: Option<&StatuslineSnapshot>,
    today_tokens: u64,
    today_usd: f64,
    today_calls: u64,
    cfg: StatuslineConfig,
    term_width: usize,
) -> String {
    let color = cfg.use_color;
    let style = cfg.style;
    let compact = style == StatuslineStyle::Compact;
    let mut parts: Vec<String> = Vec::new();
    let now = Utc::now();

    if let Some(sl) = snap {
        if !sl.model_display.is_empty() {
            let model_code = match style {
                StatuslineStyle::Pill => "1;38;2;232;236;242",
                _ => "1;37",
            };
            parts.push(ansi(&sl.model_display, model_code, color));
        }
        if let Some(pct) = sl.context_used_pct {
            match style {
                StatuslineStyle::Pill => {
                    let (bg, fg) = if pct >= 80.0 {
                        ("124;42;48", "254;226;226")
                    } else if pct >= 55.0 {
                        ("116;84;22", "254;243;199")
                    } else {
                        ("36;72;128", "224;238;255")
                    };
                    parts.push(render_pill_badge(&format!("Ctx {:.0}%", pct), bg, fg, color));
                }
                StatuslineStyle::Bar => {
                    let col = if pct >= 80.0 {
                        "38;2;248;113;113"
                    } else if pct >= 55.0 {
                        "38;2;251;191;36"
                    } else {
                        "38;2;56;189;248"
                    };
                    let bar = render_mini_bar(pct, 6);
                    parts.push(ansi(&format!("Ctx {bar} {:.0}%", pct), col, color));
                }
                StatuslineStyle::Compact => {
                    let col = if pct >= 80.0 {
                        "31"
                    } else if pct >= 55.0 {
                        "33"
                    } else {
                        "36"
                    };
                    parts.push(ansi(&format!("Ctx {:.0}%", pct), col, color));
                }
            }
        }

        let max_buckets = if compact || term_width < 95 { 1 } else { 2 };
        for b in sl.buckets.iter().filter(|b| !b.disabled).take(max_buckets) {
            if let Some(rem_pct) = b.remaining_pct() {
                let rem_t = b
                    .live_remaining_secs(sl.captured_at_utc, now)
                    .map(|s| format!(" ({})", fmt_countdown(s)))
                    .unwrap_or_default();
                let pace_mark = match b.pace_delta_pct(sl.captured_at_utc, now) {
                    Some(d) if d >= 18.0 => " ▲",
                    Some(d) if d >= 8.0 => " ▸",
                    _ => "",
                };
                match style {
                    StatuslineStyle::Pill => {
                        let (bg, fg) = if rem_pct <= 10.0 {
                            ("124;42;48", "254;226;226")
                        } else if rem_pct <= 25.0 {
                            ("116;84;22", "254;243;199")
                        } else {
                            ("24;96;68", "218;248;232")
                        };
                        let seg = format!("{} {:.0}%{}{}", b.label, rem_pct, rem_t, pace_mark);
                        parts.push(render_pill_badge(&seg, bg, fg, color));
                    }
                    StatuslineStyle::Bar => {
                        let col = if rem_pct <= 10.0 {
                            "1;38;2;248;113;113"
                        } else if rem_pct <= 25.0 {
                            "38;2;251;191;36"
                        } else {
                            "38;2;52;211;153"
                        };
                        let bar = render_mini_bar(rem_pct, 6);
                        let seg = format!("{} {bar} {:.0}%{}{}", b.label, rem_pct, rem_t, pace_mark);
                        parts.push(ansi(&seg, col, color));
                    }
                    StatuslineStyle::Compact => {
                        let col = if rem_pct <= 10.0 {
                            "1;31"
                        } else if rem_pct <= 25.0 {
                            "33"
                        } else {
                            "32"
                        };
                        let seg = format!("{} {:.0}%{}", b.label, rem_pct, pace_mark);
                        parts.push(ansi(&seg, col, color));
                    }
                }
            }
        }
    }

    if cfg.show_today {
        if today_calls > 0 || today_tokens > 0 {
            let cost_txt = if today_usd > 0.0 {
                format!(" (${:.2})", today_usd)
            } else {
                String::new()
            };
            let today_code = match style {
                StatuslineStyle::Pill | StatuslineStyle::Bar => "38;2;148;163;184",
                StatuslineStyle::Compact => "2;37",
            };
            parts.push(ansi(
                &format!("今日 {}{}", fmt_compact(today_tokens), cost_txt),
                today_code,
                color,
            ));
        } else if let Some(usd) = snap.and_then(|s| s.official_cost_usd) {
            parts.push(ansi(&format!("会话 ${:.2}", usd), "2;37", color));
        }
    }

    if parts.is_empty() {
        "AGY ready".to_string()
    } else {
        let sep = match style {
            StatuslineStyle::Pill => " ",
            StatuslineStyle::Bar | StatuslineStyle::Compact => " · ",
        };
        parts.join(&ansi(sep, "90", color))
    }
}

fn run_status_cmd() -> i32 {
    let Some(settings_path) = default_agy_cli_settings_path() else {
        eprintln!("无法定位 ~/.gemini/antigravity-cli/settings.json");
        return 1;
    };
    let exe = resolve_agy_statusline_exe_path();
    let cfg = default_statusline_config_path()
        .map(|p| load_statusline_config(&p))
        .unwrap_or_default();
    match inspect_cli_statusline_at(&settings_path, &exe) {
        CliStatuslineStatus::CliDirMissing => {
            println!("状态: 未检测到 Antigravity CLI 配置目录 ({})", settings_path.display());
            2
        }
        CliStatuslineStatus::NotConfigured => {
            println!("状态: 未接入 (style={})", cfg.style.as_str());
            0
        }
        CliStatuslineStatus::ManagedCurrent { command } => {
            println!("状态: 已接入当前 Gauge ({command}) · 风格: {}", cfg.style.as_str());
            0
        }
        CliStatuslineStatus::ManagedOtherPath { command } => {
            println!("状态: 已接入旧路径 ({command})，建议运行 --install 更新为当前路径");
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
    let mut style_override: Option<StatuslineStyle> = None;
    let mut no_color_override = false;
    let mut no_today_override = false;
    let mut print_config = false;
    let mut print_command = false;
    let mut do_install = false;
    let mut force_install = false;
    let mut do_uninstall = false;
    let mut do_status = false;
    let mut state_path: Option<PathBuf> = None;
    let mut skip_scan = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(st) = arg.strip_prefix("--style=") {
            if let Some(parsed) = StatuslineStyle::parse(st) {
                style_override = Some(parsed);
            }
            continue;
        }
        match arg.as_str() {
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
            "--state" => {
                if let Some(v) = args.next() {
                    state_path = Some(PathBuf::from(v));
                }
            }
            "--help" | "-h" => {
                println!(
                    "agy-statusline — Official Antigravity CLI /statusline bridge for Gauge\n\
                     \n\
                     Usage:\n\
                       agy-statusline.exe [--style pill|bar|compact] [--compact] [--no-color] [--no-today] [--state <path>] [--no-scan]\n\
                       agy-statusline.exe --install [--force-install] | --uninstall | --status\n\
                       agy-statusline.exe --print-command | --print-config\n"
                );
                return;
            }
            _ => {}
        }
    }

    if print_config {
        print_config_snippet();
        return;
    }
    if print_command {
        let exe = resolve_agy_statusline_exe_path();
        println!("{}", format_tui_statusline_command(&exe));
        return;
    }
    if do_status {
        std::process::exit(run_status_cmd());
    }
    if do_install {
        let Some(settings_path) = default_agy_cli_settings_path() else {
            eprintln!("错误：无法定位 ~/.gemini/antigravity-cli/settings.json");
            std::process::exit(1);
        };
        let exe = resolve_agy_statusline_exe_path();
        match install_cli_statusline_at(&settings_path, &exe, force_install) {
            Ok(out) => {
                if out.already_current {
                    println!("已接入当前 Gauge /statusline，无需重复写入。");
                } else {
                    if let Some(bak) = out.backup_path {
                        println!("已备份原配置至: {}", bak.display());
                    }
                    println!(
                        "已接入 Antigravity CLI /statusline -> {}",
                        exe.display()
                    );
                }
            }
            Err(err) => {
                eprintln!("接入失败：{err}");
                std::process::exit(1);
            }
        }
        return;
    }
    if do_uninstall {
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

    let mut raw_stdin = String::new();
    let _ = io::stdin().read_to_string(&mut raw_stdin);
    let trimmed = raw_stdin.trim();

    let now = Utc::now();
    let mut term_width: usize = 110;
    let parsed_snap = if !trimmed.is_empty() {
        match parse_statusline_payload_with_width(trimmed, now) {
            Some((snap, tw)) => {
                if let Some(w) = tw {
                    term_width = w;
                }
                Some(snap)
            }
            None => None,
        }
    } else {
        None
    };

    let target_state = state_path.or_else(gauge::quota::StatuslineReader::default_path);
    let (today_tokens, today_usd, today_calls) = if skip_scan || !cfg.show_today {
        if let (Some(path), Some(snap)) = (target_state.as_deref(), parsed_snap.as_ref()) {
            let _ = save_statusline_state(path, snap);
        }
        (0, 0.0, 0)
    } else if let (Some(path), Some(snap)) = (target_state.as_deref(), parsed_snap.as_ref()) {
        // Overlap non-fsync atomic state write with today's Antigravity transcript scan.
        std::thread::scope(|scope| {
            let write_h = scope.spawn(move || {
                let _ = save_statusline_state(path, snap);
            });
            let pricing = PricingCatalog::new(PricingCatalog::default_override_path());
            let tc = scan_antigravity_today_totals(
                &IncrementalScanner::default_antigravity_dirs(),
                &pricing,
            );
            let _ = write_h.join();
            (tc.total_tokens(), tc.cost.total_usd(), tc.calls)
        })
    } else {
        let pricing = PricingCatalog::new(PricingCatalog::default_override_path());
        let tc = scan_antigravity_today_totals(
            &IncrementalScanner::default_antigravity_dirs(),
            &pricing,
        );
        (tc.total_tokens(), tc.cost.total_usd(), tc.calls)
    };

    let line = render_statusline(
        parsed_snap.as_ref(),
        today_tokens,
        today_usd,
        today_calls,
        cfg,
        term_width,
    );
    println!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Local};
    use gauge::stats::SourceKind;

    #[test]
    fn test_statusline_render_styles_and_sanitize() {
        let now = Utc::now();
        let raw = r#"{
            "terminal_width": 110,
            "email": "secret@example.com",
            "cwd": "C:\\Users\\secret\\proj",
            "model": { "display_name": "Gemini 4 Neon" },
            "context_window": { "used_percentage": 35.0 },
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.72, "reset_in_seconds": 7200 }
            }
        }"#;
        let (snap, tw) = parse_statusline_payload_with_width(raw, now).unwrap();
        assert_eq!(tw, Some(110));

        // Pill style (plain & 24-bit color)
        let pill_plain = render_statusline(
            Some(&snap),
            1_500_000,
            2.35,
            12,
            StatuslineConfig {
                style: StatuslineStyle::Pill,
                show_today: true,
                use_color: false,
            },
            120,
        );
        assert!(pill_plain.contains("Gemini 4 Neon"));
        assert!(pill_plain.contains("[Ctx 35%]"));
        assert!(pill_plain.contains("[Gemini 5h 72%"));
        assert!(pill_plain.contains("今日 1.50M ($2.35)"));
        assert!(!pill_plain.contains("secret"));

        let pill_color = render_statusline(
            Some(&snap),
            1_500_000,
            2.35,
            12,
            StatuslineConfig {
                style: StatuslineStyle::Pill,
                show_today: true,
                use_color: true,
            },
            120,
        );
        assert!(pill_color.contains("\x1b[48;2;"));
        assert!(!pill_color.contains("\x1b]")); // zero OSC sequences

        // Bar style
        let bar_out = render_statusline(
            Some(&snap),
            1_500_000,
            2.35,
            12,
            StatuslineConfig {
                style: StatuslineStyle::Bar,
                show_today: true,
                use_color: false,
            },
            120,
        );
        assert!(bar_out.contains("Ctx ██░░░░ 35%"));
        assert!(bar_out.contains("Gemini 5h ████░░ 72%"));

        // Compact style
        let compact_out = render_statusline(
            Some(&snap),
            1_500_000,
            2.35,
            12,
            StatuslineConfig {
                style: StatuslineStyle::Compact,
                show_today: true,
                use_color: false,
            },
            120,
        );
        assert!(compact_out.contains("Ctx 35%"));
        assert!(compact_out.contains("Gemini 5h 72%"));
        assert!(!compact_out.contains("secret"));
    }

    #[test]
    fn test_today_totals_fast_path_parity_with_full_scanner() {
        let base = std::env::temp_dir().join(format!(
            "agy_statusline_fast_parity_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let cli_dir = base.join("antigravity-cli");
        let app_dir = base.join("antigravity");

        let now_utc = Utc::now();
        let today_ts = now_utc.to_rfc3339();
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
                r#"{{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{today_ts}","model":"gemini-4-neon-xhigh","input_tokens":100000,"cache_read_tokens":200000,"output_tokens":1500,"tool_calls":[{{"name":"read_file","args":{{"huge":"blob"}}}}]}}"#
            ),
            format!(
                r#"{{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"{today_ts}","content":"\"input_tokens\":999999"}}"#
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
        let mut scanner = IncrementalScanner::new_multi(sources, None, None, None, None, false);
        let snap = scanner.scan();
        let today_key = Local::now().date_naive().format("%Y-%m-%d").to_string();
        let full = snap.agg.by_day.get(&today_key).copied().unwrap_or_default();

        assert_eq!(fast.calls, full.calls);
        assert_eq!(fast.calls, 3);
        assert_eq!(fast.input_tokens, full.input_tokens);
        assert_eq!(fast.cache_read_tokens, full.cache_read_tokens);
        assert_eq!(fast.cache_write_tokens, full.cache_write_tokens);
        assert_eq!(fast.output_tokens, full.output_tokens);
        assert_eq!(fast.peak_context, full.peak_context);
        let diff = (fast.cost.total_usd() - full.cost.total_usd()).abs();
        assert!(
            diff < 1e-6,
            "fast=${:.9} vs full=${:.9} (diff={:.3e})",
            fast.cost.total_usd(),
            full.cost.total_usd(),
            diff
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
