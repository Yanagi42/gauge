//! CLI argument parser, help output, and initial dashboard tab selector.

use std::path::PathBuf;

use crate::pricing::CostCalcMode;
use crate::stats::{self, IncrementalScanner};
use crate::telemetry::DockAnchor;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DashInitialTab {
    #[default]
    Default,
    Sessions,
    Budget,
}

impl DashInitialTab {
    pub(crate) fn to_wparam(self) -> usize {
        match self {
            Self::Default => 0,
            Self::Sessions => 1,
            Self::Budget => 2,
        }
    }

    pub(crate) fn from_wparam(v: usize) -> Self {
        match v {
            1 => Self::Sessions,
            2 => Self::Budget,
            _ => Self::Default,
        }
    }
}

pub(crate) struct CliOpts {
    pub(crate) data_dirs: Vec<(stats::SourceKind, PathBuf)>,
    pub(crate) explicit_data_dir: bool,
    pub(crate) discovery_filter: stats::SourceDiscoveryFilter,
    pub(crate) pricing_path: Option<PathBuf>,
    pub(crate) litellm_pricing_path: Option<PathBuf>,
    pub(crate) cost_calc_mode: CostCalcMode,
    pub(crate) no_archive: bool,
    pub(crate) mini: Option<bool>,
    pub(crate) tray_hover: Option<bool>,
    pub(crate) dock_anchor: Option<DockAnchor>,
    pub(crate) top_auto_hide: Option<bool>,
    pub(crate) light: Option<bool>,
    pub(crate) cost_mode: Option<bool>,
    pub(crate) privacy_mode: Option<bool>,
    pub(crate) open_detail: bool,
    pub(crate) dashboard_only: bool,
    pub(crate) start_tab: DashInitialTab,
    pub(crate) human: Option<bool>,
    pub(crate) monitor: Option<usize>,
    pub(crate) allow_multiple: bool,
    pub(crate) self_test: bool,
    pub(crate) self_test_dash: bool,
    pub(crate) self_test_quick: bool,
    pub(crate) demo_mode: bool,
    pub(crate) show_help: bool,
    pub(crate) show_version: bool,
    pub(crate) cli_report_args: Option<Vec<String>>,
    pub(crate) forward_args: Vec<String>,
}

fn is_cli_report_invocation(raw: &[String]) -> bool {
    let Some(first) = raw.first() else {
        return false;
    };
    if first.eq_ignore_ascii_case("cli") || first.eq_ignore_ascii_case("stats") {
        return true;
    }
    raw.iter().any(|a| {
        matches!(
            a.as_str(),
            "--compact"
                | "--check-budget"
                | "--today"
                | "--utc"
                | "--show-subagents"
                | "--single-source"
                | "--no-color"
                | "--view"
                | "--format"
                | "--sort"
                | "--limit"
                | "--days"
                | "--since"
                | "--until"
                | "--model"
                | "--session"
                | "--workspace"
                | "--budget-daily"
                | "--budget-weekly"
                | "--warn-pct"
                | "--crit-pct"
                | "--statusline-state"
                | "--claude-statusline-state"
                | "--budget"
                | "--archive"
        ) || a.starts_with("--view=")
            || a.starts_with("--format=")
            || a.starts_with("--sort=")
            || a.starts_with("--limit=")
            || a.starts_with("--days=")
            || a.starts_with("--since=")
            || a.starts_with("--until=")
            || a.starts_with("--model=")
            || a.starts_with("--session=")
            || a.starts_with("--workspace=")
            || a.starts_with("--budget-daily=")
            || a.starts_with("--budget-weekly=")
            || a.starts_with("--warn-pct=")
            || a.starts_with("--crit-pct=")
            || a.starts_with("--statusline-state=")
            || a.starts_with("--claude-statusline-state=")
            || a.starts_with("--budget=")
            || a.starts_with("--archive=")
    })
}

pub(crate) fn parse_args_from<I, S>(iter: I, discover_if_empty: bool) -> CliOpts
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut opts = CliOpts {
        data_dirs: Vec::new(),
        explicit_data_dir: false,
        discovery_filter: stats::SourceDiscoveryFilter::All,
        pricing_path: None,
        litellm_pricing_path: None,
        cost_calc_mode: CostCalcMode::Auto,
        no_archive: false,
        mini: None,
        tray_hover: None,
        dock_anchor: None,
        top_auto_hide: None,
        light: None,
        cost_mode: None,
        privacy_mode: None,
        open_detail: false,
        dashboard_only: false,
        start_tab: DashInitialTab::Default,
        human: None,
        monitor: None,
        allow_multiple: false,
        self_test: false,
        self_test_dash: false,
        self_test_quick: false,
        demo_mode: false,
        show_help: false,
        show_version: false,
        cli_report_args: None,
        forward_args: Vec::new(),
    };
    let raw_args: Vec<String> = iter.into_iter().map(Into::into).collect();
    if is_cli_report_invocation(&raw_args) {
        opts.cli_report_args = Some(raw_args);
        return opts;
    }
    let mut agy_only = false;
    let mut agent_specs: Vec<String> = Vec::new();
    let mut args = raw_args.into_iter();
    while let Some(arg) = args.next() {
        if let Some(csv) = arg
            .strip_prefix("--agents=")
            .or_else(|| arg.strip_prefix("--agent="))
        {
            agent_specs.push(csv.to_string());
            opts.forward_args.push(arg);
            continue;
        }
        if let Some(tab) = arg.strip_prefix("--tab=") {
            if tab.eq_ignore_ascii_case("sessions") {
                opts.start_tab = DashInitialTab::Sessions;
            } else if tab.eq_ignore_ascii_case("budget") || tab.eq_ignore_ascii_case("statusline") {
                opts.start_tab = DashInitialTab::Budget;
            }
            continue;
        }
        if let Some(dock) = arg.strip_prefix("--dock=") {
            if let Some(a) = DockAnchor::from_cli_str(dock) {
                opts.dock_anchor = Some(a);
            }
            continue;
        }
        if let Some(cm) = arg.strip_prefix("--cost-mode=") {
            if let Some(mode) = CostCalcMode::parse(cm) {
                opts.cost_calc_mode = mode;
                opts.forward_args.push(arg);
            }
            continue;
        }
        if let Some(lp) = arg.strip_prefix("--litellm-pricing=") {
            opts.litellm_pricing_path = Some(PathBuf::from(lp));
            opts.forward_args.push(arg);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => opts.show_help = true,
            "-V" | "--version" => opts.show_version = true,
            "--mini" => opts.mini = Some(true),
            "--tray-hover" => opts.tray_hover = Some(true),
            "--no-tray-hover" => opts.tray_hover = Some(false),
            "--dock" => {
                if let Some(v) = args.next() {
                    if let Some(a) = DockAnchor::from_cli_str(&v) {
                        opts.dock_anchor = Some(a);
                    }
                }
            }
            "--top-auto-hide" => opts.top_auto_hide = Some(true),
            "--no-top-auto-hide" => opts.top_auto_hide = Some(false),
            "--light" => opts.light = Some(true),
            "--dark" => opts.light = Some(false),
            "--cost" | "--usd" => opts.cost_mode = Some(true),
            "--tokens" => opts.cost_mode = Some(false),
            "--redact" | "--privacy" => opts.privacy_mode = Some(true),
            "--no-redact" => opts.privacy_mode = Some(false),
            "--no-archive" => {
                opts.no_archive = true;
                opts.forward_args.push(arg);
            }
            "--agy-only" => {
                agy_only = true;
                opts.forward_args.push(arg);
            }
            "--agents" | "--agent" => {
                if let Some(v) = args.next() {
                    opts.forward_args.push(arg);
                    opts.forward_args.push(v.clone());
                    agent_specs.push(v);
                }
            }
            "--open-detail" => opts.open_detail = true,
            "--dashboard-only" => opts.dashboard_only = true,
            "--tab" => {
                if let Some(v) = args.next() {
                    if v.eq_ignore_ascii_case("sessions") {
                        opts.start_tab = DashInitialTab::Sessions;
                    } else if v.eq_ignore_ascii_case("budget") || v.eq_ignore_ascii_case("statusline") {
                        opts.start_tab = DashInitialTab::Budget;
                    }
                }
            }
            "--exact" => opts.human = Some(false),
            "--allow-multiple" => opts.allow_multiple = true,
            "--self-test" => opts.self_test = true,
            "--self-test-dash" => opts.self_test_dash = true,
            "--self-test-quick" => opts.self_test_quick = true,
            "--demo" => {
                opts.demo_mode = true;
                opts.no_archive = true;
                opts.forward_args.push(arg);
            }
            "--monitor" => {
                if let Some(v) = args.next() {
                    opts.monitor = v.parse().ok();
                }
            }
            "--data-dir" => {
                if let Some(v) = args.next() {
                    opts.forward_args.push(arg);
                    opts.forward_args.push(v.clone());
                    let p = PathBuf::from(v);
                    let kind = stats::SourceKind::infer_from_path(&p);
                    opts.data_dirs.push((kind, p));
                    opts.explicit_data_dir = true;
                }
            }
            "--pricing" => {
                if let Some(v) = args.next() {
                    opts.forward_args.push(arg);
                    opts.forward_args.push(v.clone());
                    opts.pricing_path = Some(PathBuf::from(v));
                }
            }
            "--litellm-pricing" => {
                if let Some(v) = args.next() {
                    opts.forward_args.push(arg);
                    opts.forward_args.push(v.clone());
                    opts.litellm_pricing_path = Some(PathBuf::from(v));
                }
            }
            "--cost-mode" => {
                if let Some(v) = args.next() {
                    if let Some(mode) = CostCalcMode::parse(&v) {
                        opts.forward_args.push(arg);
                        opts.forward_args.push(v);
                        opts.cost_calc_mode = mode;
                    }
                }
            }
            _ => {}
        }
    }
    opts.discovery_filter = if agy_only {
        stats::SourceDiscoveryFilter::AgyOnly
    } else if !agent_specs.is_empty() {
        stats::SourceDiscoveryFilter::parse_csv(&agent_specs.join(","))
            .unwrap_or(stats::SourceDiscoveryFilter::All)
    } else {
        stats::SourceDiscoveryFilter::All
    };
    if discover_if_empty && !opts.demo_mode && opts.data_dirs.is_empty() {
        opts.data_dirs = IncrementalScanner::discover_data_dirs(&opts.discovery_filter);
    }
    opts
}

pub(crate) fn parse_args() -> CliOpts {
    parse_args_from(std::env::args().skip(1), true)
}

#[link(name = "kernel32")]
extern "system" {
    fn AttachConsole(dw_process_id: u32) -> i32;
}

const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;

pub(crate) fn print_cli_help() {
    println!(
        "Gauge v{} - Windows 本地多 Agent Token / 费用 / 配额 / 系统负载仪表盘\n\
\n\
用法:\n\
  gauge.exe [选项]\n\
  gauge.exe cli [CLI选项]    或直接运行 gauge-cli.exe（推荐，原生控制台同步退出码）\n\
\n\
常用选项:\n\
  -h, --help                 显示此帮助并退出\n\
  -V, --version              显示版本号并退出\n\
  --open-detail              启动时自动打开详情面板\n\
  --tray-hover               托盘悬停模式（指针悬停托盘图标浮出胶囊）\n\
  --no-tray-hover            常驻桌面悬浮胶囊模式\n\
  --dock <位置>              指定停靠锚点（top-center|top-right|top-left|bottom-right|bottom-left）\n\
  --top-auto-hide            开启顶边自动隐藏（鼠标碰屏幕顶边展开）\n\
  --no-top-auto-hide         关闭顶边自动隐藏\n\
  --light / --dark           浅色纸感 (Warm Paper) / 暖炭黑 (Obsidian) 主题\n\
  --cost / --tokens          默认美元费用视图 / Token 数量视图\n\
  --redact / --no-redact     开启 / 关闭一键脱敏模式\n\
  --mini                     极简胶囊（隐藏 CPU / 内存段）\n\
  --exact                    显示完整数字（不使用 K/M 简写）\n\
  --monitor <索引>           指定停靠显示器索引（0 起）\n\
  --agy-only                 仅扫描 Antigravity 日志\n\
  --agents <列表>            按来源过滤（逗号分隔：agy,claude,codex,grok,gemini）\n\
  --data-dir <目录>          指定单个自定义只读日志目录\n\
  --pricing <文件>           指定自定义单价 JSON 路径\n\
  --litellm-pricing <文件>   指定离线 LiteLLM model_prices_and_context_window.json 路径\n\
  --cost-mode <模式>         费用口径（auto=原生优先 | calculate=本地重算 | display=仅原生费用）\n\
  --demo                     零落盘演示模式（不读取本机日志与注册表，适合新机体验）\n\
  --no-archive               禁用同目录 archive/ 按月分片轻量归档",
        env!("CARGO_PKG_VERSION")
    );
}

pub(crate) fn attach_parent_console_if_available() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}
