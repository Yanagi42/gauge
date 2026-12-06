//! Native Rust strictly read-only terminal CLI (`gauge-cli.exe` / `gauge.exe cli`)
//! replacing the legacy Python `gauge_stats.py` with full query, export, budget exit-code,
//! and Active Session Avalanche Guard Radar (`--view health`) capabilities.
//!
//! Safety guarantees:
//!   - Strictly read-only on ALL agent directories AND companion state files (`archive.json`,
//!     `archive/YYYY-MM.json`, `pricing.json`, `budget.json`, `statusline_state.json`).
//!   - Uses `IncrementalScanner::with_archive_read_only(true)` so dropping the scanner NEVER
//!     writes, migrates, or deletes archive files even when desktop `gauge.exe` is running.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Timelike, Utc};
use serde_json::{json, Map, Value};

use crate::archive::UsageArchive;
use crate::health::{
    select_active_session_health, ActiveSessionHealth, CacheCliffStatus, CompactionStatus,
    HealthAction,
};
use crate::pricing::{
    fmt_cost, fmt_rate_plain, fmt_usd, fmt_usd_compact, PricingCatalog, PricingTableRow,
};
use crate::quota::{
    fmt_countdown, select_primary_provider_bucket, AlertSeverity, BudgetStore,
    ProviderQuotaSnapshot, QuotaProvenance, StatuslineReader, StatuslineSnapshot,
};
use crate::sources::SourceDiscoveryFilter;
use crate::stats::{
    aggregate_sessions, compute_active_duration_secs, compute_primary_model, fmt_commas,
    fmt_compact, fmt_duration_short, fmt_gap, fmt_num, is_compaction_model, iso_week_key,
    iso_week_range_label, AgentFamily, AggregatedStats, IncrementalScanner, ScanSnapshot,
    SessionInfo, SourceKind, TokenCounts, TurnRecord,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliView {
    Summary,
    All,
    Daily,
    Weekly,
    Monthly,
    Hourly,
    Model,
    Session,
    Workspace,
    Tools,
    Sources,
    Pricing,
    Health,
}

impl CliView {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "summary" => Some(Self::Summary),
            "all" => Some(Self::All),
            "daily" => Some(Self::Daily),
            "weekly" => Some(Self::Weekly),
            "monthly" => Some(Self::Monthly),
            "hourly" => Some(Self::Hourly),
            "model" | "models" => Some(Self::Model),
            "session" | "sessions" => Some(Self::Session),
            "workspace" | "workspaces" => Some(Self::Workspace),
            "tools" | "tool" => Some(Self::Tools),
            "sources" | "source" => Some(Self::Sources),
            "pricing" | "price" => Some(Self::Pricing),
            "health" | "radar" => Some(Self::Health),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliFormat {
    Table,
    Json,
    Csv,
}

impl CliFormat {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "table" => Some(Self::Table),
            "json" => Some(Self::Json),
            "csv" => Some(Self::Csv),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliSort {
    Time,
    Cost,
    Total,
    NonCached,
    Hit,
    Output,
    Input,
    Calls,
    Peak,
}

impl CliSort {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "time" => Some(Self::Time),
            "cost" => Some(Self::Cost),
            "total" => Some(Self::Total),
            "non-cached" | "non_cached" => Some(Self::NonCached),
            "hit" => Some(Self::Hit),
            "output" => Some(Self::Output),
            "input" => Some(Self::Input),
            "calls" => Some(Self::Calls),
            "peak" => Some(Self::Peak),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Time => "time",
            Self::Cost => "cost",
            Self::Total => "total",
            Self::NonCached => "non-cached",
            Self::Hit => "hit",
            Self::Output => "output",
            Self::Input => "input",
            Self::Calls => "calls",
            Self::Peak => "peak",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CliReportArgs {
    pub data_dirs: Vec<PathBuf>,
    pub single_source: bool,
    pub agy_only: bool,
    pub agents: Vec<String>,
    pub view: CliView,
    pub format: CliFormat,
    pub compact: bool,
    pub no_archive: bool,
    pub archive_path: Option<PathBuf>,
    pub statusline_state: Option<PathBuf>,
    pub budget_path: Option<PathBuf>,
    pub budget_daily: Option<f64>,
    pub budget_weekly: Option<f64>,
    pub warn_pct: Option<f64>,
    pub crit_pct: Option<f64>,
    pub check_budget: bool,
    pub today: bool,
    pub days: Option<i64>,
    pub since: Option<NaiveDate>,
    pub until: Option<NaiveDate>,
    pub utc: bool,
    pub model: Option<String>,
    pub session: Option<String>,
    pub workspace: Option<String>,
    pub pricing: Option<PathBuf>,
    pub sort: CliSort,
    pub limit: usize,
    pub human: bool,
    pub show_subagents: bool,
    pub redact: bool,
    pub no_color: bool,
    pub show_help: bool,
    pub show_version: bool,
}

impl Default for CliReportArgs {
    fn default() -> Self {
        Self {
            data_dirs: Vec::new(),
            single_source: false,
            agy_only: false,
            agents: Vec::new(),
            view: CliView::Summary,
            format: CliFormat::Table,
            compact: false,
            no_archive: false,
            archive_path: None,
            statusline_state: None,
            budget_path: None,
            budget_daily: None,
            budget_weekly: None,
            warn_pct: None,
            crit_pct: None,
            check_budget: false,
            today: false,
            days: None,
            since: None,
            until: None,
            utc: false,
            model: None,
            session: None,
            workspace: None,
            pricing: None,
            sort: CliSort::Time,
            limit: 15,
            human: false,
            show_subagents: false,
            redact: false,
            no_color: false,
            show_help: false,
            show_version: false,
        }
    }
}

pub fn parse_cli_report_args<I, S>(iter: I) -> Result<CliReportArgs, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = CliReportArgs::default();
    let tokens: Vec<String> = iter.into_iter().map(Into::into).collect();
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i].as_str();
        // Allow optional leading `cli` or `stats` subcommand name when invoked via `gauge.exe cli ...`
        if i == 0 && (tok.eq_ignore_ascii_case("cli") || tok.eq_ignore_ascii_case("stats")) {
            i += 1;
            continue;
        }
        match tok {
            "-h" | "--help" => {
                args.show_help = true;
                i += 1;
                continue;
            }
            "-V" | "--version" => {
                args.show_version = true;
                i += 1;
                continue;
            }
            "--single-source" => {
                args.single_source = true;
                i += 1;
                continue;
            }
            "--agy-only" => {
                args.agy_only = true;
                i += 1;
                continue;
            }
            "--compact" => {
                args.compact = true;
                i += 1;
                continue;
            }
            "--no-archive" => {
                args.no_archive = true;
                i += 1;
                continue;
            }
            "--check-budget" => {
                args.check_budget = true;
                i += 1;
                continue;
            }
            "--today" => {
                args.today = true;
                i += 1;
                continue;
            }
            "--utc" => {
                args.utc = true;
                i += 1;
                continue;
            }
            "--human" => {
                args.human = true;
                i += 1;
                continue;
            }
            "--show-subagents" => {
                args.show_subagents = true;
                i += 1;
                continue;
            }
            "--redact" | "--privacy" => {
                args.redact = true;
                i += 1;
                continue;
            }
            "--no-color" => {
                args.no_color = true;
                i += 1;
                continue;
            }
            _ => {}
        }

        let is_value_opt = |k: &str| {
            matches!(
                k,
                "--data-dir"
                    | "--agent"
                    | "--agents"
                    | "--view"
                    | "--format"
                    | "--sort"
                    | "--days"
                    | "--limit"
                    | "--since"
                    | "--until"
                    | "--archive"
                    | "--statusline-state"
                    | "--budget"
                    | "--pricing"
                    | "--model"
                    | "--session"
                    | "--workspace"
                    | "--budget-daily"
                    | "--budget-weekly"
                    | "--warn-pct"
                    | "--crit-pct"
            )
        };

        let (opt, val, step) = if let Some((k, v)) = tok.split_once('=') {
            if !is_value_opt(k) {
                return Err(format!("Unknown option '{tok}'. Run with --help for usage."));
            }
            (k, v, 1usize)
        } else {
            if !is_value_opt(tok) {
                return Err(format!("Unknown option '{tok}'. Run with --help for usage."));
            }
            let Some(next) = tokens.get(i + 1) else {
                return Err(format!("Missing value for option '{tok}'."));
            };
            (tok, next.as_str(), 2usize)
        };

        match opt {
            "--data-dir" => args.data_dirs.push(PathBuf::from(val)),
            "--agent" | "--agents" => args.agents.push(val.to_string()),
            "--view" => {
                args.view = CliView::parse(val).ok_or_else(|| {
                    format!(
                        "Invalid --view '{val}'. Expected one of: summary, all, daily, weekly, monthly, hourly, model, session, workspace, tools, sources, pricing, health."
                    )
                })?;
            }
            "--format" => {
                args.format = CliFormat::parse(val).ok_or_else(|| {
                    format!("Invalid --format '{val}'. Expected one of: table, json, csv.")
                })?;
            }
            "--sort" => {
                args.sort = CliSort::parse(val).ok_or_else(|| {
                    format!(
                        "Invalid --sort '{val}'. Expected one of: time, cost, total, non-cached, hit, output, input, calls, peak."
                    )
                })?;
            }
            "--days" => {
                let d: i64 = val
                    .parse()
                    .map_err(|_| format!("Invalid --days '{val}', expected a positive integer."))?;
                if !(1..=365_000).contains(&d) {
                    return Err("--days must be a positive integer between 1 and 365000.".to_string());
                }
                args.days = Some(d);
            }
            "--limit" => {
                let lim: i64 = val
                    .parse()
                    .map_err(|_| format!("Invalid --limit '{val}', expected a non-negative integer."))?;
                if lim < 0 {
                    return Err("--limit must be >= 0.".to_string());
                }
                args.limit = lim as usize;
            }
            "--since" => {
                let d = NaiveDate::parse_from_str(val.trim(), "%Y-%m-%d").map_err(|_| {
                    format!("Invalid --since date '{val}', expected YYYY-MM-DD.")
                })?;
                args.since = Some(d);
            }
            "--until" => {
                let d = NaiveDate::parse_from_str(val.trim(), "%Y-%m-%d").map_err(|_| {
                    format!("Invalid --until date '{val}', expected YYYY-MM-DD.")
                })?;
                args.until = Some(d);
            }
            "--archive" => args.archive_path = Some(PathBuf::from(val)),
            "--statusline-state" => args.statusline_state = Some(PathBuf::from(val)),
            "--budget" => args.budget_path = Some(PathBuf::from(val)),
            "--pricing" => args.pricing = Some(PathBuf::from(val)),
            "--model" => args.model = Some(val.to_string()),
            "--session" => args.session = Some(val.to_string()),
            "--workspace" => args.workspace = Some(val.to_string()),
            "--budget-daily" => {
                let v: f64 = val
                    .parse()
                    .map_err(|_| format!("Invalid --budget-daily '{val}'."))?;
                if !v.is_finite() || v < 0.0 {
                    return Err("--budget-daily must be a non-negative finite number.".to_string());
                }
                args.budget_daily = Some(v);
            }
            "--budget-weekly" => {
                let v: f64 = val
                    .parse()
                    .map_err(|_| format!("Invalid --budget-weekly '{val}'."))?;
                if !v.is_finite() || v < 0.0 {
                    return Err("--budget-weekly must be a non-negative finite number.".to_string());
                }
                args.budget_weekly = Some(v);
            }
            "--warn-pct" => {
                let v: f64 = val
                    .parse()
                    .map_err(|_| format!("Invalid --warn-pct '{val}'."))?;
                if !v.is_finite() || v <= 0.0 {
                    return Err("--warn-pct must be a positive finite number.".to_string());
                }
                args.warn_pct = Some(v);
            }
            "--crit-pct" => {
                let v: f64 = val
                    .parse()
                    .map_err(|_| format!("Invalid --crit-pct '{val}'."))?;
                if !v.is_finite() || v <= 0.0 {
                    return Err("--crit-pct must be a positive finite number.".to_string());
                }
                args.crit_pct = Some(v);
            }
            _ => return Err(format!("Unknown option '{tok}'. Run with --help for usage.")),
        }
        i += step;
    }

    if let (Some(s), Some(u)) = (args.since, args.until) {
        if s > u {
            return Err(format!("--since ({s}) cannot be after --until ({u})."));
        }
    }
    Ok(args)
}

pub fn format_cli_report_help() -> String {
    format!(
        "Gauge CLI v{} — 严格只读多 Agent Token / 费用 / 预算 / 活跃会话防雪崩护航终端工具\n\
\n\
用法:\n\
  gauge-cli [选项]\n\
  gauge.exe cli [选项]\n\
\n\
常用示例:\n\
  gauge-cli --today --human\n\
  gauge-cli --compact\n\
  gauge-cli --view health                         # 活跃会话防雪崩雷达诊断与省钱估算\n\
  gauge-cli --view sources --days 7 --human\n\
  gauge-cli --format json --today --redact\n\
  gauge-cli --budget-daily 30 --budget-weekly 150 --check-budget\n\
\n\
核心选项:\n\
  --view <视图>          summary|all|daily|weekly|monthly|hourly|model|session|workspace|tools|sources|pricing|health\n\
  --format <格式>        table|json|csv（默认 table）\n\
  --compact              单行摘要（今日用量 + 官方配额 + 活跃会话护航提醒）\n\
  --today / --days <N>   仅今天 / 近 N 天（含今天）\n\
  --since / --until      起止日期 YYYY-MM-DD（闭区间）\n\
  --utc                  按 UTC 时区分组与显示\n\
  --agy-only             仅扫描 Antigravity（CLI/App/IDE）\n\
  --agents <列表>        来源过滤（逗号分隔：agy,claude,codex,grok,gemini）\n\
  --single-source        仅扫描 ~/.gemini/antigravity-cli\n\
  --data-dir <目录>      指定自定义只读日志目录（可重复）\n\
  --model <子串>         按模型名模糊筛选\n\
  --session <前缀>       按会话 ID 前缀筛选（单条匹配时展开逐轮详情）\n\
  --workspace <子串>     按工作区路径模糊筛选\n\
  --sort <字段>          time|cost|total|non-cached|hit|output|input|calls|peak\n\
  --limit <N>            汇总表格最大行数，0 不限（默认 15）\n\
  --human                Token 数量按 K/M/B 缩写\n\
  --show-subagents       独立列出子代理会话（默认归组到父会话）\n\
  --redact, --privacy    一键脱敏（会话标题、ID、项目名与本机路径）\n\
  --no-archive           禁用只读归档回填\n\
  --archive <文件>       指定只读 archive.json 路径\n\
  --pricing <文件>       指定只读 pricing.json 覆盖路径\n\
  --statusline-state <f> 指定只读 statusline_state.json 路径\n\
  --budget <文件>        指定只读 budget.json 路径\n\
  --budget-daily <USD>   日预算阈值（覆盖 budget.json）\n\
  --budget-weekly <USD>  周预算阈值（覆盖 budget.json）\n\
  --warn-pct <PCT>       预警百分比（默认 70）\n\
  --crit-pct <PCT>       临界百分比（默认 90）\n\
  --check-budget         超出预算时返回退出码 10（预警）或 20（临界）\n\
  --no-color             禁用 ANSI 颜色\n\
  -h, --help             显示帮助并退出\n\
  -V, --version          显示版本号并退出",
        env!("CARGO_PKG_VERSION")
    )
}

pub fn run_cli_from_env() -> i32 {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let is_tty = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    run_cli_with_args(std::env::args().skip(1), is_tty, &mut stdout, &mut stderr)
}

pub fn run_cli_with_args<I, S, W1, W2>(
    iter: I,
    stdout_is_tty: bool,
    out: &mut W1,
    err: &mut W2,
) -> i32
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
    W1: Write,
    W2: Write,
{
    let args = match parse_cli_report_args(iter) {
        Ok(a) => a,
        Err(msg) => {
            let _ = writeln!(err, "Error: {msg}");
            return 2;
        }
    };

    if args.show_help {
        let _ = writeln!(out, "{}", format_cli_report_help());
        return 0;
    }
    if args.show_version {
        let _ = writeln!(out, "gauge-cli {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }

    let now_utc = Utc::now();
    let today_date = if args.utc {
        now_utc.date_naive()
    } else {
        Local::now().date_naive()
    };
    let tz_label = if args.utc {
        "UTC".to_string()
    } else {
        Local::now().format("%:z").to_string()
    };

    // Resolve budget config early (strictly read-only) so `--compact --check-budget` knows if weekly window is needed.
    let budget_path = args
        .budget_path
        .clone()
        .or_else(BudgetStore::default_path);
    let mut budget_store = BudgetStore::new(budget_path.clone());
    let _ = budget_store.refresh();
    let bcfg = budget_store.config();

    let mut since = args.since;
    let mut until = args.until;
    if args.today {
        since = Some(today_date);
        until = Some(today_date);
    } else if let Some(days) = args.days {
        let Some(delta) = Duration::try_days(days - 1) else {
            let _ = writeln!(err, "Error: --days ({days}) is out of supported date range.");
            return 2;
        };
        since = today_date.checked_sub_signed(delta);
        if since.is_none() {
            let _ = writeln!(err, "Error: --days ({days}) exceeds representable calendar range.");
            return 2;
        }
        if until.is_none() {
            until = Some(today_date);
        }
    } else if args.compact && since.is_none() && until.is_none() {
        let need_weekly =
            args.budget_weekly.is_some() || (args.check_budget && bcfg.weekly_usd > 0.0);
        if need_weekly {
            let iso = today_date.iso_week();
            since = NaiveDate::from_isoywd_opt(iso.year(), iso.week(), chrono::Weekday::Mon)
                .or(Some(today_date));
        } else {
            since = Some(today_date);
        }
        until = Some(today_date);
    }

    if let (Some(s), Some(u)) = (since, until) {
        if s > u {
            let _ = writeln!(err, "Error: --since ({s}) cannot be after --until ({u}).");
            return 2;
        }
    }

    let discovery_filter = if args.agy_only {
        SourceDiscoveryFilter::AgyOnly
    } else if !args.agents.is_empty() {
        let joined = args.agents.join(",");
        match SourceDiscoveryFilter::parse_csv(&joined) {
            Some(f) => f,
            None => {
                let _ = writeln!(
                    err,
                    "Error: Invalid --agents '{joined}'. Expected comma-separated values from: agy, claude, codex, grok, gemini."
                );
                return 2;
            }
        }
    } else {
        SourceDiscoveryFilter::All
    };

    let sources: Vec<(SourceKind, PathBuf)> = if !args.data_dirs.is_empty() {
        args.data_dirs
            .iter()
            .map(|p| (SourceKind::infer_from_path(p), p.clone()))
            .collect()
    } else if args.single_source {
        vec![(SourceKind::Cli, IncrementalScanner::default_data_dir())]
    } else {
        IncrementalScanner::discover_data_dirs(&discovery_filter)
    };

    let explicit_data_dir = !args.data_dirs.is_empty();
    let archive_path = if args.no_archive {
        None
    } else if let Some(p) = args.archive_path.clone() {
        Some(p)
    } else if explicit_data_dir {
        None
    } else {
        UsageArchive::default_path()
    };
    let archive_enabled = archive_path.is_some();

    let pricing_path = args
        .pricing
        .clone()
        .or_else(PricingCatalog::default_override_path);
    let statusline_path = args
        .statusline_state
        .clone()
        .or_else(StatuslineReader::default_path);

    let mut scanner = IncrementalScanner::new_multi(
        sources,
        pricing_path,
        statusline_path,
        budget_path,
        archive_path,
        archive_enabled,
    )
    .with_archive_filter(discovery_filter.clone())
    .with_archive_read_only(true);

    // For `--compact` without per-session/model/workspace/explicit-date drill-down, `summary_only`
    // avoids retaining historical turn vectors and keeps peak RSS tiny while still computing active_health!
    let has_explicit_date_filter =
        args.today || args.days.is_some() || args.since.is_some() || args.until.is_some();
    let has_entity_filter =
        args.model.is_some() || args.session.is_some() || args.workspace.is_some();
    let can_summary_only = args.compact
        && !has_entity_filter
        && !has_explicit_date_filter
        && !args.utc;
    if can_summary_only {
        scanner.set_summary_only(true);
    }

    let snap = scanner.scan();
    let use_color = !args.no_color && stdout_is_tty;

    if args.view == CliView::Pricing && args.format == CliFormat::Table && !args.compact {
        let pricing_txt = render_pricing_table(
            &snap.pricing_rows,
            snap.pricing_path.as_deref(),
            use_color,
            args.redact,
        );
        let _ = writeln!(out, "{pricing_txt}");
        return 0;
    }

    // Apply CLI filters (date range, UTC/local bucketing, model, session prefix, workspace)
    let (filtered_sessions, agg) = if can_summary_only {
        // Compact fast path: `snap.agg` already holds exact `by_day[today]` & `by_week[this_week]`
        // computed via streaming `summary_only` without retaining historical turn vectors.
        (snap.sessions.clone(), snap.agg.clone())
    } else {
        filter_and_aggregate(
            &snap.sessions,
            since,
            until,
            args.utc,
            args.model.as_deref(),
            args.session.as_deref(),
            args.workspace.as_deref(),
        )
    };

    // Resolve active-session health respecting any CLI filters (and supporting `--view health --session <prefix>`
    // post-mortem inspection even if the targeted session is older than 30 minutes).
    let effective_health: Option<(ActiveSessionHealth, bool)> =
        if !has_entity_filter && !has_explicit_date_filter {
            snap.active_health.clone().map(|h| (h, true))
        } else if let Some(h) = select_active_session_health(
            filtered_sessions.iter().map(|s| (s, None)),
            scanner.pricing_catalog(),
            now_utc,
        ) {
            Some((h, true))
        } else if args.view == CliView::Health
            && args.session.is_some()
            && filtered_sessions.len() == 1
        {
            ActiveSessionHealth::from_session(&filtered_sessions[0], scanner.pricing_catalog())
                .map(|h| (h, false))
        } else {
            None
        };

    let redactor = args.redact.then(|| CliRedactor::new(&filtered_sessions, &agg));

    if args.compact {
        let line = render_compact(
            &snap,
            &agg,
            effective_health.as_ref().map(|(h, _)| h),
            today_date,
            now_utc,
        );
        let _ = writeln!(out, "{line}");
    } else {
        match args.format {
            CliFormat::Json => {
                let include_turns = args.session.is_some();
                let include_pricing = args.view == CliView::Pricing;
                let js = render_json(
                    &snap,
                    &filtered_sessions,
                    &agg,
                    effective_health.as_ref(),
                    args.sort,
                    &tz_label,
                    include_turns,
                    include_pricing,
                    redactor.as_ref(),
                    now_utc,
                );
                let _ = writeln!(out, "{js}");
            }
            CliFormat::Csv => {
                let csv = render_csv(
                    &snap,
                    &filtered_sessions,
                    &agg,
                    effective_health.as_ref(),
                    args.view,
                    args.sort,
                    args.utc,
                    redactor.as_ref(),
                    now_utc,
                );
                let _ = writeln!(out, "{csv}");
            }
            CliFormat::Table => {
                let txt = render_text(
                    &snap,
                    &filtered_sessions,
                    &agg,
                    effective_health.as_ref(),
                    &args,
                    &tz_label,
                    since,
                    until,
                    use_color,
                    redactor.as_ref(),
                    &discovery_filter,
                    scanner.pricing_catalog(),
                    now_utc,
                );
                let _ = writeln!(out, "{txt}");
            }
        }
    }

    if let Some(ref w) = snap.warning {
        let w_disp = if args.redact {
            redact_warning(w, &snap.data_dir, &snap.data_dirs)
        } else {
            w.clone()
        };
        let _ = writeln!(err, "Note: {w_disp}");
    }

    if args.check_budget || args.budget_daily.is_some() || args.budget_weekly.is_some() {
        let daily_lim = args.budget_daily.unwrap_or(bcfg.daily_usd);
        let weekly_lim = args.budget_weekly.unwrap_or(bcfg.weekly_usd);
        let warn_p = args.warn_pct.unwrap_or(bcfg.warn_pct);
        let crit_p = args.crit_pct.unwrap_or(bcfg.critical_pct);
        // Evaluate daily & weekly budgets against date-untruncated spend (while still honoring
        // agent/model/session/workspace/UTC filters) so `--today --budget-weekly ... --check-budget`
        // accurately counts Mon..today instead of silently truncating earlier days of the ISO week!
        let budget_agg_owned: Option<AggregatedStats> = if !can_summary_only && (since.is_some() || until.is_some()) {
            if !has_entity_filter && !args.utc {
                None // can borrow `snap.agg` directly with zero extra work
            } else {
                let (_, ba) = filter_and_aggregate(
                    &snap.sessions,
                    None,
                    None,
                    args.utc,
                    args.model.as_deref(),
                    args.session.as_deref(),
                    args.workspace.as_deref(),
                );
                Some(ba)
            }
        } else {
            None
        };
        let budget_agg: &AggregatedStats = if let Some(ref ba) = budget_agg_owned {
            ba
        } else if !can_summary_only && (since.is_some() || until.is_some()) && !has_entity_filter && !args.utc {
            &snap.agg
        } else {
            &agg
        };
        let (code, notes) =
            evaluate_budget_exit_code(budget_agg, today_date, daily_lim, weekly_lim, warn_p, crit_p);
        for n in notes {
            let _ = writeln!(err, "Budget: {n}");
        }
        if args.check_budget {
            return code;
        }
    }

    0
}

// ---------- Filtering & Aggregation ----------

fn turn_date(t: &TurnRecord, use_utc: bool) -> Option<NaiveDate> {
    let u = t.timestamp_utc()?;
    Some(if use_utc {
        u.date_naive()
    } else {
        u.with_timezone(&Local).date_naive()
    })
}

fn turn_hour(t: &TurnRecord, use_utc: bool) -> Option<usize> {
    let u = t.timestamp_utc()?;
    Some(if use_utc {
        u.hour() as usize
    } else {
        u.with_timezone(&Local).hour() as usize
    })
}

fn filter_and_aggregate(
    sessions: &[SessionInfo],
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
    use_utc: bool,
    model_filter: Option<&str>,
    session_filter: Option<&str>,
    workspace_filter: Option<&str>,
) -> (Vec<SessionInfo>, AggregatedStats) {
    let model_q = model_filter.map(|s| s.to_ascii_lowercase());
    let sess_q = session_filter.map(|s| s.to_ascii_lowercase());
    let ws_q = workspace_filter.map(|s| s.to_ascii_lowercase());

    let mut out_sessions = Vec::with_capacity(sessions.len());
    let need_turn_slice = since.is_some() || until.is_some() || model_q.is_some();

    for s in sessions {
        if let Some(ref sq) = sess_q {
            if !s.conversation_id.to_ascii_lowercase().starts_with(sq) {
                continue;
            }
        }
        if let Some(ref wq) = ws_q {
            if !s.workspace.to_ascii_lowercase().contains(wq) {
                continue;
            }
        }
        if !need_turn_slice {
            out_sessions.push(s.clone());
            continue;
        }

        let mut kept: Vec<TurnRecord> = Vec::new();
        let mut counts = TokenCounts::default();
        let mut models = BTreeSet::new();
        let mut first_utc: Option<DateTime<Utc>> = None;
        let mut last_utc: Option<DateTime<Utc>> = None;

        for t in s.turns.iter() {
            if let Some(ref mq) = model_q {
                if !t.model_str().to_ascii_lowercase().contains(mq) {
                    continue;
                }
            }
            if since.is_some() || until.is_some() {
                let Some(d) = turn_date(t, use_utc) else {
                    continue;
                };
                if since.is_some_and(|sd| d < sd) || until.is_some_and(|ud| d > ud) {
                    continue;
                }
            }
            counts.add_call_with_cost(
                t.input_tokens(),
                t.cache_read_tokens(),
                t.cache_write_tokens(),
                t.output_tokens(),
                t.cost_breakdown(),
            );
            models.insert(t.model_str().to_string());
            if let Some(u) = t.timestamp_utc() {
                first_utc = Some(match first_utc {
                    Some(p) if p <= u => p,
                    _ => u,
                });
                last_utc = Some(match last_utc {
                    Some(p) if p >= u => p,
                    _ => u,
                });
            }
            kept.push(*t);
        }

        if kept.is_empty() {
            continue;
        }
        let primary_model = compute_primary_model(&kept);
        let active_duration_secs = compute_active_duration_secs(&kept);
        let compaction_count = kept.iter().filter(|t| t.is_checkpoint()).count() as u32;
        let thinking_turns = kept.iter().filter(|t| t.has_thinking()).count() as u32;

        out_sessions.push(SessionInfo {
            conversation_id: s.conversation_id.clone(),
            title: s.title.clone(),
            workspace: s.workspace.clone(),
            source: s.source,
            is_archived: s.is_archived,
            is_subagent: s.is_subagent,
            parent_id: s.parent_id.clone(),
            parent_title: s.parent_title.clone(),
            turns: Arc::from(kept),
            tool_pool: Arc::clone(&s.tool_pool),
            counts,
            models,
            first_time: first_utc.map(|u| u.with_timezone(&Local)),
            last_time: last_utc.map(|u| u.with_timezone(&Local)),
            last_file_mtime_utc: s.last_file_mtime_utc,
            is_running_hint: s.is_running_hint,
            primary_model,
            active_duration_secs,
            compaction_count,
            thinking_turns,
        });
    }

    let agg = if use_utc {
        aggregate_sessions_utc(&out_sessions)
    } else {
        aggregate_sessions(&out_sessions)
    };
    (out_sessions, agg)
}

fn aggregate_sessions_utc(sessions: &[SessionInfo]) -> AggregatedStats {
    let mut agg = AggregatedStats::default();
    let mut week_days: HashMap<String, BTreeSet<String>> = HashMap::new();
    for s in sessions {
        agg.total.merge(&s.counts);
        agg.total_thinking_turns += s.thinking_turns as u64;
        agg.total_active_secs += s.active_duration_secs;

        let ws_key = if s.workspace.trim().is_empty() {
            "(unknown)".to_string()
        } else {
            s.workspace.clone()
        };
        let ws_entry = agg
            .by_workspace
            .entry(ws_key)
            .or_insert_with(|| (0, TokenCounts::default()));
        ws_entry.0 += 1;
        ws_entry.1.merge(&s.counts);

        let src_entry = agg
            .by_source
            .entry(s.source)
            .or_insert_with(|| (0, TokenCounts::default()));
        src_entry.0 += 1;
        src_entry.1.merge(&s.counts);

        let ag_entry = agg
            .by_agent
            .entry(s.source.agent_family())
            .or_insert_with(|| (0, TokenCounts::default()));
        ag_entry.0 += 1;
        ag_entry.1.merge(&s.counts);

        for t in s.turns.iter() {
            let cost = t.cost_breakdown();
            let m_entry = agg
                .by_model
                .entry(t.model_str().to_string())
                .or_default();
            m_entry.add_call_with_cost(
                t.input_tokens(),
                t.cache_read_tokens(),
                t.cache_write_tokens(),
                t.output_tokens(),
                cost,
            );
            for tool in s.turn_tool_names(t) {
                *agg.by_tool.entry(tool.to_string()).or_insert(0) += 1;
            }
            if let Some(d) = turn_date(t, true) {
                let dk = d.format("%Y-%m-%d").to_string();
                let wk = iso_week_key(d);
                let mk = d.format("%Y-%m").to_string();
                agg.by_day.entry(dk.clone()).or_default().add_call_with_cost(
                    t.input_tokens(),
                    t.cache_read_tokens(),
                    t.cache_write_tokens(),
                    t.output_tokens(),
                    cost,
                );
                agg.by_week.entry(wk.clone()).or_default().add_call_with_cost(
                    t.input_tokens(),
                    t.cache_read_tokens(),
                    t.cache_write_tokens(),
                    t.output_tokens(),
                    cost,
                );
                week_days.entry(wk).or_default().insert(dk);
                agg.by_month.entry(mk).or_default().add_call_with_cost(
                    t.input_tokens(),
                    t.cache_read_tokens(),
                    t.cache_write_tokens(),
                    t.output_tokens(),
                    cost,
                );
            }
            if let Some(h) = turn_hour(t, true) {
                if h < 24 {
                    agg.by_hour[h].add_call_with_cost(
                        t.input_tokens(),
                        t.cache_read_tokens(),
                        t.cache_write_tokens(),
                        t.output_tokens(),
                        cost,
                    );
                }
            }
        }
    }
    for (wk, ds) in week_days {
        agg.week_active_days.insert(wk, ds.len());
    }
    agg
}

// ---------- Budget Exit Code ----------

pub fn evaluate_budget_exit_code(
    agg: &AggregatedStats,
    today_date: NaiveDate,
    daily_usd: f64,
    weekly_usd: f64,
    warn_pct: f64,
    crit_pct: f64,
) -> (i32, Vec<String>) {
    let mut code = 0i32;
    let mut notes = Vec::new();
    let today_key = today_date.format("%Y-%m-%d").to_string();
    let today_cost = agg
        .by_day
        .get(&today_key)
        .map_or(0.0, |c| c.cost.total_usd());
    if daily_usd > 0.0 {
        let pct = (today_cost / daily_usd) * 100.0;
        if pct >= crit_pct {
            code = code.max(20);
            notes.push(format!(
                "CRITICAL: daily ${today_cost:.2} / ${daily_usd:.2} ({pct:.0}%)"
            ));
        } else if pct >= warn_pct {
            code = code.max(10);
            notes.push(format!(
                "WARN: daily ${today_cost:.2} / ${daily_usd:.2} ({pct:.0}%)"
            ));
        }
    }
    if weekly_usd > 0.0 {
        let week_key = iso_week_key(today_date);
        let week_cost = agg
            .by_week
            .get(&week_key)
            .map_or(0.0, |c| c.cost.total_usd());
        let pct = (week_cost / weekly_usd) * 100.0;
        if pct >= crit_pct {
            code = code.max(20);
            notes.push(format!(
                "CRITICAL: weekly ${week_cost:.2} / ${weekly_usd:.2} ({pct:.0}%)"
            ));
        } else if pct >= warn_pct {
            code = code.max(10);
            notes.push(format!(
                "WARN: weekly ${week_cost:.2} / ${weekly_usd:.2} ({pct:.0}%)"
            ));
        }
    }
    (code, notes)
}

// ---------- Redaction ----------

struct CliRedactor {
    session_ids: HashMap<String, String>,
    session_titles: HashMap<String, String>,
    workspaces: HashMap<String, String>,
}

impl CliRedactor {
    fn new(sessions: &[SessionInfo], agg: &AggregatedStats) -> Self {
        let mut session_ids = HashMap::new();
        let mut session_titles = HashMap::new();
        let mut workspaces = HashMap::new();

        let mut ws_order: Vec<(&String, u64)> = agg
            .by_workspace
            .iter()
            .filter(|(k, _)| !k.is_empty() && k.as_str() != "(unknown)" && k.as_str() != "(未知工作区)")
            .map(|(k, (_, c))| (k, c.total_tokens()))
            .collect();
        ws_order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        for (idx, (ws, _)) in ws_order.into_iter().enumerate() {
            workspaces.insert(ws.clone(), format!("Project {}", alpha_label(idx)));
        }

        let mut sess_order: Vec<&SessionInfo> = sessions.iter().collect();
        sess_order.sort_by(|a, b| b.last_time.cmp(&a.last_time).then_with(|| a.conversation_id.cmp(&b.conversation_id)));
        for (idx, s) in sess_order.into_iter().enumerate() {
            let n = idx + 1;
            session_ids.insert(s.conversation_id.clone(), format!("S-{n:03}"));
            let lbl = if s.is_subagent {
                format!("Subagent #{n}")
            } else {
                format!("Session #{n}")
            };
            session_titles.insert(s.conversation_id.clone(), lbl);
            if !s.workspace.is_empty()
                && s.workspace != "(unknown)"
                && s.workspace != "(未知工作区)"
                && !workspaces.contains_key(&s.workspace)
            {
                let wi = workspaces.len();
                workspaces.insert(s.workspace.clone(), format!("Project {}", alpha_label(wi)));
            }
        }

        Self {
            session_ids,
            session_titles,
            workspaces,
        }
    }

    fn session_id(&self, cid: &str) -> String {
        self.session_ids
            .get(cid)
            .cloned()
            .unwrap_or_else(|| "S-???".to_string())
    }

    fn session_title(&self, s: &SessionInfo) -> String {
        self.session_titles
            .get(&s.conversation_id)
            .cloned()
            .unwrap_or_else(|| "Session".to_string())
    }

    fn parent_id(&self, pid: Option<&str>) -> Option<String> {
        pid.map(|id| {
            self.session_ids
                .get(id)
                .cloned()
                .unwrap_or_else(|| "P-???".to_string())
        })
    }

    fn workspace(&self, ws: &str) -> String {
        if ws.is_empty() || ws == "(unknown)" || ws == "(未知工作区)" {
            "(unknown)".to_string()
        } else {
            self.workspaces
                .get(ws)
                .cloned()
                .unwrap_or_else(|| "Project ?".to_string())
        }
    }
}

fn alpha_label(mut idx: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'A' + (idx % 26) as u8) as char);
        if idx < 26 {
            break;
        }
        idx = idx / 26 - 1;
    }
    chars.into_iter().rev().collect()
}

fn redact_path_display(p: &Path) -> String {
    let s = p.to_string_lossy();
    let lower = s.to_ascii_lowercase();
    for needle in [
        ".gemini",
        ".claude",
        ".codex",
        ".grok",
        "antigravity",
        "pricing.json",
        "archive.json",
    ] {
        if let Some(pos) = lower.find(needle) {
            return format!("<home>/{}", s[pos..].replace('\\', "/"));
        }
    }
    p.file_name()
        .map(|f| format!("<redacted>/{}", f.to_string_lossy()))
        .unwrap_or_else(|| "<redacted>".to_string())
}

fn redact_warning(w: &str, data_dir: &Path, data_dirs: &[(SourceKind, PathBuf)]) -> String {
    let mut out = w.to_string();
    let dd = data_dir.to_string_lossy();
    if !dd.is_empty() {
        out = out.replace(dd.as_ref(), &redact_path_display(data_dir));
    }
    for (_, p) in data_dirs {
        let ps = p.to_string_lossy();
        if !ps.is_empty() {
            out = out.replace(ps.as_ref(), &redact_path_display(p));
        }
    }
    out
}

// ---------- Grouping & Sorting ----------

struct GroupedSession<'a> {
    session: &'a SessionInfo,
    counts: TokenCounts,
    last_time: Option<DateTime<Local>>,
    models: BTreeSet<String>,
    primary_model: String,
    sub_count: usize,
}

fn group_sessions<'a>(sessions: &'a [SessionInfo], should_group: bool) -> Vec<GroupedSession<'a>> {
    if !should_group {
        return sessions
            .iter()
            .map(|s| GroupedSession {
                session: s,
                counts: s.counts,
                last_time: s.last_time,
                models: s.models.clone(),
                primary_model: s.primary_model().to_string(),
                sub_count: 0,
            })
            .collect();
    }

    let mut parent_map: HashMap<(AgentFamily, &str), usize> = HashMap::new();
    let mut roots: Vec<GroupedSession<'a>> = Vec::new();
    let mut orphans: Vec<&'a SessionInfo> = Vec::new();

    for s in sessions {
        if !s.is_subagent {
            let idx = roots.len();
            parent_map.insert((s.source.agent_family(), s.conversation_id.as_str()), idx);
            roots.push(GroupedSession {
                session: s,
                counts: s.counts,
                last_time: s.last_time,
                models: s.models.clone(),
                primary_model: s.primary_model().to_string(),
                sub_count: 0,
            });
        }
    }
    for s in sessions {
        if !s.is_subagent {
            continue;
        }
        if let Some(pid) = s.parent_id.as_deref() {
            if let Some(&idx) = parent_map.get(&(s.source.agent_family(), pid)) {
                let g = &mut roots[idx];
                g.counts.merge(&s.counts);
                if s.last_time > g.last_time {
                    g.last_time = s.last_time;
                }
                for m in &s.models {
                    g.models.insert(m.clone());
                }
                g.sub_count += 1;
                continue;
            }
        }
        orphans.push(s);
    }
    for s in orphans {
        roots.push(GroupedSession {
            session: s,
            counts: s.counts,
            last_time: s.last_time,
            models: s.models.clone(),
            primary_model: s.primary_model().to_string(),
            sub_count: 0,
        });
    }
    roots
}

fn sort_grouped_sessions(rows: &mut [GroupedSession<'_>], sort_by: CliSort) {
    rows.sort_by(|a, b| match sort_by {
        CliSort::Cost => b
            .counts
            .cost
            .total_usd()
            .partial_cmp(&a.counts.cost.total_usd())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.counts.total_tokens().cmp(&a.counts.total_tokens())),
        CliSort::Total => b.counts.total_tokens().cmp(&a.counts.total_tokens()),
        CliSort::NonCached => b.counts.non_cached_tokens().cmp(&a.counts.non_cached_tokens()),
        CliSort::Hit => (a.counts.calls <= 1)
            .cmp(&(b.counts.calls <= 1))
            .then_with(|| {
                a.counts
                    .cache_hit_rate()
                    .partial_cmp(&b.counts.cache_hit_rate())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.counts.total_tokens().cmp(&a.counts.total_tokens())),
        CliSort::Output => b.counts.output_tokens.cmp(&a.counts.output_tokens),
        CliSort::Input => b.counts.input_tokens.cmp(&a.counts.input_tokens),
        CliSort::Calls => b.counts.calls.cmp(&a.counts.calls),
        CliSort::Peak => b.counts.peak_context.cmp(&a.counts.peak_context),
        CliSort::Time => b.last_time.cmp(&a.last_time),
    });
}

fn sort_sessions_refs(sessions: &[SessionInfo], sort_by: CliSort) -> Vec<&SessionInfo> {
    let mut v: Vec<&SessionInfo> = sessions.iter().collect();
    v.sort_by(|a, b| match sort_by {
        CliSort::Cost => b
            .counts
            .cost
            .total_usd()
            .partial_cmp(&a.counts.cost.total_usd())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.counts.total_tokens().cmp(&a.counts.total_tokens())),
        CliSort::Total => b.counts.total_tokens().cmp(&a.counts.total_tokens()),
        CliSort::NonCached => b.counts.non_cached_tokens().cmp(&a.counts.non_cached_tokens()),
        CliSort::Hit => (a.counts.calls <= 1)
            .cmp(&(b.counts.calls <= 1))
            .then_with(|| {
                a.counts
                    .cache_hit_rate()
                    .partial_cmp(&b.counts.cache_hit_rate())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.counts.total_tokens().cmp(&a.counts.total_tokens())),
        CliSort::Output => b.counts.output_tokens.cmp(&a.counts.output_tokens),
        CliSort::Input => b.counts.input_tokens.cmp(&a.counts.input_tokens),
        CliSort::Calls => b.counts.calls.cmp(&a.counts.calls),
        CliSort::Peak => b.counts.peak_context.cmp(&a.counts.peak_context),
        CliSort::Time => b.last_time.cmp(&a.last_time),
    });
    v
}

// ---------- Compact Renderer ----------

pub fn render_compact(
    snap: &ScanSnapshot,
    agg: &AggregatedStats,
    active_health: Option<&ActiveSessionHealth>,
    today_date: NaiveDate,
    now_utc: DateTime<Utc>,
) -> String {
    let today_key = today_date.format("%Y-%m-%d").to_string();
    let tc = agg.by_day.get(&today_key).copied().unwrap_or_default();
    let mut parts = vec![format!(
        "Gauge today={} ({})",
        fmt_compact(tc.total_tokens()),
        fmt_cost(&tc.cost, tc.calls, true)
    )];

    let model_hint = snap.active_antigravity_model_hint();
    let picked = select_primary_provider_bucket(
        &snap.quota_providers,
        snap.preferred_quota_provider(),
        model_hint,
        now_utc,
    )
    .map(|(_, b)| b)
    .or_else(|| {
        snap.statusline
            .as_ref()
            .filter(|s| s.provenance(now_utc) != QuotaProvenance::LocalEstimate)
            .and_then(|sl| sl.primary_bucket(model_hint))
    });
    if let Some(b) = picked {
        if let Some(rp) = b.effective_remaining_pct() {
            let tilde = if b.is_projected() { "~" } else { "" };
            parts.push(format!("quota={}:{}{:.0}%", b.id, tilde, rp));
        }
    }
    if let Some(hint) = active_health.and_then(|h| h.evaluate_live(now_utc).compact_cli_hint()) {
        parts.push(hint);
    }
    parts.join(" · ")
}

// ---------- Text / Table Renderer ----------

fn style(text: &str, sgr: &str, color: bool) -> String {
    if color {
        format!("\x1b[{sgr}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn char_display_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x20 || u == 0x7F {
        return 0;
    }
    if u < 0x7F {
        return 1;
    }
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

fn display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn truncate_display(s: &str, max_w: usize) -> String {
    if display_width(s) <= max_w {
        return s.to_string();
    }
    if max_w <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for c in s.chars() {
        let cw = char_display_width(c);
        if w + cw + 1 > max_w {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

fn pad_cell(s: &str, width: usize, right: bool) -> String {
    let dw = display_width(s);
    if dw >= width {
        return s.to_string();
    }
    let pad = " ".repeat(width - dw);
    if right {
        format!("{pad}{s}")
    } else {
        format!("{s}{pad}")
    }
}

fn render_table(
    headers: &[&str],
    rows: &[Vec<String>],
    right_align: &[bool],
    max_widths: Option<&[Option<usize>]>,
) -> String {
    let ncols = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| display_width(h)).collect();
    let mut clipped_rows: Vec<Vec<String>> = Vec::with_capacity(rows.len());

    for row in rows {
        let mut crow = Vec::with_capacity(ncols);
        for (i, cell) in row.iter().take(ncols).enumerate() {
            let text = match max_widths.and_then(|mw| mw.get(i).copied().flatten()) {
                Some(lim) => truncate_display(cell, lim),
                None => cell.clone(),
            };
            widths[i] = widths[i].max(display_width(&text));
            crow.push(text);
        }
        clipped_rows.push(crow);
    }

    let mut lines = Vec::with_capacity(rows.len() + 2);
    let hdr_line: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| pad_cell(h, widths[i], right_align.get(i).copied().unwrap_or(false)))
        .collect();
    lines.push(hdr_line.join("  "));
    let sep_line: Vec<String> = widths.iter().map(|&w| "-".repeat(w)).collect();
    lines.push(sep_line.join("  "));

    for row in clipped_rows {
        let formatted: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, c)| pad_cell(c, widths[i], right_align.get(i).copied().unwrap_or(false)))
            .collect();
        lines.push(formatted.join("  "));
    }
    lines.join("\n")
}

fn counts_headers(first_col: &'static str, include_cw: bool) -> (Vec<&'static str>, Vec<bool>) {
    let mut h = vec![first_col, "Calls", "Input(new)", "CacheRead"];
    let mut a = vec![false, true, true, true];
    if include_cw {
        h.push("CacheWrite");
        a.push(true);
    }
    h.extend(["Output", "Total", "Cost($)", "Hit%", "PeakCtx"]);
    a.extend([true, true, true, true, true]);
    (h, a)
}

fn format_counts_row(label: String, c: &TokenCounts, human: bool, include_cw: bool) -> Vec<String> {
    let mut row = vec![
        label,
        c.calls.to_string(),
        fmt_num(c.input_tokens, human),
        fmt_num(c.cache_read_tokens, human),
    ];
    if include_cw {
        row.push(fmt_num(c.cache_write_tokens, human));
    }
    row.extend([
        fmt_num(c.output_tokens, human),
        fmt_num(c.total_tokens(), human),
        fmt_cost(&c.cost, c.calls, human),
        format!("{:.1}%", c.cache_hit_rate()),
        fmt_num(c.peak_context, human),
    ]);
    row
}

fn fmt_dt_short(dt: Option<DateTime<Local>>, use_utc: bool) -> String {
    match dt {
        Some(t) if use_utc => t.with_timezone(&Utc).format("%Y-%m-%d %H:%M").to_string(),
        Some(t) => t.format("%Y-%m-%d %H:%M").to_string(),
        None => "-".to_string(),
    }
}

fn fmt_dt_sec(dt: Option<DateTime<Utc>>, use_utc: bool) -> String {
    match dt {
        Some(u) if use_utc => u.format("%Y-%m-%d %H:%M:%S").to_string(),
        Some(u) => u.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string(),
        None => "-".to_string(),
    }
}

fn format_health_section(
    health: &ActiveSessionHealth,
    live_mode: bool,
    redactor: Option<&CliRedactor>,
    color: bool,
    now_utc: DateTime<Utc>,
) -> Vec<String> {
    let eval = if live_mode {
        health.evaluate_live(now_utc)
    } else {
        health.evaluate_for_inspection(now_utc)
    };
    let mut out = Vec::new();
    let sev_tag = match eval.severity {
        AlertSeverity::Critical => style("CRITICAL", "1;31", color),
        AlertSeverity::Warn => style("WARN", "1;33", color),
        AlertSeverity::Normal => style("HEALTHY", "1;32", color),
    };
    let cid_disp = redactor
        .map(|r| r.session_id(&health.conversation_id))
        .unwrap_or_else(|| health.conversation_id.chars().take(12).collect());
    let title_disp = if redactor.is_some() {
        "Active Session".to_string()
    } else if health.title.trim().is_empty() {
        "(untitled)".to_string()
    } else {
        health.title.clone()
    };
    let ctx_pct =
        ((health.latest_context as f64 / health.limits.window.max(1) as f64) * 100.0).min(100.0);

    out.push(format!(
        "  Status           : {sev_tag} ({}) | Action: {}",
        eval.primary_reason_label_cn(),
        eval.action.label_cn()
    ));
    let sub_tag = if health.is_subagent { " [subagent]" } else { "" };
    out.push(format!(
        "  Active Session   : [{cid_disp}] {title_disp}{sub_tag} ({}, {}, running={})",
        health.source.label_short(),
        health.model,
        if health.is_running { "yes" } else { "no" }
    ));
    out.push(format!(
        "  Context Window   : {} / {} ({:.1}%) | Cache Hit: {:.1}% | Compactions: {}",
        fmt_compact(health.latest_context),
        fmt_compact(health.limits.window),
        ctx_pct,
        health.latest_cache_hit_pct,
        health.compaction_count
    ));
    match eval.cache_cliff {
        CacheCliffStatus::Healthy => {
            if let Some(idle) = eval.idle_secs {
                out.push(format!(
                    "  Cache TTL ({}m)   : Warm / healthy (idle {}s)",
                    health.cache_ttl_secs / 60,
                    idle
                ));
            }
        }
        CacheCliffStatus::ExpiringSoon {
            ttl_secs,
            remaining_secs,
            cold_reheat_usd,
        } => {
            out.push(format!(
                "  Cache TTL ({}m)   : EXPIRING in {}s (cold reheat est: {})",
                ttl_secs / 60,
                remaining_secs,
                if eval.savings.has_price {
                    fmt_usd_compact(cold_reheat_usd)
                } else {
                    "-".to_string()
                }
            ));
        }
        CacheCliffStatus::ExpiredIdle {
            ttl_secs,
            idle_secs,
            cold_reheat_usd,
        } => {
            out.push(format!(
                "  Cache TTL ({}m)   : EXPIRED (idle {}m, next turn cold reheat est: {})",
                ttl_secs / 60,
                idle_secs / 60,
                if eval.savings.has_price {
                    fmt_usd_compact(cold_reheat_usd)
                } else {
                    "-".to_string()
                }
            ));
        }
        CacheCliffStatus::JustHit(ev) => {
            out.push(format!(
                "  Cache Cliff      : HIT ({:.1}% -> {:.1}%, gap {}s, reheated {}, extra {})",
                ev.prev_hit_pct,
                ev.cur_hit_pct,
                ev.gap_secs,
                fmt_compact(ev.reheated_tokens),
                if eval.savings.has_price {
                    fmt_usd_compact(ev.wasted_usd)
                } else {
                    "-".to_string()
                }
            ));
        }
    }
    if let Some(bl) = eval.burn_loop {
        out.push(format!(
            "  Burn Loop        : {} consecutive spin turns (avg {} in / {} out, total {} in, est {})",
            bl.streak_turns,
            fmt_compact(bl.avg_context),
            fmt_compact(bl.avg_output),
            fmt_compact(bl.total_input_tokens),
            if eval.savings.has_price {
                fmt_usd_compact(bl.estimated_streak_usd)
            } else {
                "-".to_string()
            }
        ));
    }
    match eval.compaction {
        CompactionStatus::Normal => {}
        CompactionStatus::ApproachingTierCliff {
            current_ctx,
            tier_cliff,
            pct,
        } => {
            out.push(format!(
                "  Pricing Tier     : Approaching {} cliff ({} / {:.0}%)",
                fmt_compact(tier_cliff),
                fmt_compact(current_ctx),
                pct
            ));
        }
        CompactionStatus::ExceededTierCliff {
            current_ctx,
            tier_cliff,
            pct,
        } => {
            out.push(format!(
                "  Pricing Tier     : EXCEEDED {} cliff ({} / {:.0}% — paying higher long-context tier)",
                fmt_compact(tier_cliff),
                fmt_compact(current_ctx),
                pct
            ));
        }
        CompactionStatus::NearCompaction {
            current_ctx,
            limit_ctx,
            pct,
            compactions,
            ..
        } => {
            out.push(format!(
                "  Compaction Risk  : {} / {} ({:.0}%, prior compactions={})",
                fmt_compact(current_ctx),
                fmt_compact(limit_ctx),
                pct,
                compactions
            ));
        }
    }
    let s = eval.savings;
    if s.compact_save_tokens > 0 || s.new_session_save_tokens > 0 {
        let cmp_usd = if s.has_price {
            fmt_usd_compact(s.compact_save_usd)
        } else {
            "-".to_string()
        };
        let new_usd = if s.has_price {
            fmt_usd_compact(s.new_session_save_usd)
        } else {
            "-".to_string()
        };
        out.push(format!(
            "  Est. Savings ({}t): /compact saves {} ({} tok) | New Session saves {} ({} tok)",
            s.horizon_turns,
            cmp_usd,
            fmt_compact(s.compact_save_tokens),
            new_usd,
            fmt_compact(s.new_session_save_tokens),
        ));
    }
    if eval.action != HealthAction::None {
        out.push(format!("  Recommendation   : {}", eval.recommendation_detail_cn()));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_text(
    snap: &ScanSnapshot,
    sessions: &[SessionInfo],
    agg: &AggregatedStats,
    effective_health: Option<&(ActiveSessionHealth, bool)>,
    args: &CliReportArgs,
    tz_label: &str,
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
    color: bool,
    redactor: Option<&CliRedactor>,
    discovery_filter: &SourceDiscoveryFilter,
    pricing: &PricingCatalog,
    now_utc: DateTime<Utc>,
) -> String {
    let total = &agg.total;
    let include_cw = total.cache_write_tokens > 0;
    let human = args.human;
    let mut out = Vec::new();

    let hdr_tag = if args.redact {
        "Read-Only, Redacted"
    } else {
        "Read-Only"
    };
    out.push(style(
        &format!("Gauge Quota & Token Usage [{hdr_tag}]"),
        "1;36",
        color,
    ));
    let dir_list: Vec<String> = if snap.data_dirs.is_empty() {
        vec![if args.redact {
            redact_path_display(&snap.data_dir)
        } else {
            snap.data_dir.display().to_string()
        }]
    } else {
        snap.data_dirs
            .iter()
            .map(|(_, p)| {
                if args.redact {
                    redact_path_display(p)
                } else {
                    p.display().to_string()
                }
            })
            .collect()
    };
    out.push(format!("Data Dir : {}", dir_list.join(", ")));

    let mut scope_parts = vec![format!("TZ={tz_label}")];
    if since.is_some() || until.is_some() {
        let s = since.map_or("*".to_string(), |d| d.to_string());
        let u = until.map_or("*".to_string(), |d| d.to_string());
        scope_parts.push(format!("Date={s}..{u}"));
    }
    match discovery_filter {
        SourceDiscoveryFilter::All => {}
        SourceDiscoveryFilter::AgyOnly => scope_parts.push("Agents=antigravity".to_string()),
        SourceDiscoveryFilter::Families(fams) => {
            let names: Vec<&str> = fams.iter().map(|f| f.as_str()).collect();
            scope_parts.push(format!("Agents={}", names.join(",")));
        }
    }
    if let Some(ref m) = args.model {
        scope_parts.push(format!("Model~={m}"));
    }
    if let Some(ref s) = args.session {
        if args.redact {
            scope_parts.push("Session=<redacted>".to_string());
        } else {
            scope_parts.push(format!("Session={s}*"));
        }
    }
    if let Some(ref w) = args.workspace {
        if args.redact {
            scope_parts.push("Workspace=<redacted>".to_string());
        } else {
            scope_parts.push(format!("Workspace~={w}"));
        }
    }
    if snap.archived_sessions_count > 0 {
        scope_parts.push(format!("Archived={}", snap.archived_sessions_count));
    }
    out.push(format!("Scope    : {}", scope_parts.join(", ")));
    out.push(String::new());

    if args.view == CliView::Health {
        out.push(style("Active Session Avalanche Guard Radar", "1;33", color));
        if let Some((h, live_mode)) = effective_health {
            let eval = if *live_mode {
                h.evaluate_live(now_utc)
            } else {
                h.evaluate_for_inspection(now_utc)
            };
            if eval.is_live_active || !*live_mode {
                out.extend(format_health_section(h, *live_mode, redactor, color, now_utc));
            } else {
                out.push("  No live active session detected in the last 30 minutes.".to_string());
            }
        } else {
            out.push("  No live active session detected in the last 30 minutes.".to_string());
        }
        return out.join("\n");
    }

    if sessions.is_empty() {
        out.push("No matching token usage records found.".to_string());
        return out.join("\n");
    }

    // Overview block
    out.push(style("Overview", "1;33", color));
    let sub_cnt = sessions.iter().filter(|s| s.is_subagent).count();
    let root_cnt = sessions.len().saturating_sub(sub_cnt);
    let sess_str = if sub_cnt > 0 {
        format!("{root_cnt} (+{sub_cnt} subagents)")
    } else {
        sessions.len().to_string()
    };
    out.push(format!(
        "  Sessions         : {sess_str} (LLM calls: {})",
        fmt_commas(total.calls)
    ));
    out.push(format!(
        "  Input (uncached) : {}",
        fmt_num(total.input_tokens, human)
    ));
    out.push(format!(
        "  Cache Read       : {} (Hit Rate: {:.1}%)",
        fmt_num(total.cache_read_tokens, human),
        total.cache_hit_rate()
    ));
    if include_cw {
        out.push(format!(
            "  Cache Write      : {}",
            fmt_num(total.cache_write_tokens, human)
        ));
    }
    out.push(format!(
        "  Total Input      : {} (Input + Cache)",
        fmt_num(total.total_input(), human)
    ));
    out.push(format!(
        "  Output           : {}",
        fmt_num(total.output_tokens, human)
    ));
    out.push(format!(
        "  Total Tokens     : {} (Non-cached: {})",
        fmt_num(total.total_tokens(), human),
        fmt_num(total.non_cached_tokens(), human)
    ));
    out.push(format!(
        "  Peak Context     : {}",
        fmt_num(total.peak_context, human)
    ));
    out.push(format!(
        "  Estimated Cost   : {} (Input {} / Cache {} / Output {}; Cache Saved: {})",
        fmt_cost(&total.cost, total.calls, human),
        fmt_usd(total.cost.input_plus_write_usd(), human),
        fmt_usd(total.cost.cache_read_usd, human),
        fmt_usd(total.cost.output_usd, human),
        fmt_usd(total.cost.cache_saved_usd, human),
    ));
    if agg.total_active_secs > 0 {
        let tool_total: u64 = agg.by_tool.values().sum();
        out.push(format!(
            "  Activity         : Active ~{} | Thinking Turns: {}/{} | Tool Calls: {}",
            fmt_duration_short(agg.total_active_secs),
            agg.total_thinking_turns,
            total.calls,
            fmt_commas(tool_total)
        ));
    }
    if let Some(qline) = format_quota_overview_line(&snap.quota_providers, snap.statusline.as_ref(), now_utc) {
        out.push(format!("  Official Quota   : {qline}"));
    }

    // Active Session Guard block when an active session is alerted (or in `--view all`)
    if let Some((h, true)) = effective_health {
        let eval = h.evaluate_live(now_utc);
        if eval.is_live_active
            && (eval.severity != AlertSeverity::Normal || args.view == CliView::All)
        {
            out.push(String::new());
            out.push(style("Active Session Guard", "1;33", color));
            out.extend(format_health_section(h, true, redactor, color, now_utc));
        }
    }

    // Single-session turn-by-turn detail when `--session` matches 1 session
    if args.session.is_some() && sessions.len() == 1 {
        let s = &sessions[0];
        let (miss_cnt, miss_tok) = s.cache_miss_stats();
        let sid_disp = redactor
            .map(|r| r.session_id(&s.conversation_id))
            .unwrap_or_else(|| s.conversation_id.clone());
        let title_disp = redactor
            .map(|r| r.session_title(s))
            .unwrap_or_else(|| s.title.clone());
        let ws_disp = redactor
            .map(|r| r.workspace(&s.workspace))
            .unwrap_or_else(|| s.workspace.clone());
        out.push(String::new());
        out.push(style(&format!("Session Detail: {sid_disp}"), "1;33", color));
        out.push(format!("  Title     : {title_disp}"));
        out.push(format!(
            "  Source    : {} ({})",
            s.source.as_str(),
            s.source.family_label()
        ));
        if s.is_subagent && s.parent_id.is_some() {
            let p_lbl = if let Some(r) = redactor {
                r.parent_id(s.parent_id.as_deref())
                    .unwrap_or_else(|| "P-???".to_string())
            } else {
                let pid = s.parent_id.as_deref().unwrap_or("-");
                let pid_short: String = pid.chars().take(8).collect();
                if s.parent_title.is_empty() {
                    pid_short
                } else {
                    format!("{pid_short} ({})", s.parent_title)
                }
            };
            out.push(format!("  Parent    : {p_lbl}"));
        }
        out.push(format!("  Workspace : {ws_disp}"));
        out.push(format!(
            "  Range     : {} -> {}",
            fmt_dt_sec(s.first_time.map(|t| t.with_timezone(&Utc)), args.utc),
            fmt_dt_sec(s.last_time.map(|t| t.with_timezone(&Utc)), args.utc),
        ));
        out.push(format!(
            "  Est. Cost : {} (Cache Saved: {})",
            fmt_cost(&s.counts.cost, s.counts.calls, human),
            fmt_usd(s.counts.cost.cache_saved_usd, human),
        ));
        if s.compaction_count > 0 || miss_cnt > 0 {
            let mut evs = Vec::new();
            if s.compaction_count > 0 {
                evs.push(format!("Compactions={}", s.compaction_count));
            }
            if miss_cnt > 0 {
                evs.push(format!(
                    "CacheMisses={miss_cnt} ({} uncached)",
                    fmt_num(miss_tok, human)
                ));
            }
            out.push(format!("  Events    : {}", evs.join(", ")));
        }
        if let Some(hm) = ActiveSessionHealth::from_session(s, pricing) {
            if let Some(strip) = hm.evaluate_for_inspection(now_utc).session_strip_summary() {
                out.push(format!("  Health    : {strip}"));
            }
        }
        out.push(String::new());

        let mut th = vec!["Step", "Time", "Gap", "Model", "Input(new)", "CacheRead"];
        let mut ta = vec![true, false, true, false, true, true];
        if include_cw {
            th.push("CacheWrite");
            ta.push(true);
        }
        th.extend(["Output", "CtxSize", "Cost($)", "Hit%"]);
        ta.extend([true, true, true, true]);

        let mut trows = Vec::with_capacity(s.turns.len());
        let mut prev_ms: Option<i64> = None;
        for t in s.turns.iter() {
            let gap = match (prev_ms, t.timestamp_ms()) {
                (Some(p), Some(c)) if c >= p => {
                    let g = fmt_gap((c - p) / 1000);
                    if g.is_empty() { "-".to_string() } else { g }
                }
                _ => "-".to_string(),
            };
            if let Some(ms) = t.timestamp_ms() {
                prev_ms = Some(ms);
            }
            let mut r = vec![
                if t.step_index() >= 0 {
                    t.step_index().to_string()
                } else {
                    "-".to_string()
                },
                fmt_dt_sec(t.timestamp_utc(), args.utc),
                gap,
                t.model_str().to_string(),
                fmt_num(t.input_tokens(), human),
                fmt_num(t.cache_read_tokens(), human),
            ];
            if include_cw {
                r.push(fmt_num(t.cache_write_tokens(), human));
            }
            let cb = t.cost_breakdown();
            r.extend([
                fmt_num(t.output_tokens(), human),
                fmt_num(t.total_input(), human),
                fmt_cost(&cb, 1, human),
                format!("{:.1}%", t.cache_hit_rate()),
            ]);
            trows.push(r);
        }
        out.push(render_table(&th, &trows, &ta, None));
        return out.join("\n");
    }

    let show_sources = matches!(args.view, CliView::All | CliView::Sources);
    let show_tools = matches!(args.view, CliView::All | CliView::Tools);
    let show_model = matches!(args.view, CliView::Summary | CliView::All | CliView::Model);
    let show_monthly = matches!(args.view, CliView::All | CliView::Monthly);
    let show_weekly = matches!(args.view, CliView::All | CliView::Weekly);
    let show_daily = matches!(args.view, CliView::Summary | CliView::All | CliView::Daily);
    let show_hourly = matches!(args.view, CliView::All | CliView::Hourly);
    let show_workspace = matches!(args.view, CliView::All | CliView::Workspace);
    let show_sessions = matches!(args.view, CliView::Summary | CliView::All | CliView::Session);

    if show_sources && !agg.by_source.is_empty() {
        out.push(String::new());
        out.push(style("By Source", "1;33", color));
        let mut sh = vec!["Source", "Agent", "Sessions", "Calls", "Input(new)", "CacheRead"];
        let mut sa = vec![false, false, true, true, true, true];
        if include_cw {
            sh.push("CacheWrite");
            sa.push(true);
        }
        sh.extend(["Output", "Total", "Cost($)", "Hit%", "PeakCtx"]);
        sa.extend([true, true, true, true, true]);
        let mut items: Vec<(SourceKind, usize, TokenCounts)> = agg
            .by_source
            .iter()
            .map(|(&k, &(cnt, c))| (k, cnt, c))
            .collect();
        items.sort_by(|a, b| b.2.total_tokens().cmp(&a.2.total_tokens()).then_with(|| a.0.cmp(&b.0)));
        let rows: Vec<Vec<String>> = items
            .into_iter()
            .map(|(sk, cnt, c)| {
                let mut r = vec![
                    sk.as_str().to_string(),
                    sk.family_label().to_string(),
                    cnt.to_string(),
                    c.calls.to_string(),
                    fmt_num(c.input_tokens, human),
                    fmt_num(c.cache_read_tokens, human),
                ];
                if include_cw {
                    r.push(fmt_num(c.cache_write_tokens, human));
                }
                r.extend([
                    fmt_num(c.output_tokens, human),
                    fmt_num(c.total_tokens(), human),
                    fmt_cost(&c.cost, c.calls, human),
                    format!("{:.1}%", c.cache_hit_rate()),
                    fmt_num(c.peak_context, human),
                ]);
                r
            })
            .collect();
        out.push(render_table(&sh, &rows, &sa, None));
    }

    if show_tools && !agg.by_tool.is_empty() {
        out.push(String::new());
        out.push(style("By Tool Calls", "1;33", color));
        let mut items: Vec<(&String, u64)> = agg.by_tool.iter().map(|(k, &v)| (k, v)).collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let tot_tc: u64 = items.iter().map(|(_, v)| *v).sum::<u64>().max(1);
        let rows: Vec<Vec<String>> = items
            .into_iter()
            .take(25)
            .map(|(name, cnt)| {
                vec![
                    name.clone(),
                    cnt.to_string(),
                    format!("{:5.1}%", (cnt as f64 / tot_tc as f64) * 100.0),
                ]
            })
            .collect();
        out.push(render_table(&["Tool", "Calls", "Share%"], &rows, &[false, true, true], None));
    }

    if show_model {
        out.push(String::new());
        out.push(style("By Model", "1;33", color));
        let (h, a) = counts_headers("Model", include_cw);
        let mut primary: Vec<(&String, &TokenCounts)> = agg
            .by_model
            .iter()
            .filter(|(k, _)| !is_compaction_model(k))
            .collect();
        primary.sort_by_key(|a| std::cmp::Reverse(a.1.total_tokens()));
        let mut rows: Vec<Vec<String>> = primary
            .into_iter()
            .map(|(k, v)| format_counts_row(k.clone(), v, human, include_cw))
            .collect();
        for (k, v) in agg.by_model.iter().filter(|(k, _)| is_compaction_model(k)) {
            rows.push(format_counts_row(
                format!("{k} (secondary)"),
                v,
                human,
                include_cw,
            ));
        }
        out.push(render_table(&h, &rows, &a, None));
    }

    if show_monthly && !agg.by_month.is_empty() {
        out.push(String::new());
        out.push(style("By Month", "1;33", color));
        let (h, a) = counts_headers("Month", include_cw);
        let rows: Vec<Vec<String>> = agg
            .by_month
            .iter()
            .rev()
            .map(|(k, v)| format_counts_row(k.clone(), v, human, include_cw))
            .collect();
        out.push(render_table(&h, &rows, &a, None));
    }

    if show_weekly && !agg.by_week.is_empty() {
        out.push(String::new());
        out.push(style("By Week (ISO Mon-Sun)", "1;33", color));
        let (h, a) = counts_headers("Week", include_cw);
        let rows: Vec<Vec<String>> = agg
            .by_week
            .iter()
            .rev()
            .map(|(k, v)| {
                let lbl = format!("{k} ({})", iso_week_range_label(k));
                format_counts_row(lbl, v, human, include_cw)
            })
            .collect();
        out.push(render_table(&h, &rows, &a, None));
    }

    if show_daily && !agg.by_day.is_empty() {
        out.push(String::new());
        out.push(style("By Date", "1;33", color));
        let (h, a) = counts_headers("Date", include_cw);
        let mut items: Vec<(&String, &TokenCounts)> = agg.by_day.iter().rev().collect();
        if args.view == CliView::Summary && args.limit > 0 && items.len() > args.limit {
            items.truncate(args.limit);
        }
        let rows: Vec<Vec<String>> = items
            .into_iter()
            .map(|(k, v)| format_counts_row(k.clone(), v, human, include_cw))
            .collect();
        out.push(render_table(&h, &rows, &a, None));
    }

    if show_hourly {
        let active_h: Vec<(usize, &TokenCounts)> = agg
            .by_hour
            .iter()
            .enumerate()
            .filter(|(_, c)| c.calls > 0)
            .collect();
        if !active_h.is_empty() {
            out.push(String::new());
            out.push(style("By Hour of Day", "1;33", color));
            let (h, a) = counts_headers("Hour", include_cw);
            let rows: Vec<Vec<String>> = active_h
                .into_iter()
                .map(|(hr, v)| format_counts_row(format!("{hr:02}:00"), v, human, include_cw))
                .collect();
            out.push(render_table(&h, &rows, &a, None));
        }
    }

    if show_workspace && !agg.by_workspace.is_empty() {
        out.push(String::new());
        out.push(style("By Workspace", "1;33", color));
        let mut items: Vec<(&String, usize, &TokenCounts)> = agg
            .by_workspace
            .iter()
            .map(|(k, (cnt, c))| (k, *cnt, c))
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.2.total_tokens()));
        let mut wh = vec!["Workspace", "Sessions", "Calls", "Input(new)", "CacheRead"];
        let mut wa = vec![false, true, true, true, true];
        let mut wmw = vec![Some(44), None, None, None, None];
        if include_cw {
            wh.push("CacheWrite");
            wa.push(true);
            wmw.push(None);
        }
        wh.extend(["Output", "Total", "Cost($)", "Hit%"]);
        wa.extend([true, true, true, true]);
        wmw.extend([None, None, None, None]);
        let rows: Vec<Vec<String>> = items
            .into_iter()
            .map(|(ws, cnt, c)| {
                let ws_disp = redactor
                    .map(|r| r.workspace(ws))
                    .unwrap_or_else(|| ws.clone());
                let mut r = vec![
                    ws_disp,
                    cnt.to_string(),
                    c.calls.to_string(),
                    fmt_num(c.input_tokens, human),
                    fmt_num(c.cache_read_tokens, human),
                ];
                if include_cw {
                    r.push(fmt_num(c.cache_write_tokens, human));
                }
                r.extend([
                    fmt_num(c.output_tokens, human),
                    fmt_num(c.total_tokens(), human),
                    fmt_cost(&c.cost, c.calls, human),
                    format!("{:.1}%", c.cache_hit_rate()),
                ]);
                r
            })
            .collect();
        out.push(render_table(&wh, &rows, &wa, Some(&wmw)));
    }

    if show_sessions {
        let should_group = !args.show_subagents && args.model.is_none() && args.session.is_none();
        let mut grouped = group_sessions(sessions, should_group);
        sort_grouped_sessions(&mut grouped, args.sort);
        let total_cnt = grouped.len();
        let take_n = if args.view == CliView::Session || args.limit == 0 {
            total_cnt
        } else {
            args.limit.min(total_cnt)
        };
        out.push(String::new());
        let title_suffix = if take_n < total_cnt {
            format!(" (showing {take_n}/{total_cnt}, sort={})", args.sort.as_str())
        } else {
            format!(" ({total_cnt}, sort={})", args.sort.as_str())
        };
        out.push(style(&format!("Sessions{title_suffix}"), "1;33", color));
        let has_non_agy = sessions
            .iter()
            .any(|s| s.source.agent_family() != AgentFamily::Antigravity);

        let mut sh = vec!["ID"];
        let mut sa = vec![false];
        let mut smw = vec![Some(8)];
        if has_non_agy {
            sh.push("Src");
            sa.push(false);
            smw.push(Some(6));
        }
        sh.extend(["Last Active", "Calls", "Model", "Hit%", "Input(new)", "CacheRead"]);
        sa.extend([false, true, false, true, true, true]);
        smw.extend([Some(16), None, None, None, None, None]);
        if include_cw {
            sh.push("CacheWrite");
            sa.push(true);
            smw.push(None);
        }
        sh.extend(["Output", "Total", "Cost($)", "PeakCtx", "Title"]);
        sa.extend([true, true, true, true, false]);
        smw.extend([None, None, None, None, Some(42)]);

        let mut srows = Vec::with_capacity(take_n);
        for g in grouped.into_iter().take(take_n) {
            let s = g.session;
            let real_models: Vec<&String> = g
                .models
                .iter()
                .filter(|m| !is_compaction_model(m))
                .collect();
            let model_disp = if real_models.len() <= 1 {
                g.primary_model
            } else {
                format!("{}+{}", g.primary_model, real_models.len() - 1)
            };
            let base_title = redactor
                .map(|r| r.session_title(s))
                .unwrap_or_else(|| s.title.clone());
            let title_cell = if g.sub_count > 0 {
                let suffix = format!(" (+{} sub)", g.sub_count);
                let cut = truncate_display(&base_title, 42usize.saturating_sub(display_width(&suffix)).max(8));
                format!("{cut}{suffix}")
            } else if s.is_subagent {
                format!("↳ {base_title}")
            } else {
                base_title
            };
            let id_cell = redactor
                .map(|r| r.session_id(&s.conversation_id))
                .unwrap_or_else(|| s.conversation_id.chars().take(8).collect());
            let mut row = vec![id_cell];
            if has_non_agy {
                row.push(s.source.label_short().to_string());
            }
            row.extend([
                fmt_dt_short(g.last_time, args.utc),
                g.counts.calls.to_string(),
                model_disp,
                format!("{:.1}%", g.counts.cache_hit_rate()),
                fmt_num(g.counts.input_tokens, human),
                fmt_num(g.counts.cache_read_tokens, human),
            ]);
            if include_cw {
                row.push(fmt_num(g.counts.cache_write_tokens, human));
            }
            row.extend([
                fmt_num(g.counts.output_tokens, human),
                fmt_num(g.counts.total_tokens(), human),
                fmt_cost(&g.counts.cost, g.counts.calls, human),
                fmt_num(g.counts.peak_context, human),
                title_cell,
            ]);
            srows.push(row);
        }
        out.push(render_table(&sh, &srows, &sa, Some(&smw)));
    }

    out.join("\n")
}

fn format_quota_overview_line(
    providers: &[ProviderQuotaSnapshot],
    statusline: Option<&StatuslineSnapshot>,
    now_utc: DateTime<Utc>,
) -> Option<String> {
    if let Some(sl) = statusline.filter(|s| !s.buckets.is_empty()) {
        let mut parts = Vec::new();
        for b in sl.buckets.iter().filter(|b| !b.disabled).take(3) {
            if let Some(rp) = b.effective_remaining_pct() {
                let rem = b
                    .live_remaining_secs(sl.captured_at_utc, now_utc)
                    .map(|s| format!(" ({})", fmt_countdown(s)))
                    .unwrap_or_default();
                let tilde = if b.is_projected() { "~" } else { "" };
                parts.push(format!("{}={}{:.0}%{}", b.id, tilde, rp, rem));
            }
        }
        if !parts.is_empty() {
            let prov = sl.provenance(now_utc).label_cn();
            return Some(format!("{} ({prov})", parts.join(", ")));
        }
    }
    for p in providers {
        if p.provenance(now_utc) == QuotaProvenance::LocalEstimate {
            continue;
        }
        let mut parts = Vec::new();
        for b in p.buckets.iter().filter(|b| !b.disabled).take(3) {
            if let Some(rp) = b.effective_remaining_pct() {
                parts.push(format!("{}={:.0}%", b.label, rp));
            }
        }
        if !parts.is_empty() {
            return Some(format!("{} ({})", parts.join(", "), p.provider.label_short()));
        }
    }
    None
}

fn render_pricing_table(
    rows_data: &[PricingTableRow],
    override_path: Option<&Path>,
    color: bool,
    redact: bool,
) -> String {
    let mut out = vec![style("API Pricing Table (USD / 1M tokens)", "1;33", color)];
    if let Some(p) = override_path {
        let exists = p.is_file();
        let disp = if redact {
            redact_path_display(p)
        } else {
            p.display().to_string()
        };
        out.push(format!(
            "Override : {disp} ({})",
            if exists { "loaded" } else { "not created yet" }
        ));
    }
    out.push(String::new());
    let rows: Vec<Vec<String>> = rows_data
        .iter()
        .map(|r| match r.rate {
            Some(rate) => vec![
                r.model.clone(),
                r.source.label_cn().to_string(),
                r.matched_rule.clone(),
                format!("${}", fmt_rate_plain(rate.input)),
                format!("${}", fmt_rate_plain(rate.cache_read)),
                format!("${}", fmt_rate_plain(rate.cache_write)),
                format!("${}", fmt_rate_plain(rate.output)),
            ],
            None => vec![
                r.model.clone(),
                r.source.label_cn().to_string(),
                r.matched_rule.clone(),
                "-".to_string(),
                "-".to_string(),
                "-".to_string(),
                "-".to_string(),
            ],
        })
        .collect();
    out.push(render_table(
        &["Model / Rule", "Source", "Matched", "Input", "CacheRead", "CacheWrite", "Output"],
        &rows,
        &[false, false, false, true, true, true, true],
        None,
    ));
    out.join("\n")
}

// ---------- JSON Renderer ----------

fn counts_to_json(c: &TokenCounts) -> Value {
    json!({
        "calls": c.calls,
        "input_tokens": c.input_tokens,
        "cache_read_tokens": c.cache_read_tokens,
        "cache_write_tokens": c.cache_write_tokens,
        "total_input_tokens": c.total_input(),
        "output_tokens": c.output_tokens,
        "total_tokens": c.total_tokens(),
        "non_cached_tokens": c.non_cached_tokens(),
        "cache_hit_rate_pct": (c.cache_hit_rate() * 100.0).round() / 100.0,
        "peak_context": c.peak_context,
        "cost_usd": (c.cost.total_usd() * 1_000_000.0).round() / 1_000_000.0,
        "cache_saved_usd": (c.cost.cache_saved_usd * 1_000_000.0).round() / 1_000_000.0,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_json(
    snap: &ScanSnapshot,
    sessions: &[SessionInfo],
    agg: &AggregatedStats,
    effective_health: Option<&(ActiveSessionHealth, bool)>,
    sort_by: CliSort,
    tz_label: &str,
    include_turns: bool,
    include_pricing: bool,
    redactor: Option<&CliRedactor>,
    now_utc: DateTime<Utc>,
) -> String {
    let ordered = sort_sessions_refs(sessions, sort_by);
    let sessions_json: Vec<Value> = ordered
        .into_iter()
        .map(|s| {
            let (cid, title, ws, pid, ptitle) = if let Some(r) = redactor {
                (
                    r.session_id(&s.conversation_id),
                    r.session_title(s),
                    r.workspace(&s.workspace),
                    r.parent_id(s.parent_id.as_deref()),
                    None::<String>,
                )
            } else {
                (
                    s.conversation_id.clone(),
                    s.title.clone(),
                    s.workspace.clone(),
                    s.parent_id.clone(),
                    (!s.parent_title.is_empty()).then(|| s.parent_title.clone()),
                )
            };
            let mut obj = Map::new();
            obj.insert("conversation_id".into(), json!(cid));
            obj.insert("title".into(), json!(title));
            obj.insert("workspace".into(), json!(ws));
            obj.insert("source".into(), json!(s.source.as_str()));
            obj.insert("agent".into(), json!(s.source.agent_family().as_str()));
            obj.insert("is_archived".into(), json!(s.is_archived));
            obj.insert("is_subagent".into(), json!(s.is_subagent));
            obj.insert("parent_id".into(), json!(pid));
            obj.insert("parent_title".into(), json!(ptitle));
            obj.insert("active_duration_secs".into(), json!(s.active_duration_secs));
            obj.insert("thinking_turns".into(), json!(s.thinking_turns));
            obj.insert("tool_counts".into(), json!(s.tool_counts()));
            obj.insert("models".into(), json!(s.models.iter().collect::<Vec<_>>()));
            obj.insert("first_time".into(), json!(s.first_time.map(|t| t.to_rfc3339())));
            obj.insert("last_time".into(), json!(s.last_time.map(|t| t.to_rfc3339())));
            if let Value::Object(cm) = counts_to_json(&s.counts) {
                for (k, v) in cm {
                    obj.insert(k, v);
                }
            }
            if include_turns {
                let turns_v: Vec<Value> = s
                    .turns
                    .iter()
                    .map(|t| {
                        json!({
                            "step_index": t.step_index(),
                            "timestamp": t.timestamp_utc().map(|u| u.to_rfc3339()),
                            "model": t.model_str(),
                            "is_checkpoint": t.is_checkpoint(),
                            "input_tokens": t.input_tokens(),
                            "cache_read_tokens": t.cache_read_tokens(),
                            "cache_write_tokens": t.cache_write_tokens(),
                            "cache_write_1h_tokens": t.cache_write_1h_tokens(),
                            "total_input_tokens": t.total_input(),
                            "output_tokens": t.output_tokens(),
                            "reasoning_tokens": t.reasoning_tokens(),
                            "total_tokens": t.total_tokens(),
                            "cache_hit_rate_pct": (t.cache_hit_rate() * 100.0).round() / 100.0,
                            "cost_usd": (t.cost_total_usd() * 1_000_000.0).round() / 1_000_000.0,
                        })
                    })
                    .collect();
                obj.insert("turns".into(), Value::Array(turns_v));
            }
            Value::Object(obj)
        })
        .collect();

    let mut by_ws = Map::new();
    for (k, (cnt, c)) in &agg.by_workspace {
        let key = redactor.map(|r| r.workspace(k)).unwrap_or_else(|| k.clone());
        let mut m = Map::new();
        m.insert("sessions".into(), json!(cnt));
        if let Value::Object(cm) = counts_to_json(c) {
            m.extend(cm);
        }
        by_ws.insert(key, Value::Object(m));
    }

    let mut by_src = Map::new();
    for (sk, (cnt, c)) in &agg.by_source {
        let mut m = Map::new();
        m.insert("sessions".into(), json!(cnt));
        if let Value::Object(cm) = counts_to_json(c) {
            m.extend(cm);
        }
        by_src.insert(sk.as_str().to_string(), Value::Object(m));
    }

    let mut by_agent = Map::new();
    for (af, (cnt, c)) in &agg.by_agent {
        let mut m = Map::new();
        m.insert("sessions".into(), json!(cnt));
        if let Value::Object(cm) = counts_to_json(c) {
            m.extend(cm);
        }
        by_agent.insert(af.as_str().to_string(), Value::Object(m));
    }

    let by_model: Map<String, Value> = agg
        .by_model
        .iter()
        .map(|(k, v)| (k.clone(), counts_to_json(v)))
        .collect();
    let by_date: Map<String, Value> = agg
        .by_day
        .iter()
        .map(|(k, v)| (k.clone(), counts_to_json(v)))
        .collect();
    let by_week: Map<String, Value> = agg
        .by_week
        .iter()
        .map(|(k, v)| {
            let mut m = Map::new();
            m.insert("label".into(), json!(format!("{k} ({})", iso_week_range_label(k))));
            m.insert(
                "active_days".into(),
                json!(agg.week_active_days.get(k).copied().unwrap_or(0)),
            );
            if let Value::Object(cm) = counts_to_json(v) {
                m.extend(cm);
            }
            (k.clone(), Value::Object(m))
        })
        .collect();
    let by_month: Map<String, Value> = agg
        .by_month
        .iter()
        .map(|(k, v)| (k.clone(), counts_to_json(v)))
        .collect();
    let by_hour: Map<String, Value> = agg
        .by_hour
        .iter()
        .enumerate()
        .filter(|(_, c)| c.calls > 0)
        .map(|(h, c)| (format!("{h:02}"), counts_to_json(c)))
        .collect();

    let active_health_json = effective_health.and_then(|(h, live_mode)| {
        let eval = if *live_mode {
            h.evaluate_live(now_utc)
        } else {
            h.evaluate_for_inspection(now_utc)
        };
        if *live_mode && !eval.is_live_active {
            return None;
        }
        let cid = redactor
            .map(|r| r.session_id(&h.conversation_id))
            .unwrap_or_else(|| h.conversation_id.clone());
        let title = if redactor.is_some() {
            "Active Session".to_string()
        } else {
            h.title.clone()
        };
        Some(eval.to_json(h, &cid, &title))
    });

    let warnings: Vec<String> = snap
        .warning
        .iter()
        .map(|w| {
            if redactor.is_some() {
                redact_warning(w, &snap.data_dir, &snap.data_dirs)
            } else {
                w.clone()
            }
        })
        .collect();

    let data_dir_disp = if redactor.is_some() {
        redact_path_display(&snap.data_dir)
    } else {
        snap.data_dir.display().to_string()
    };
    let data_dirs_disp: Vec<String> = if snap.data_dirs.is_empty() {
        vec![data_dir_disp.clone()]
    } else {
        snap.data_dirs
            .iter()
            .map(|(_, p)| {
                if redactor.is_some() {
                    redact_path_display(p)
                } else {
                    p.display().to_string()
                }
            })
            .collect()
    };

    let mut payload_obj = match json!({
        "data_dir": data_dir_disp,
        "data_dirs": data_dirs_disp,
        "timezone": tz_label,
        "redacted": redactor.is_some(),
        "session_count": sessions.len(),
        "archived_sessions_count": snap.archived_sessions_count,
        "overview": counts_to_json(&agg.total),
        "activity": {
            "active_duration_secs": agg.total_active_secs,
            "thinking_turns": agg.total_thinking_turns,
        },
        "active_health": active_health_json,
        "by_tool": agg.by_tool,
        "by_source": Value::Object(by_src),
        "by_agent": Value::Object(by_agent),
        "by_model": Value::Object(by_model),
        "by_date": Value::Object(by_date),
        "by_week": Value::Object(by_week),
        "by_month": Value::Object(by_month),
        "by_hour": Value::Object(by_hour),
        "by_workspace": Value::Object(by_ws),
        "sessions": Value::Array(sessions_json),
        "warnings": warnings,
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if include_pricing {
        let pricing_v: Vec<Value> = snap
            .pricing_rows
            .iter()
            .map(|r| {
                json!({
                    "model": r.model,
                    "source": r.source.label_cn(),
                    "matched_rule": r.matched_rule,
                    "is_reference": r.is_reference,
                    "input_per_1m": r.rate.map(|rt| rt.input),
                    "cache_read_per_1m": r.rate.map(|rt| rt.cache_read),
                    "cache_write_per_1m": r.rate.map(|rt| rt.cache_write),
                    "output_per_1m": r.rate.map(|rt| rt.output),
                    "note": r.note,
                })
            })
            .collect();
        payload_obj.insert("pricing".into(), Value::Array(pricing_v));
    }
    let payload = Value::Object(payload_obj);
    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
}

// ---------- CSV Renderer ----------

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn csv_row<I, S>(cells: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    cells
        .into_iter()
        .map(|c| csv_escape(c.as_ref()))
        .collect::<Vec<_>>()
        .join(",")
}

fn csv_counts_cells(key: &str, c: &TokenCounts) -> Vec<String> {
    vec![
        key.to_string(),
        c.calls.to_string(),
        c.input_tokens.to_string(),
        c.cache_read_tokens.to_string(),
        c.cache_write_tokens.to_string(),
        c.total_input().to_string(),
        c.output_tokens.to_string(),
        c.total_tokens().to_string(),
        c.non_cached_tokens().to_string(),
        format!("{:.2}", c.cache_hit_rate()),
        c.peak_context.to_string(),
        format!("{:.6}", c.cost.total_usd()),
        format!("{:.6}", c.cost.cache_saved_usd),
    ]
}

#[allow(clippy::too_many_arguments)]
fn render_csv(
    snap: &ScanSnapshot,
    sessions: &[SessionInfo],
    agg: &AggregatedStats,
    effective_health: Option<&(ActiveSessionHealth, bool)>,
    view: CliView,
    sort_by: CliSort,
    use_utc: bool,
    redactor: Option<&CliRedactor>,
    now_utc: DateTime<Utc>,
) -> String {
    let mut lines = Vec::new();
    match view {
        CliView::Health => {
            lines.push(csv_row([
                "conversation_id",
                "model",
                "severity",
                "reason",
                "recommended_action",
                "latest_context",
                "context_window",
                "compact_save_tokens",
                "compact_save_usd",
                "new_session_save_tokens",
                "new_session_save_usd",
            ]));
            if let Some((h, live_mode)) = effective_health {
                let eval = if *live_mode {
                    h.evaluate_live(now_utc)
                } else {
                    h.evaluate_for_inspection(now_utc)
                };
                if eval.is_live_active || !*live_mode {
                    let cid = redactor
                        .map(|r| r.session_id(&h.conversation_id))
                        .unwrap_or_else(|| h.conversation_id.clone());
                    let sev = match eval.severity {
                        AlertSeverity::Normal => "normal",
                        AlertSeverity::Warn => "warn",
                        AlertSeverity::Critical => "critical",
                    };
                    lines.push(csv_row([
                        cid,
                        h.model.clone(),
                        sev.to_string(),
                        eval.primary_reason_label_cn().to_string(),
                        eval.action.as_str().to_string(),
                        h.latest_context.to_string(),
                        h.limits.window.to_string(),
                        eval.savings.compact_save_tokens.to_string(),
                        format!("{:.4}", eval.savings.compact_save_usd),
                        eval.savings.new_session_save_tokens.to_string(),
                        format!("{:.4}", eval.savings.new_session_save_usd),
                    ]));
                }
            }
        }
        CliView::Tools => {
            lines.push(csv_row(["tool", "calls", "share_pct"]));
            let mut items: Vec<(&String, u64)> = agg.by_tool.iter().map(|(k, &v)| (k, v)).collect();
            items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            let tot_tc: u64 = items.iter().map(|(_, v)| *v).sum::<u64>().max(1);
            for (name, cnt) in items {
                lines.push(csv_row([
                    name.as_str(),
                    &cnt.to_string(),
                    &format!("{:.2}", (cnt as f64 / tot_tc as f64) * 100.0),
                ]));
            }
        }
        CliView::Pricing => {
            lines.push(csv_row([
                "model",
                "source",
                "matched_rule",
                "input_per_1m",
                "cache_read_per_1m",
                "cache_write_per_1m",
                "output_per_1m",
                "note",
            ]));
            for r in &snap.pricing_rows {
                let (inp, cr, cw, out_p) = match r.rate {
                    Some(rt) => (
                        fmt_rate_plain(rt.input),
                        fmt_rate_plain(rt.cache_read),
                        fmt_rate_plain(rt.cache_write),
                        fmt_rate_plain(rt.output),
                    ),
                    None => (String::new(), String::new(), String::new(), String::new()),
                };
                lines.push(csv_row([
                    r.model.as_str(),
                    r.source.label_cn(),
                    r.matched_rule.as_str(),
                    inp.as_str(),
                    cr.as_str(),
                    cw.as_str(),
                    out_p.as_str(),
                    r.note.as_str(),
                ]));
            }
        }
        CliView::Model => {
            lines.push(csv_row([
                "model",
                "calls",
                "input_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "total_input_tokens",
                "output_tokens",
                "total_tokens",
                "non_cached_tokens",
                "cache_hit_rate_pct",
                "peak_context",
                "cost_usd",
                "cache_saved_usd",
            ]));
            let mut items: Vec<(&String, &TokenCounts)> = agg.by_model.iter().collect();
            items.sort_by_key(|a| std::cmp::Reverse(a.1.total_tokens()));
            for (k, c) in items {
                lines.push(csv_row(csv_counts_cells(k, c)));
            }
        }
        CliView::Daily | CliView::Weekly | CliView::Monthly | CliView::Hourly => {
            let key_col = match view {
                CliView::Daily => "date",
                CliView::Weekly => "week",
                CliView::Monthly => "month",
                _ => "hour",
            };
            lines.push(csv_row([
                key_col,
                "calls",
                "input_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "total_input_tokens",
                "output_tokens",
                "total_tokens",
                "non_cached_tokens",
                "cache_hit_rate_pct",
                "peak_context",
                "cost_usd",
                "cache_saved_usd",
            ]));
            match view {
                CliView::Daily => {
                    for (k, c) in &agg.by_day {
                        lines.push(csv_row(csv_counts_cells(k, c)));
                    }
                }
                CliView::Weekly => {
                    for (k, c) in &agg.by_week {
                        let lbl = format!("{k} ({})", iso_week_range_label(k));
                        lines.push(csv_row(csv_counts_cells(&lbl, c)));
                    }
                }
                CliView::Monthly => {
                    for (k, c) in &agg.by_month {
                        lines.push(csv_row(csv_counts_cells(k, c)));
                    }
                }
                _ => {
                    for (h, c) in agg.by_hour.iter().enumerate() {
                        if c.calls > 0 {
                            lines.push(csv_row(csv_counts_cells(&format!("{h:02}:00"), c)));
                        }
                    }
                }
            }
        }
        CliView::Sources => {
            lines.push(csv_row([
                "source",
                "agent",
                "sessions",
                "calls",
                "input_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "total_input_tokens",
                "output_tokens",
                "total_tokens",
                "non_cached_tokens",
                "cache_hit_rate_pct",
                "peak_context",
                "cost_usd",
                "cache_saved_usd",
            ]));
            let mut items: Vec<(SourceKind, usize, &TokenCounts)> = agg
                .by_source
                .iter()
                .map(|(&sk, (cnt, c))| (sk, *cnt, c))
                .collect();
            items.sort_by(|a, b| b.2.total_tokens().cmp(&a.2.total_tokens()).then_with(|| a.0.cmp(&b.0)));
            for (sk, cnt, c) in items {
                let mut row = vec![
                    sk.as_str().to_string(),
                    sk.agent_family().as_str().to_string(),
                    cnt.to_string(),
                ];
                row.extend(csv_counts_cells("", c).into_iter().skip(1));
                lines.push(csv_row(row));
            }
        }
        CliView::Workspace => {
            lines.push(csv_row([
                "workspace",
                "sessions",
                "calls",
                "input_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "total_input_tokens",
                "output_tokens",
                "total_tokens",
                "non_cached_tokens",
                "cache_hit_rate_pct",
                "peak_context",
                "cost_usd",
                "cache_saved_usd",
            ]));
            let mut items: Vec<(&String, usize, &TokenCounts)> = agg
                .by_workspace
                .iter()
                .map(|(ws, (cnt, c))| (ws, *cnt, c))
                .collect();
            items.sort_by_key(|a| std::cmp::Reverse(a.2.total_tokens()));
            for (ws, cnt, c) in items {
                let ws_cell = redactor
                    .map(|r| r.workspace(ws))
                    .unwrap_or_else(|| ws.clone());
                let mut row = vec![ws_cell, cnt.to_string()];
                row.extend(csv_counts_cells("", c).into_iter().skip(1));
                lines.push(csv_row(row));
            }
        }
        _ => {
            lines.push(csv_row([
                "conversation_id",
                "first_time",
                "last_time",
                "models",
                "calls",
                "input_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "total_input_tokens",
                "output_tokens",
                "total_tokens",
                "non_cached_tokens",
                "cache_hit_rate_pct",
                "peak_context",
                "cost_usd",
                "cache_saved_usd",
                "workspace",
                "title",
            ]));
            for s in sort_sessions_refs(sessions, sort_by) {
                let cid = redactor
                    .map(|r| r.session_id(&s.conversation_id))
                    .unwrap_or_else(|| s.conversation_id.clone());
                let ws = redactor
                    .map(|r| r.workspace(&s.workspace))
                    .unwrap_or_else(|| s.workspace.clone());
                let title = redactor
                    .map(|r| r.session_title(s))
                    .unwrap_or_else(|| s.title.clone());
                let models_joined = s.models.iter().cloned().collect::<Vec<_>>().join(";");
                let first_s = s
                    .first_time
                    .map(|t| {
                        if use_utc {
                            t.with_timezone(&Utc).to_rfc3339()
                        } else {
                            t.to_rfc3339()
                        }
                    })
                    .unwrap_or_default();
                let last_s = s
                    .last_time
                    .map(|t| {
                        if use_utc {
                            t.with_timezone(&Utc).to_rfc3339()
                        } else {
                            t.to_rfc3339()
                        }
                    })
                    .unwrap_or_default();
                let c = &s.counts;
                lines.push(csv_row([
                    cid,
                    first_s,
                    last_s,
                    models_joined,
                    c.calls.to_string(),
                    c.input_tokens.to_string(),
                    c.cache_read_tokens.to_string(),
                    c.cache_write_tokens.to_string(),
                    c.total_input().to_string(),
                    c.output_tokens.to_string(),
                    c.total_tokens().to_string(),
                    c.non_cached_tokens().to_string(),
                    format!("{:.2}", c.cache_hit_rate()),
                    c.peak_context.to_string(),
                    format!("{:.6}", c.cost.total_usd()),
                    format!("{:.6}", c.cost.cache_saved_usd),
                    ws,
                    title,
                ]));
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static CLI_TEST_SEQ: AtomicUsize = AtomicUsize::new(1);

    fn create_temp_agy_fixture(burn_loop: bool) -> PathBuf {
        let seq = CLI_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gauge_cli_report_test_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        let logs = dir
            .join("brain")
            .join("11111111-1111-1111-1111-111111111111")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let now = Utc::now();
        let mut lines = Vec::new();
        let turns = if burn_loop { 7 } else { 2 };
        for i in 0..turns {
            let ts = (now - Duration::seconds(((turns - i) * 15) as i64))
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string();
            let (inp, cr, out_tok) = if burn_loop {
                (5_000, 145_000, 220)
            } else {
                (2_000, 18_000, 1_500)
            };
            lines.push(format!(
                r#"{{"step_index":{},"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts}","model":"claude-sonnet-4","input_tokens":{inp},"cache_read_tokens":{cr},"output_tokens":{out_tok}}}"#,
                i + 1
            ));
        }
        fs::write(logs.join("transcript.jsonl"), lines.join("\n") + "\n").unwrap();
        dir
    }

    #[test]
    fn test_cli_arg_parsing_and_validation() {
        let a = parse_cli_report_args([
            "cli",
            "--today",
            "--human",
            "--view=health",
            "--format",
            "json",
            "--agents",
            "agy,claude",
            "--budget-daily",
            "25.5",
            "--check-budget",
        ])
        .expect("valid args");
        assert!(a.today && a.human && a.check_budget);
        assert_eq!(a.view, CliView::Health);
        assert_eq!(a.format, CliFormat::Json);
        assert_eq!(a.budget_daily, Some(25.5));
        assert_eq!(a.agents, vec!["agy,claude"]);

        assert!(parse_cli_report_args(["--days", "0"]).is_err());
        assert!(parse_cli_report_args(["--days", "999999999999999"]).is_err());
        assert!(parse_cli_report_args(["--since", "2026-12-10", "--until", "2026-12-01"]).is_err());
        assert!(parse_cli_report_args(["--view", "bogus"]).is_err());
        let unk = parse_cli_report_args(["--unknown-flag"]).expect_err("unknown bare flag");
        assert!(unk.contains("Unknown option '--unknown-flag'"), "got: {unk}");
        let miss = parse_cli_report_args(["--view"]).expect_err("missing value");
        assert!(miss.contains("Missing value for option '--view'"), "got: {miss}");
    }

    #[test]
    fn test_cli_compact_views_json_csv_redaction_and_budget_exit_codes() {
        let dir = create_temp_agy_fixture(true);
        let dir_s = dir.to_string_lossy().into_owned();

        // 1) Compact output includes today total + active health radar alert
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli_with_args(
            ["--data-dir", &dir_s, "--compact", "--no-color"],
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let compact_s = String::from_utf8_lossy(&out);
        assert!(compact_s.contains("Gauge today="), "got: {compact_s}");
        assert!(compact_s.contains("radar="), "expected radar alert in compact output, got: {compact_s}");

        // 2) Health view prints Burn Loop & savings recommendation
        out.clear();
        err.clear();
        let code = run_cli_with_args(
            ["--data-dir", &dir_s, "--view", "health", "--no-color"],
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let health_s = String::from_utf8_lossy(&out);
        assert!(health_s.contains("Burn Loop"), "got: {health_s}");
        assert!(health_s.contains("Est. Savings"), "got: {health_s}");

        // 3) JSON output is valid JSON with active_health & redaction honored
        out.clear();
        err.clear();
        let code = run_cli_with_args(
            ["--data-dir", &dir_s, "--format", "json", "--redact"],
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let v: Value = serde_json::from_slice(&out).expect("valid json");
        assert_eq!(v["redacted"], true);
        assert_eq!(v["session_count"], 1);
        assert!(v["active_health"].is_object());
        assert_eq!(v["active_health"]["recommended_action"], "new_session");
        assert_eq!(v["sessions"][0]["conversation_id"], "S-001");

        // 4) CSV output for model & health views
        out.clear();
        err.clear();
        let code = run_cli_with_args(
            ["--data-dir", &dir_s, "--view", "model", "--format", "csv"],
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let csv_s = String::from_utf8_lossy(&out);
        assert!(csv_s.starts_with("model,calls,"));
        assert!(csv_s.contains("claude-sonnet-4"));

        // 5) Budget exit codes: 0 (ok), 10 (warn), 20 (critical)
        // 7 turns of 5K input + 145K cache_read + 220 output on claude-sonnet-4 costs ~$0.43
        out.clear();
        err.clear();
        assert_eq!(
            run_cli_with_args(
                ["--data-dir", &dir_s, "--compact", "--budget-daily", "10.0", "--check-budget"],
                false,
                &mut out,
                &mut err,
            ),
            0
        );
        out.clear();
        err.clear();
        assert_eq!(
            run_cli_with_args(
                ["--data-dir", &dir_s, "--compact", "--budget-daily", "0.55", "--warn-pct", "70", "--crit-pct", "95", "--check-budget"],
                false,
                &mut out,
                &mut err,
            ),
            10
        );
        assert!(String::from_utf8_lossy(&err).contains("WARN: daily"));

        out.clear();
        err.clear();
        assert_eq!(
            run_cli_with_args(
                ["--data-dir", &dir_s, "--compact", "--budget-daily", "0.10", "--check-budget"],
                false,
                &mut out,
                &mut err,
            ),
            20
        );
        assert!(String::from_utf8_lossy(&err).contains("CRITICAL: daily"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cli_read_only_archive_never_writes_legacy_archive() {
        let dir = create_temp_agy_fixture(false);
        let arch_dir = dir.join("arch_ro");
        fs::create_dir_all(&arch_dir).unwrap();
        let legacy_arch = arch_dir.join("archive.json");
        let legacy_json = r#"{"schema_version":1,"sessions":{"old-arch-1":{"title":"Old","workspace":"","source":"cli","turns":[{"step":1,"ts":"2026-10-01T10:00:00Z","model":"gemini-4-neon","in":1000,"cr":9000,"cw":0,"out":500}]}}}"#;
        fs::write(&legacy_arch, legacy_json).unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli_with_args(
            [
                "--data-dir",
                &dir.to_string_lossy(),
                "--archive",
                &legacy_arch.to_string_lossy(),
                "--format",
                "json",
            ],
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let v: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(v["session_count"], 2, "must include live + archived backfill");
        assert_eq!(fs::read_to_string(&legacy_arch).unwrap(), legacy_json);
        assert!(!arch_dir.join("archive").exists(), "CLI must NEVER create shard directory");
        assert!(!arch_dir.join("archive.json.bak").exists(), "CLI must NEVER migrate legacy archive");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cli_edge_cases_days_bounds_filtered_health_tools_pricing_csv_and_untruncated_budget() {
        let dir = create_temp_agy_fixture(true);
        let dir_s = dir.to_string_lossy().into_owned();

        // 1) Huge --days must return clean exit code 2 (never panic in chrono::Duration::days)
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli_with_args(
            ["--data-dir", &dir_s, "--days", "999999999999999", "--no-archive"],
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 2);
        assert!(String::from_utf8_lossy(&err).contains("--days"));

        // 2) --view tools --format csv and --view pricing --format csv/json produce dedicated schemas
        out.clear();
        err.clear();
        assert_eq!(
            run_cli_with_args(
                ["--data-dir", &dir_s, "--view", "tools", "--format", "csv"],
                false,
                &mut out,
                &mut err,
            ),
            0
        );
        assert!(
            String::from_utf8_lossy(&out).starts_with("tool,calls,share_pct"),
            "got: {}",
            String::from_utf8_lossy(&out)
        );

        out.clear();
        err.clear();
        assert_eq!(
            run_cli_with_args(
                ["--data-dir", &dir_s, "--view", "pricing", "--format", "csv"],
                false,
                &mut out,
                &mut err,
            ),
            0
        );
        let p_csv = String::from_utf8_lossy(&out);
        assert!(p_csv.starts_with("model,source,matched_rule,input_per_1m"), "got: {p_csv}");
        assert!(p_csv.contains("claude-sonnet-4"));

        out.clear();
        err.clear();
        assert_eq!(
            run_cli_with_args(
                ["--data-dir", &dir_s, "--view", "pricing", "--format", "json"],
                false,
                &mut out,
                &mut err,
            ),
            0
        );
        let p_json: Value = serde_json::from_slice(&out).expect("pricing json");
        assert!(p_json["pricing"].as_array().is_some_and(|a| !a.is_empty()));

        // 3) --view health respects --workspace / --model filters (does not leak unrelated active sessions)
        out.clear();
        err.clear();
        assert_eq!(
            run_cli_with_args(
                ["--data-dir", &dir_s, "--view", "health", "--workspace", "__no_such_ws__", "--no-color"],
                false,
                &mut out,
                &mut err,
            ),
            0
        );
        let h_filt = String::from_utf8_lossy(&out);
        assert!(h_filt.contains("Workspace~=__no_such_ws__"), "got: {h_filt}");
        assert!(h_filt.contains("No live active session"), "got: {h_filt}");

        // 4) --check-budget evaluates real today/week spend even when display date range is sliced elsewhere
        out.clear();
        err.clear();
        let b_code = run_cli_with_args(
            [
                "--data-dir",
                &dir_s,
                "--since",
                "2020-01-01",
                "--until",
                "2020-01-02",
                "--budget-daily",
                "0.10",
                "--check-budget",
            ],
            false,
            &mut out,
            &mut err,
        );
        assert_eq!(
            b_code, 20,
            "date-filtered display must not mask today's budget breach; stderr={}",
            String::from_utf8_lossy(&err)
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
