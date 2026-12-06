//! Dashboard view modes, click actions, hit-testing geometry, and memoization cache types.

use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

use crate::d2d::{hit_rect, HeatmapGridGeom};
use crate::health::ActiveSessionHealth;
use crate::quota::StatuslineStyle;
use crate::stats::{DateScope, SessionInfo, SessionSort, TokenCounts};
use crate::telemetry::SystemTelemetry;

use super::filter::{CallRow, DisplaySessionRow, SessionFilter};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Daily,
    Weekly,
    Models,
    Sessions,
    Calls,
    System,
}

/// Sort order for the per-call log (`调用` tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallSort {
    Recent,
    Cost,
    Total,
    Input,
    Output,
    Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DailyViewMode {
    Bars,
    Heatmap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewTopMode {
    QuotaPace,
    WeeklyCompare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeeklyMode {
    Weekly,
    Monthly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakdownMode {
    Model,
    Workspace,
    Tools,
    Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCardMetric {
    Volume,
    CacheHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelViewMode {
    CacheCompare,
    Pricing,
    Budget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSort {
    TotalDesc,
    CostDesc,
    HitRateAsc,
    HitRateDesc,
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickAction {
    SelectTab(Tab),
    ToggleSystemView,
    SelectDailyView(DailyViewMode),
    SelectOverviewTop(OverviewTopMode),
    SelectWeeklyMode(WeeklyMode),
    SelectBreakdown(BreakdownMode),
    SelectModelCardMetric(ModelCardMetric),
    SelectModelView(ModelViewMode),
    OpenPricingTable,
    OpenBudgetView,
    PickPricingRow(usize),
    NewPricingEntry,
    SavePricingEntry,
    ResetPricingEntry,
    SaveBudgetEntry,
    ClearBudgetEntry,
    CopyStatuslineConfig,
    CopyStatuslineCommand,
    InstallStatuslineBridge,
    UninstallStatuslineBridge,
    SetStatuslineStyle(StatuslineStyle),
    ToggleStatuslineTps,
    ToggleStatuslineCacheHit,
    ToggleStatuslineToday,
    ExportMenu,
    ApplyCustomDate,
    ClearSearch,
    SelectModelSort(ModelSort),
    SelectScope(DateScope),
    SetCostMode(bool),
    ToggleCostMode,
    TogglePrivacyMode,
    ToggleGroupSubagents,
    TogglePinnedOnly,
    TogglePinSession(String),
    ResumeSession(String),
    CopyResumeCmd(String),
    OpenWorkspace(String),
    SessionMoreMenu(String),
    ShowBlockedReason(String),
    ToggleFreshOnly,
    ToggleLightTheme,
    ToggleHuman,
    CopySummary,
    CopySessionDetail,
    Refresh,
    SelectSort(SessionSort),
    SelectSession(String),
    InspectSession(String),
    FilterSessions(SessionFilter),
    ClearSessionFilter,
    SelectCallSort(CallSort),
    SelectCall(String, i64),
    ShowSessionCalls(String),
    ClearCallSessionFilter,
    CopyCallDetail,
}

/// Minimal repaint mode returned by `DashboardView::on_telemetry_tick`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryRepaintMode {
    Skip,
    PartialHero,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::dashboard) struct HeroTelemetrySig {
    pub(in crate::dashboard) cpu_pct_round: i32,
    pub(in crate::dashboard) mem_pct_round: i32,
    pub(in crate::dashboard) mem_used_tenth: i32,
    pub(in crate::dashboard) mem_total_tenth: i32,
    pub(in crate::dashboard) cpu_cores: u32,
}

impl HeroTelemetrySig {
    pub(in crate::dashboard) fn from_telemetry(telemetry: &SystemTelemetry) -> Self {
        let t = telemetry.latest;
        Self {
            cpu_pct_round: t.cpu_pct.round() as i32,
            mem_pct_round: t.mem_pct.round() as i32,
            mem_used_tenth: (t.mem_used_gb * 10.0).round() as i32,
            mem_total_tenth: (t.mem_total_gb * 10.0).round() as i32,
            cpu_cores: t.cpu_cores,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(in crate::dashboard) struct HeroBlock4Layout {
    pub(in crate::dashboard) band: D2D_RECT_F,
    pub(in crate::dashboard) x3: f32,
    pub(in crate::dashboard) y: f32,
    pub(in crate::dashboard) h: f32,
    pub(in crate::dashboard) b4: D2D_RECT_F,
}

pub(in crate::dashboard) enum DiscretePlot {
    VerticalBars {
        plot: D2D_RECT_F,
        n: usize,
    },
    Heatmap(HeatmapGridGeom),
    RowRects {
        bounds: D2D_RECT_F,
        rows: Vec<D2D_RECT_F>,
    },
    TimeSeries {
        x0: f32,
        pr: f32,
        pt_y: f32,
        pb_y: f32,
        dx: f32,
        n: usize,
    },
}

impl DiscretePlot {
    pub(in crate::dashboard) fn hit_slot(&self, x: f32, y: f32) -> Option<usize> {
        match self {
            DiscretePlot::VerticalBars { plot, n } => {
                if *n == 0 || x < plot.left || x > plot.right || y < plot.top || y > plot.bottom {
                    return None;
                }
                let w = (plot.right - plot.left).max(1.0);
                let slot_w = w / *n as f32;
                let idx = ((x - plot.left) / slot_w).floor() as isize;
                if idx >= 0 && (idx as usize) < *n {
                    Some(idx as usize)
                } else {
                    None
                }
            }
            DiscretePlot::Heatmap(g) => {
                if g.n_weeks == 0 {
                    return None;
                }
                let step = g.cell + g.gap;
                let dx = x - g.gx0;
                let dy = y - g.gy0;
                if dx < 0.0 || dy < 0.0 {
                    return None;
                }
                let col = (dx / step).floor() as usize;
                let row = (dy / step).floor() as usize;
                if col >= g.n_weeks || row >= 7 {
                    return None;
                }
                let rem_x = dx - col as f32 * step;
                let rem_y = dy - row as f32 * step;
                if rem_x <= g.cell && rem_y <= g.cell {
                    Some(col * 7 + row)
                } else {
                    None
                }
            }
            DiscretePlot::RowRects { bounds, rows } => {
                if !hit_rect(bounds, x, y) {
                    return None;
                }
                rows.iter().position(|r| hit_rect(r, x, y))
            }
            DiscretePlot::TimeSeries {
                x0,
                pr,
                pt_y,
                pb_y,
                dx,
                n,
            } => {
                if *n < 2 || *dx <= 0.0 || x < *x0 || x > *pr || y < *pt_y || y > *pb_y {
                    return None;
                }
                let idx = (((x - *x0) / *dx).round() as isize).clamp(0, (*n - 1) as isize) as usize;
                Some(idx)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::dashboard) struct HoverSig {
    pub(in crate::dashboard) hit_box: Option<usize>,
    pub(in crate::dashboard) continuous_plot: bool,
    pub(in crate::dashboard) discrete_slot: Option<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::dashboard) struct SessionRowsKey {
    pub(in crate::dashboard) data_gen: u64,
    pub(in crate::dashboard) sess_ptr: usize,
    pub(in crate::dashboard) sess_len: usize,
    pub(in crate::dashboard) oos_len: usize,
    pub(in crate::dashboard) pinned_len: usize,
    pub(in crate::dashboard) apply_filter: bool,
    pub(in crate::dashboard) include_oos: bool,
    pub(in crate::dashboard) sort: SessionSort,
    pub(in crate::dashboard) group_subagents: bool,
    pub(in crate::dashboard) pinned_only: bool,
    pub(in crate::dashboard) privacy_mode: bool,
    pub(in crate::dashboard) session_filter: Option<SessionFilter>,
    pub(in crate::dashboard) search_query: String,
}

pub(in crate::dashboard) struct SessionRowsCache {
    pub(in crate::dashboard) key: SessionRowsKey,
    pub(in crate::dashboard) rows: Vec<DisplaySessionRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::dashboard) struct CallRowsKey {
    pub(in crate::dashboard) data_gen: u64,
    pub(in crate::dashboard) sess_ptr: usize,
    pub(in crate::dashboard) sess_len: usize,
    pub(in crate::dashboard) oos_len: usize,
    pub(in crate::dashboard) call_sort: CallSort,
    pub(in crate::dashboard) privacy_mode: bool,
    pub(in crate::dashboard) call_session_filter: Option<String>,
    pub(in crate::dashboard) search_query: String,
}

pub(in crate::dashboard) struct CallRowsCache {
    pub(in crate::dashboard) key: CallRowsKey,
    pub(in crate::dashboard) rows: Vec<CallRow>,
    pub(in crate::dashboard) sum: TokenCounts,
    pub(in crate::dashboard) speed_out: u64,
    pub(in crate::dashboard) speed_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::dashboard) struct SessionDetailKey {
    pub(in crate::dashboard) data_gen: u64,
    pub(in crate::dashboard) sess_ptr: usize,
    pub(in crate::dashboard) sess_len: usize,
    pub(in crate::dashboard) snap_sess_len: usize,
    pub(in crate::dashboard) selected_cid: String,
    pub(in crate::dashboard) session_filter: Option<SessionFilter>,
}

pub(in crate::dashboard) struct SessionDetailCache {
    pub(in crate::dashboard) key: SessionDetailKey,
    pub(in crate::dashboard) sliced_override: Option<SessionInfo>,
    pub(in crate::dashboard) sub_cnt: usize,
    pub(in crate::dashboard) sub_agg: TokenCounts,
    pub(in crate::dashboard) direct_ok: bool,
    pub(in crate::dashboard) blocked_msg: &'static str,
    pub(in crate::dashboard) resumable_parent_id: Option<String>,
    pub(in crate::dashboard) has_ws: bool,
    pub(in crate::dashboard) compaction_count: usize,
    pub(in crate::dashboard) cache_miss_count: usize,
    pub(in crate::dashboard) active_duration_secs: u64,
    pub(in crate::dashboard) thinking_turns: usize,
    pub(in crate::dashboard) top_tools_str: String,
    pub(in crate::dashboard) health_model: Option<ActiveSessionHealth>,
}

pub(in crate::dashboard) struct HitBox {
    pub(in crate::dashboard) rect: D2D_RECT_F,
    pub(in crate::dashboard) action: ClickAction,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::dashboard) struct ScrollbarGeom {
    pub(in crate::dashboard) hit_rect: D2D_RECT_F,
    pub(in crate::dashboard) track_top: f32,
    pub(in crate::dashboard) track_h: f32,
    pub(in crate::dashboard) thumb_y: f32,
    pub(in crate::dashboard) thumb_h: f32,
    pub(in crate::dashboard) max_scroll: usize,
}

impl ScrollbarGeom {
    pub(in crate::dashboard) fn scroll_for_thumb_top(&self, desired_thumb_top: f32) -> usize {
        let travel = self.track_h - self.thumb_h;
        if travel <= 0.5 || self.max_scroll == 0 {
            return 0;
        }
        let ratio = ((desired_thumb_top - self.track_top) / travel).clamp(0.0, 1.0);
        (ratio * self.max_scroll as f32).round() as usize
    }
}
