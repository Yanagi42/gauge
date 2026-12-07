//! Session/call filtering, date-scope slicing, cached row indices, and drilldown queries.

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crate::d2d::{BarItem, BarUnit};
use crate::pricing::{fmt_cost, fmt_usd_precise};
use crate::quota::{
    default_statusline_config_path, inspect_default_cli_statusline, load_statusline_config,
    QuotaProvenance,
};
use crate::stats::{
    compute_active_duration_secs, compute_primary_model, filter_snapshot_range, fmt_commas,
    fmt_compact, fmt_gap, is_compaction_model, iso_week_bounds,
    turn_tool_ids_from_pool, AgentFamily, AggregatedStats, DateScope, ScanSnapshot, SessionInfo,
    SessionSort, SourceKind, StrId, TokenCounts, TurnRecord,
};

use super::format::{
    contains_ascii_icase, format_turn_thinking, source_matches_query, str_prefix_chars,
    workspace_short_slice, Redactor,
};
use super::types::{
    CallRowsCache, CallRowsKey, CallSort, ModelSort, ModelViewMode, OverviewTopMode,
    SessionRowsCache, SessionRowsKey, Tab,
};
use super::DashboardView;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionFilter {
    Model(String),
    Workspace(String),
    Agent(AgentFamily),
    Date(String),
    Week(String),
    Parent(String, String), // (parent_conversation_id, parent_title)
}

pub(in crate::dashboard) fn local_date_range_to_utc(
    start_date: NaiveDate,
    end_inclusive: NaiveDate,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let next_day = end_inclusive.succ_opt()?;
    let start_naive = start_date.and_hms_opt(0, 0, 0)?;
    let end_naive = next_day.and_hms_opt(0, 0, 0)?;
    let start_utc = Local
        .from_local_datetime(&start_naive)
        .earliest()?
        .with_timezone(&Utc);
    let end_utc = Local
        .from_local_datetime(&end_naive)
        .earliest()?
        .with_timezone(&Utc);
    if start_utc <= end_utc {
        Some((start_utc, end_utc))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
pub(in crate::dashboard) enum CompiledTurnFilter<'a> {
    Model(&'a str),
    UtcRange(i64, i64),
    DateFallback(NaiveDate),
    WeekFallback((NaiveDate, NaiveDate)),
    Never,
    All,
}

impl CompiledTurnFilter<'_> {
    #[inline]
    pub(in crate::dashboard) fn matches_turn(&self, t: &TurnRecord) -> bool {
        match *self {
            CompiledTurnFilter::Model(m) => t.model_str() == m,
            CompiledTurnFilter::UtcRange(start_ms, end_ms) => t
                .timestamp_ms()
                .is_some_and(|ms| ms >= start_ms && ms < end_ms),
            CompiledTurnFilter::DateFallback(target) => t
                .timestamp_utc()
                .is_some_and(|u| u.with_timezone(&Local).date_naive() == target),
            CompiledTurnFilter::WeekFallback((mon, sun)) => t.timestamp_utc().is_some_and(|u| {
                let d = u.with_timezone(&Local).date_naive();
                d >= mon && d <= sun
            }),
            CompiledTurnFilter::Never => false,
            CompiledTurnFilter::All => true,
        }
    }
}

impl SessionFilter {
    pub(in crate::dashboard) fn compile(&self) -> CompiledTurnFilter<'_> {
        match self {
            SessionFilter::Model(m) => CompiledTurnFilter::Model(m.as_str()),
            SessionFilter::Date(day) => match NaiveDate::parse_from_str(day, "%Y-%m-%d").ok() {
                Some(d) => match local_date_range_to_utc(d, d) {
                    Some((s, e)) => {
                        CompiledTurnFilter::UtcRange(s.timestamp_millis(), e.timestamp_millis())
                    }
                    None => CompiledTurnFilter::DateFallback(d),
                },
                None => CompiledTurnFilter::Never,
            },
            SessionFilter::Week(wk) => match iso_week_bounds(wk) {
                Some((mon, sun)) => match local_date_range_to_utc(mon, sun) {
                    Some((s, e)) => {
                        CompiledTurnFilter::UtcRange(s.timestamp_millis(), e.timestamp_millis())
                    }
                    None => CompiledTurnFilter::WeekFallback((mon, sun)),
                },
                None => CompiledTurnFilter::Never,
            },
            SessionFilter::Workspace(_) | SessionFilter::Agent(_) | SessionFilter::Parent(..) => {
                CompiledTurnFilter::All
            }
        }
    }

    pub(in crate::dashboard) fn label(&self, redactor: Option<&Redactor>) -> String {
        match self {
            SessionFilter::Model(m) => format!("模型: {}  ×", m),
            SessionFilter::Workspace(ws) => {
                let disp = match redactor {
                    Some(r) => r.workspace_label(ws),
                    None => {
                        let s = workspace_short_slice(ws);
                        if s.is_empty() { ws.clone() } else { s.to_string() }
                    }
                };
                format!("项目: {}  ×", disp)
            }
            SessionFilter::Agent(fam) => format!("来源: {}  ×", fam.label_short()),
            SessionFilter::Date(d) => format!("日期: {}  ×", d),
            SessionFilter::Week(w) => format!("周: {}  ×", w),
            SessionFilter::Parent(pid, title) => {
                let disp = match redactor {
                    Some(r) => r.parent_title(pid),
                    None => title.clone(),
                };
                let short: String = disp.chars().take(18).collect();
                let ell = if disp.chars().count() > 18 { "…" } else { "" };
                format!("任务组: {}{}  ×", short, ell)
            }
        }
    }

    pub(in crate::dashboard) fn matches(&self, s: &SessionInfo) -> bool {
        match self {
            SessionFilter::Model(_) | SessionFilter::Date(_) | SessionFilter::Week(_) => {
                let compiled = self.compile();
                s.turns.iter().any(|t| compiled.matches_turn(t))
            }
            SessionFilter::Workspace(ws) => s.workspace == *ws,
            SessionFilter::Agent(fam) => s.source.agent_family() == *fam,
            SessionFilter::Parent(pid, _) => {
                s.conversation_id == *pid || s.parent_id.as_deref() == Some(pid.as_str())
            }
        }
    }

    /// Model / day / week filters slice *inside* a session: only the matching turns should be
    /// counted. Workspace / agent / parent filters select whole sessions.
    pub(in crate::dashboard) fn slices_turns(&self) -> bool {
        matches!(self, SessionFilter::Model(_) | SessionFilter::Date(_) | SessionFilter::Week(_))
    }
}

/// Returns a copy of `s` keeping only turns matching a slicing filter (with counts, models,
/// summary stats, and time range recomputed), or `None` when no turn matches.
pub(in crate::dashboard) fn slice_session(s: &SessionInfo, f: &SessionFilter) -> Option<SessionInfo> {
    let compiled = f.compile();
    // Fast-path: if all turns match, reuse `Arc<[TurnRecord]>` with zero turn clones!
    if !s.turns.is_empty() && s.turns.iter().all(|t| compiled.matches_turn(t)) {
        return Some(s.clone());
    }
    let turns_vec: Vec<TurnRecord> = s
        .turns
        .iter()
        .copied()
        .filter(|t| compiled.matches_turn(t))
        .collect();
    if turns_vec.is_empty() {
        return None;
    }
    let mut counts = TokenCounts::default();
    let mut models = std::collections::BTreeSet::new();
    let mut first_time: Option<chrono::DateTime<Local>> = None;
    let mut last_time: Option<chrono::DateTime<Local>> = None;
    let mut compaction_count = 0u32;
    let mut thinking_turns = 0u32;
    for t in &turns_vec {
        counts.add_call_with_cost(
            t.input_tokens(),
            t.cache_read_tokens(),
            t.cache_write_tokens(),
            t.output_tokens(),
            t.cost_breakdown(),
        );
        models.insert(t.model_str().to_string());
        if t.is_checkpoint() {
            compaction_count = compaction_count.saturating_add(1);
        }
        if t.has_thinking() {
            thinking_turns = thinking_turns.saturating_add(1);
        }
        if let Some(ts) = t.timestamp_utc().map(|u| u.with_timezone(&Local)) {
            first_time = Some(first_time.map_or(ts, |p| p.min(ts)));
            last_time = Some(last_time.map_or(ts, |p| p.max(ts)));
        }
    }
    let primary_model = compute_primary_model(&turns_vec);
    let active_duration_secs = compute_active_duration_secs(&turns_vec);
    let turns: Arc<[TurnRecord]> = Arc::from(turns_vec);
    Some(SessionInfo {
        turns,
        counts,
        models,
        first_time,
        last_time,
        primary_model,
        active_duration_secs,
        compaction_count,
        thinking_turns,
        ..s.clone()
    })
}

#[derive(Debug, Clone)]
pub(in crate::dashboard) struct DisplaySessionRow {
    pub(in crate::dashboard) sess_idx: usize,
    pub(in crate::dashboard) out_of_scope: bool,
    pub(in crate::dashboard) sliced: Option<Box<SessionInfo>>,
    pub(in crate::dashboard) counts: TokenCounts,
    pub(in crate::dashboard) primary_model: Arc<str>,
    pub(in crate::dashboard) last_time: Option<chrono::DateTime<Local>>,
    pub(in crate::dashboard) subagent_count: usize,
    pub(in crate::dashboard) is_child_row: bool,
    pub(in crate::dashboard) is_pinned: bool,
}

pub(in crate::dashboard) const CALL_GAP_NONE: i32 = i32::MIN;
pub(in crate::dashboard) const CALL_OOS_BIT: u32 = 0x8000_0000;

/// Compact 12-byte index into `cached_sessions` (or `pinned_out_of_scope` when `out_of_scope`
/// is set) for one model call (= one transcript step carrying token counters) in the call log.
#[derive(Debug, Clone, Copy)]
pub(in crate::dashboard) struct CallRow {
    sess_packed: u32,
    turn_idx: u32,
    /// Seconds since the previous timestamped step of the same session (`CALL_GAP_NONE` = None).
    gap_secs_raw: i32,
}

impl CallRow {
    #[inline]
    pub(in crate::dashboard) fn new(out_of_scope: bool, sess_idx: usize, turn_idx: usize, gap_secs: Option<i64>) -> Self {
        let idx = (sess_idx as u32) & !CALL_OOS_BIT;
        let sess_packed = if out_of_scope { idx | CALL_OOS_BIT } else { idx };
        let gap_secs_raw = gap_secs.map_or(CALL_GAP_NONE, |g| {
            let clamped = g.clamp((CALL_GAP_NONE + 1) as i64, i32::MAX as i64) as i32;
            clamped
        });
        Self {
            sess_packed,
            turn_idx: turn_idx.min(u32::MAX as usize) as u32,
            gap_secs_raw,
        }
    }

    #[inline]
    pub(in crate::dashboard) fn out_of_scope(self) -> bool {
        (self.sess_packed & CALL_OOS_BIT) != 0
    }

    #[inline]
    pub(in crate::dashboard) fn sess_idx(self) -> usize {
        (self.sess_packed & !CALL_OOS_BIT) as usize
    }

    #[inline]
    pub(in crate::dashboard) fn turn_idx(self) -> usize {
        self.turn_idx as usize
    }

    #[inline]
    pub(in crate::dashboard) fn gap_secs(self) -> Option<i64> {
        (self.gap_secs_raw != CALL_GAP_NONE).then_some(self.gap_secs_raw as i64)
    }
}


impl DashboardView {

    pub fn refresh_statusline_bridge_state(&mut self) {
        self.cli_statusline_status = inspect_default_cli_statusline();
        if let Some(p) = default_statusline_config_path() {
            self.statusline_cfg = load_statusline_config(&p);
        }
    }

    #[inline]
    pub(in crate::dashboard) fn active_sessions<'a>(&'a self, snapshot: Option<&'a ScanSnapshot>) -> &'a [SessionInfo] {
        if self.borrowing_all_scope {
            if let Some(snap) = snapshot {
                return &snap.sessions;
            }
        }
        &self.cached_sessions
    }

    #[inline]
    pub(in crate::dashboard) fn active_agg<'a>(&'a self, snapshot: Option<&'a ScanSnapshot>) -> &'a AggregatedStats {
        if self.borrowing_all_scope {
            if let Some(snap) = snapshot {
                return &snap.agg;
            }
        }
        &self.cached_agg
    }

    pub(in crate::dashboard) fn with_redactor<R>(&self, snapshot: Option<&ScanSnapshot>, f: impl FnOnce(&Redactor) -> R) -> R {
        if !self.redactor_built.get() {
            let built = Redactor::build_slices(
                self.active_sessions(snapshot),
                &self.pinned_out_of_scope,
                self.active_agg(snapshot),
            );
            *self.redactor.borrow_mut() = built;
            self.redactor_built.set(true);
        }
        f(&self.redactor.borrow())
    }

    #[cfg(test)]
    pub(in crate::dashboard) fn set_redactor_for_test(&mut self, redactor: Redactor) {
        *self.redactor.get_mut() = redactor;
        self.redactor_built.set(true);
    }

    pub(in crate::dashboard) fn clear_view_caches(&self) {
        *self.session_rows_cache.borrow_mut() = None;
        *self.overview_rows_cache.borrow_mut() = None;
        *self.call_rows_cache.borrow_mut() = None;
        *self.session_detail_cache.borrow_mut() = None;
    }

    pub(in crate::dashboard) fn format_session_id<'a>(&self, snapshot: Option<&ScanSnapshot>, cid: &'a str) -> Cow<'a, str> {
        if self.privacy_mode {
            Cow::Owned(self.with_redactor(snapshot, |r| r.session_id(cid)))
        } else {
            Cow::Borrowed(str_prefix_chars(cid, 8))
        }
    }

    pub(in crate::dashboard) fn format_session_title<'a>(&self, snapshot: Option<&ScanSnapshot>, s: &'a SessionInfo) -> Cow<'a, str> {
        if self.privacy_mode {
            Cow::Owned(self.with_redactor(snapshot, |r| r.session_title(s)))
        } else {
            Cow::Borrowed(&s.title)
        }
    }

    pub(in crate::dashboard) fn format_parent_title<'a>(
        &self,
        snapshot: Option<&ScanSnapshot>,
        pid: &str,
        raw_title: &'a str,
    ) -> Cow<'a, str> {
        if self.privacy_mode {
            Cow::Owned(self.with_redactor(snapshot, |r| r.parent_title(pid)))
        } else {
            Cow::Borrowed(raw_title)
        }
    }

    pub(in crate::dashboard) fn format_workspace_label<'a>(&self, snapshot: Option<&ScanSnapshot>, ws: &'a str) -> Cow<'a, str> {
        if self.privacy_mode {
            Cow::Owned(self.with_redactor(snapshot, |r| r.workspace_label(ws)))
        } else {
            let short = workspace_short_slice(ws);
            if short.is_empty() {
                Cow::Borrowed("(未知工作区)")
            } else {
                Cow::Borrowed(short)
            }
        }
    }

    pub(in crate::dashboard) fn format_workspace_short<'a>(&self, snapshot: Option<&ScanSnapshot>, ws: &'a str) -> Cow<'a, str> {
        if self.privacy_mode {
            Cow::Owned(self.with_redactor(snapshot, |r| r.workspace_short(ws)))
        } else {
            Cow::Borrowed(workspace_short_slice(ws))
        }
    }

    pub(in crate::dashboard) fn format_session_detail_clipboard(&self, snapshot: Option<&ScanSnapshot>, s: &SessionInfo) -> String {
        let ws = self.format_workspace_short(snapshot, &s.workspace);
        let title = self.format_session_title(snapshot, s);
        let sid = self.format_session_id(snapshot, &s.conversation_id);
        let cp = s.compaction_count as usize;
        let (misses, miss_tok) = s.cache_miss_stats();
        let range = match (s.first_time, s.last_time) {
            (Some(a), Some(b)) => format!("{} -> {}", a.format("%m/%d %H:%M"), b.format("%H:%M")),
            _ => "-".to_string(),
        };
        let mut events = String::new();
        if cp > 0 {
            events.push_str(&format!(" · {}次压缩", cp));
        }
        if misses > 0 {
            events.push_str(&format!(" · {}次缓存未命中(重灌{})", misses, fmt_compact(miss_tok)));
        }
        let source_disp = match s.source {
            SourceKind::App | SourceKind::Ide => {
                format!("{} ({})", s.source.family_label(), s.source.label_short())
            }
            _ => s.source.family_label().to_string(),
        };
        format!(
            "会话明细 · {}\n- ID: {} | 来源: {} | 时间: {} | 模型: {}{}\n- 轮数: {}{} | 缓存命中: {:.1}%\n- 估算 API 费用: {} (新输入 {} / 缓存读 {} / 输出 {} · 缓存已省 {})\n- 新增输入: {} | 缓存读取: {} | 缓存写入: {} | 输出: {}\n- 总 Token: {} (非缓存增量: {}) | 峰值Ctx: {}",
            title,
            sid,
            source_disp,
            range,
            s.primary_model(),
            if ws.is_empty() { String::new() } else { format!(" | 项目: {}", ws) },
            s.counts.calls,
            events,
            s.counts.cache_hit_rate(),
            fmt_cost(&s.counts.cost, s.counts.calls, false),
            fmt_usd_precise(s.counts.cost.input_plus_write_usd()),
            fmt_usd_precise(s.counts.cost.cache_read_usd),
            fmt_usd_precise(s.counts.cost.output_usd),
            fmt_usd_precise(s.counts.cost.cache_saved_usd),
            fmt_commas(s.counts.input_tokens),
            fmt_commas(s.counts.cache_read_tokens),
            fmt_commas(s.counts.cache_write_tokens),
            fmt_commas(s.counts.output_tokens),
            fmt_commas(s.counts.total_tokens()),
            fmt_commas(s.counts.non_cached_tokens()),
            fmt_commas(s.counts.peak_context),
        )
    }

    pub(in crate::dashboard) fn bar_unit(&self) -> BarUnit {
        if self.cost_mode {
            BarUnit::Usd
        } else {
            BarUnit::Tokens
        }
    }

    pub(in crate::dashboard) fn make_bar(&self, label: impl Into<Cow<'static, str>>, c: &TokenCounts, marker: bool) -> BarItem {
        let label = label.into();
        if self.cost_mode {
            BarItem {
                label,
                cache: c.cost.cache_read_usd,
                input: c.cost.input_plus_write_usd(),
                output: c.cost.output_usd,
                marker,
            }
        } else {
            BarItem {
                label,
                cache: c.cache_read_tokens as f64,
                input: (c.input_tokens + c.cache_write_tokens) as f64,
                output: c.output_tokens as f64,
                marker,
            }
        }
    }

    pub(in crate::dashboard) fn make_turn_bar(&self, label: impl Into<Cow<'static, str>>, t: &TurnRecord) -> BarItem {
        let label = label.into();
        if self.cost_mode {
            let cost = t.cost_breakdown();
            BarItem {
                label,
                cache: cost.cache_read_usd,
                input: cost.input_plus_write_usd(),
                output: cost.output_usd,
                marker: t.is_checkpoint(),
            }
        } else {
            BarItem {
                label,
                cache: t.cache_read_tokens() as f64,
                input: (t.input_tokens() + t.cache_write_tokens()) as f64,
                output: t.output_tokens() as f64,
                marker: t.is_checkpoint(),
            }
        }
    }

    pub fn step_session(&mut self, delta: isize, snapshot: Option<&ScanSnapshot>) -> bool {
        if self.active_tab == Tab::Calls {
            return self.step_call(delta, snapshot);
        }
        if self.active_tab != Tab::Sessions {
            return false;
        }
        let next_sel = self.with_display_sessions_for_tab(snapshot, |sorted| {
            if sorted.is_empty() {
                return None;
            }
            let cur_idx = self
                .selected_session
                .as_deref()
                .and_then(|id| sorted.iter().position(|r| self.row_session(r, snapshot).conversation_id == id))
                .unwrap_or(0);
            let next_idx = (cur_idx as isize + delta).clamp(0, (sorted.len() - 1) as isize) as usize;
            if next_idx == cur_idx && self.selected_session.is_some() {
                return None;
            }
            Some((next_idx, self.row_session(&sorted[next_idx], snapshot).conversation_id.clone()))
        });
        let Some((next_idx, cid)) = next_sel else {
            return false;
        };
        self.selected_session = Some(cid);
        let vis = self.sessions_vis_rows.max(1);
        if next_idx < self.scroll_rows {
            self.scroll_rows = next_idx;
        } else if next_idx >= self.scroll_rows + vis {
            self.scroll_rows = (next_idx + 1).saturating_sub(vis);
        }
        true
    }

    /// The active slicing filter (model / day / week), if any.
    pub(in crate::dashboard) fn slicing_filter(&self) -> Option<&SessionFilter> {
        self.session_filter.as_ref().filter(|f| f.slices_turns())
    }

    pub(in crate::dashboard) fn session_ref_for_detail<'a>(
        &'a self,
        cid: &str,
        snapshot: Option<&'a ScanSnapshot>,
    ) -> Option<Cow<'a, SessionInfo>> {
        if let Some(s) = self.active_sessions(snapshot).iter().find(|s| s.conversation_id == cid) {
            return match self.slicing_filter() {
                Some(f) => Some(
                    slice_session(s, f)
                        .map(Cow::Owned)
                        .unwrap_or(Cow::Borrowed(s)),
                ),
                None => Some(Cow::Borrowed(s)),
            };
        }
        self.pinned_out_of_scope
            .iter()
            .find(|s| s.conversation_id == cid)
            .map(Cow::Borrowed)
    }

    /// Looks up a session by id (including out-of-scope pinned sessions), sliced to the active
    /// model / day / week filter when applicable so the detail card and clipboard match the row.
    #[allow(dead_code)]
    pub fn session_for_detail(&self, cid: &str, snapshot: Option<&ScanSnapshot>) -> Option<SessionInfo> {
        self.session_ref_for_detail(cid, snapshot).map(Cow::into_owned)
    }

    pub fn count_subagents_of(&self, parent_id: &str, snapshot: Option<&ScanSnapshot>) -> (usize, TokenCounts) {
        let mut cnt = 0usize;
        let mut agg = TokenCounts::default();
        let slicer = self.slicing_filter();
        for s in self.active_sessions(snapshot) {
            if s.parent_id.as_deref() == Some(parent_id) {
                match slicer {
                    Some(f) => {
                        if let Some(sl) = slice_session(s, f) {
                            cnt += 1;
                            agg.merge(&sl.counts);
                        }
                    }
                    None => {
                        cnt += 1;
                        agg.merge(&s.counts);
                    }
                }
            }
        }
        (cnt, agg)
    }

    pub(in crate::dashboard) fn session_split_counts_of(sessions: &[SessionInfo]) -> (usize, usize) {
        let sub = sessions.iter().filter(|s| s.is_subagent).count();
        (sessions.len().saturating_sub(sub), sub)
    }

    pub(in crate::dashboard) fn session_split_counts(&self, snapshot: Option<&ScanSnapshot>) -> (usize, usize) {
        let sessions = self.active_sessions(snapshot);
        if self.cached_root_sessions + self.cached_sub_sessions == sessions.len() {
            (self.cached_root_sessions, self.cached_sub_sessions)
        } else {
            Self::session_split_counts_of(sessions)
        }
    }

    pub(in crate::dashboard) fn row_session<'a>(&'a self, r: &'a DisplaySessionRow, snapshot: Option<&'a ScanSnapshot>) -> &'a SessionInfo {
        if let Some(ref s) = r.sliced {
            s.as_ref()
        } else if r.out_of_scope {
            &self.pinned_out_of_scope[r.sess_idx]
        } else {
            &self.active_sessions(snapshot)[r.sess_idx]
        }
    }

    pub(in crate::dashboard) fn sort_display_rows_by(
        &self,
        snapshot: Option<&ScanSnapshot>,
        rows: &mut [DisplaySessionRow],
        sort: SessionSort,
        keep_parent_first: Option<&str>,
    ) {
        let ord_row = |a: &DisplaySessionRow, b: &DisplaySessionRow| -> std::cmp::Ordering {
            match sort {
                SessionSort::Recent => b.last_time.cmp(&a.last_time),
                SessionSort::Cost => b
                    .counts
                    .cost
                    .total_usd()
                    .partial_cmp(&a.counts.cost.total_usd())
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.counts.total_tokens().cmp(&a.counts.total_tokens())),
                SessionSort::TotalTokens => b.counts.total_tokens().cmp(&a.counts.total_tokens()),
                SessionSort::FreshInput => (b.counts.input_tokens + b.counts.cache_write_tokens)
                    .cmp(&(a.counts.input_tokens + a.counts.cache_write_tokens)),
                SessionSort::Output => b.counts.output_tokens.cmp(&a.counts.output_tokens),
                SessionSort::HitRateLow => {
                    let a_single = a.counts.calls <= 1;
                    let b_single = b.counts.calls <= 1;
                    a_single
                        .cmp(&b_single)
                        .then_with(|| {
                            a.counts
                                .cache_hit_rate()
                                .partial_cmp(&b.counts.cache_hit_rate())
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .then_with(|| b.counts.total_tokens().cmp(&a.counts.total_tokens()))
                }
            }
        };
        if let Some(pid) = keep_parent_first {
            rows.sort_by(|a, b| {
                let a_root = self.row_session(a, snapshot).conversation_id == pid;
                let b_root = self.row_session(b, snapshot).conversation_id == pid;
                b_root
                    .cmp(&a_root)
                    .then_with(|| b.is_pinned.cmp(&a.is_pinned))
                    .then_with(|| ord_row(a, b))
            });
        } else {
            rows.sort_by(|a, b| b.is_pinned.cmp(&a.is_pinned).then_with(|| ord_row(a, b)));
        }
    }

    pub(in crate::dashboard) fn session_matches_search_lower(&self, snapshot: Option<&ScanSnapshot>, s: &SessionInfo, q: &str) -> bool {
        if q.is_empty() {
            return true;
        }
        let title = self.format_session_title(snapshot, s);
        if contains_ascii_icase(&title, q) {
            return true;
        }
        let sid = self.format_session_id(snapshot, &s.conversation_id);
        if contains_ascii_icase(&sid, q) {
            return true;
        }
        let ws = self.format_workspace_label(snapshot, &s.workspace);
        if contains_ascii_icase(&ws, q) {
            return true;
        }
        if source_matches_query(s.source, q) {
            return true;
        }
        if s.models.iter().any(|m| contains_ascii_icase(m, q)) {
            return true;
        }
        if s.turns
            .iter()
            .any(|t| s.turn_tool_names(t).any(|tn| contains_ascii_icase(tn, q)))
        {
            return true;
        }
        false
    }

    #[inline]
    pub(in crate::dashboard) fn matches_session_rows_key(
        &self,
        key: &SessionRowsKey,
        sessions: &[SessionInfo],
        apply_filter: bool,
        include_oos: bool,
        sort: SessionSort,
    ) -> bool {
        key.data_gen == self.data_gen
            && key.sess_ptr == sessions.as_ptr() as usize
            && key.sess_len == sessions.len()
            && key.oos_len == self.pinned_out_of_scope.len()
            && key.pinned_len == self.pinned_ids.len()
            && key.apply_filter == apply_filter
            && key.include_oos == include_oos
            && key.sort == sort
            && key.group_subagents == self.group_subagents
            && key.pinned_only == (apply_filter && include_oos && self.pinned_only)
            && key.privacy_mode == self.privacy_mode
            && if apply_filter {
                key.session_filter == self.session_filter && key.search_query == self.search_query
            } else {
                key.session_filter.is_none() && key.search_query.is_empty()
            }
    }

    pub(in crate::dashboard) fn make_session_rows_key(
        &self,
        sessions: &[SessionInfo],
        apply_filter: bool,
        include_oos: bool,
        sort: SessionSort,
    ) -> SessionRowsKey {
        SessionRowsKey {
            data_gen: self.data_gen,
            sess_ptr: sessions.as_ptr() as usize,
            sess_len: sessions.len(),
            oos_len: self.pinned_out_of_scope.len(),
            pinned_len: self.pinned_ids.len(),
            apply_filter,
            include_oos,
            sort,
            group_subagents: self.group_subagents,
            pinned_only: apply_filter && include_oos && self.pinned_only,
            privacy_mode: self.privacy_mode,
            session_filter: if apply_filter {
                self.session_filter.clone()
            } else {
                None
            },
            search_query: if apply_filter {
                self.search_query.clone()
            } else {
                String::new()
            },
        }
    }

    /// Borrows cached rows for the `会话` tab (zero rebuild/sort/key-alloc on hover, scroll, or 1s ticks).
    pub(in crate::dashboard) fn with_display_sessions_for_tab<R>(
        &self,
        snapshot: Option<&ScanSnapshot>,
        f: impl FnOnce(&[DisplaySessionRow]) -> R,
    ) -> R {
        let sessions = self.active_sessions(snapshot);
        let hit = self
            .session_rows_cache
            .borrow()
            .as_ref()
            .is_some_and(|c| self.matches_session_rows_key(&c.key, sessions, true, true, self.sort));
        if !hit {
            let key = self.make_session_rows_key(sessions, true, true, self.sort);
            let rows = self.display_sessions_inner(snapshot, true, true, self.sort, true);
            *self.session_rows_cache.borrow_mut() = Some(SessionRowsCache { key, rows });
        }
        let borrow = self.session_rows_cache.borrow();
        f(&borrow.as_ref().expect("session_rows_cache populated").rows)
    }

    /// Borrows cached recent-sorted rows for the Overview tab (zero rebuild/sort/key-alloc on hover/ticks).
    pub(in crate::dashboard) fn with_overview_recent_sessions<R>(
        &self,
        snapshot: Option<&ScanSnapshot>,
        f: impl FnOnce(&[DisplaySessionRow]) -> R,
    ) -> R {
        let sessions = self.active_sessions(snapshot);
        let hit = self
            .overview_rows_cache
            .borrow()
            .as_ref()
            .is_some_and(|c| {
                self.matches_session_rows_key(&c.key, sessions, false, false, SessionSort::Recent)
            });
        if !hit {
            let key = self.make_session_rows_key(sessions, false, false, SessionSort::Recent);
            // Overview sorts strictly by recency (not pin-first) matching original behavior.
            let rows = self.display_sessions_inner(snapshot, false, false, SessionSort::Recent, false);
            *self.overview_rows_cache.borrow_mut() = Some(SessionRowsCache { key, rows });
        }
        let borrow = self.overview_rows_cache.borrow();
        f(&borrow.as_ref().expect("overview_rows_cache populated").rows)
    }

    /// Sessions list for the `会话` tab (includes cross-`DateScope` pinned sessions and honors `pinned_only`).
    #[cfg(test)]
    pub(in crate::dashboard) fn display_sessions_for_tab(&self, snapshot: Option<&ScanSnapshot>) -> Vec<DisplaySessionRow> {
        self.with_display_sessions_for_tab(snapshot, |r| r.to_vec())
    }

    /// Sessions list strictly inside the active `DateScope` (for CSV/JSON exports & overview fidelity).
    pub(in crate::dashboard) fn display_sessions(&self, snapshot: Option<&ScanSnapshot>, apply_filter: bool) -> Vec<DisplaySessionRow> {
        self.display_sessions_inner(snapshot, apply_filter, false, self.sort, true)
    }

    /// Builds session list rows, rolling up subagents into their parent session when `group_subagents`
    /// is enabled (unless drilling into a Parent group or filtering specifically to subagent-only models).
    pub(in crate::dashboard) fn display_sessions_inner(
        &self,
        snapshot: Option<&ScanSnapshot>,
        apply_filter: bool,
        include_out_of_scope_pins: bool,
        sort: SessionSort,
        pin_first: bool,
    ) -> Vec<DisplaySessionRow> {
        let sessions = self.active_sessions(snapshot);
        let filter = if apply_filter { self.session_filter.as_ref() } else { None };
        let q = if apply_filter {
            self.search_query.trim().to_ascii_lowercase()
        } else {
            String::new()
        };
        let apply_search = !q.is_empty();
        let apply_pinned_only = apply_filter && include_out_of_scope_pins && self.pinned_only;

        // Parent drill-down always expands parent + all its subagents flat for inspection.
        if let Some(SessionFilter::Parent(pid, _)) = filter {
            let mut rows: Vec<DisplaySessionRow> = sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| s.conversation_id == *pid || s.parent_id.as_deref() == Some(pid.as_str()))
                .filter(|(_, s)| !apply_search || self.session_matches_search_lower(snapshot, s, &q))
                .map(|(idx, s)| DisplaySessionRow {
                    sess_idx: idx,
                    out_of_scope: false,
                    sliced: None,
                    counts: s.counts,
                    primary_model: s.primary_model.clone(),
                    last_time: s.last_time,
                    subagent_count: 0,
                    is_child_row: s.parent_id.as_deref() == Some(pid.as_str()),
                    is_pinned: self.pinned_ids.contains(&s.conversation_id),
                })
                .collect();
            if include_out_of_scope_pins && !self.pinned_out_of_scope.is_empty() {
                for (idx, s) in self.pinned_out_of_scope.iter().enumerate() {
                    if (s.conversation_id == *pid || s.parent_id.as_deref() == Some(pid.as_str()))
                        && (!apply_search || self.session_matches_search_lower(snapshot, s, &q))
                        && !rows
                            .iter()
                            .any(|r| self.row_session(r, snapshot).conversation_id == s.conversation_id)
                    {
                        rows.push(DisplaySessionRow {
                            sess_idx: idx,
                            out_of_scope: true,
                            sliced: None,
                            counts: s.counts,
                            primary_model: s.primary_model.clone(),
                            last_time: s.last_time,
                            subagent_count: 0,
                            is_child_row: s.parent_id.as_deref() == Some(pid.as_str()),
                            is_pinned: true,
                        });
                    }
                }
            }
            if apply_pinned_only {
                rows.retain(|r| r.is_pinned);
            }
            self.sort_display_rows_by(snapshot, &mut rows, sort, Some(pid.as_str()));
            return rows;
        }

        // Model filter or active search shows exact matching sessions (including subagents that match).
        let force_flat = matches!(filter, Some(SessionFilter::Model(_))) || apply_search;
        let use_grouping = self.group_subagents && !force_flat;

        // Model / day / week filters: rows count only the matching turns of each session.
        let slicer = filter.filter(|f| f.slices_turns());
        let mut sliced_storage: Vec<(usize, Option<SessionInfo>)> = Vec::new();
        // Each item is `(storage_or_cached_idx, is_sliced)`
        let matched_indices: Vec<(usize, bool)> = match slicer {
            Some(f) => {
                for (idx, s) in sessions.iter().enumerate() {
                    if let Some(sl) = slice_session(s, f) {
                        if !apply_search || self.session_matches_search_lower(snapshot, &sl, &q) {
                            sliced_storage.push((idx, Some(sl)));
                        }
                    }
                }
                (0..sliced_storage.len()).map(|i| (i, true)).collect()
            }
            None => sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| filter.map(|f| f.matches(s)).unwrap_or(true))
                .filter(|(_, s)| !apply_search || self.session_matches_search_lower(snapshot, s, &q))
                .map(|(idx, _)| (idx, false))
                .collect(),
        };

        let mut rows = if !use_grouping {
            matched_indices
                .into_iter()
                .map(|(idx, is_sliced)| {
                    if is_sliced {
                        let (sess_idx, sl_opt) = &mut sliced_storage[idx];
                        let sl = sl_opt.take().expect("sliced item taken once");
                        let counts = sl.counts;
                        let primary_model = sl.primary_model.clone();
                        let last_time = sl.last_time;
                        let is_child_row = sl.is_subagent;
                        let is_pinned = self.pinned_ids.contains(&sl.conversation_id);
                        DisplaySessionRow {
                            sess_idx: *sess_idx,
                            out_of_scope: false,
                            sliced: Some(Box::new(sl)),
                            counts,
                            primary_model,
                            last_time,
                            subagent_count: 0,
                            is_child_row,
                            is_pinned,
                        }
                    } else {
                        let s = &sessions[idx];
                        DisplaySessionRow {
                            sess_idx: idx,
                            out_of_scope: false,
                            sliced: None,
                            counts: s.counts,
                            primary_model: s.primary_model.clone(),
                            last_time: s.last_time,
                            subagent_count: 0,
                            is_child_row: s.is_subagent,
                            is_pinned: self.pinned_ids.contains(&s.conversation_id),
                        }
                    }
                })
                .collect()
        } else {
            // Borrow `conversation_id` / `parent_id` directly from `sessions` (unchanged by slicing)
            // so grouping allocates ZERO UUID `String` clones.
            let orig_idx_of = |idx: usize, is_sliced: bool| -> usize {
                if is_sliced {
                    sliced_storage[idx].0
                } else {
                    idx
                }
            };
            let mut present_ids: HashSet<&str> = HashSet::with_capacity(matched_indices.len());
            for &(idx, is_sliced) in &matched_indices {
                present_ids.insert(sessions[orig_idx_of(idx, is_sliced)].conversation_id.as_str());
            }
            let mut rollup: HashMap<&str, (usize, TokenCounts, Option<DateTime<Local>>)> =
                HashMap::new();
            for &(idx, is_sliced) in &matched_indices {
                let base = &sessions[orig_idx_of(idx, is_sliced)];
                if let Some(pid) = base.parent_id.as_deref() {
                    if present_ids.contains(pid) {
                        let (counts, last_time) = if is_sliced {
                            let sl = sliced_storage[idx].1.as_ref().expect("sliced present");
                            (&sl.counts, sl.last_time)
                        } else {
                            (&base.counts, base.last_time)
                        };
                        let e = rollup
                            .entry(pid)
                            .or_insert((0, TokenCounts::default(), None));
                        e.0 += 1;
                        e.1.merge(counts);
                        if let Some(kt) = last_time {
                            if e.2.map(|pt| kt > pt).unwrap_or(true) {
                                e.2 = Some(kt);
                            }
                        }
                    }
                }
            }

            let mut out = Vec::with_capacity(matched_indices.len());
            for (idx, is_sliced) in matched_indices {
                let orig_idx = if is_sliced { sliced_storage[idx].0 } else { idx };
                let base = &sessions[orig_idx];
                if base
                    .parent_id
                    .as_deref()
                    .is_some_and(|pid| present_ids.contains(pid))
                {
                    continue;
                }
                if is_sliced {
                    let (sess_idx, sl_opt) = &mut sliced_storage[idx];
                    let sl = sl_opt.take().expect("sliced item taken once");
                    let mut counts = sl.counts;
                    let mut last_time = sl.last_time;
                    let mut sub_cnt = 0usize;
                    if let Some((sc, rc, rlt)) = rollup.get(base.conversation_id.as_str()) {
                        sub_cnt = *sc;
                        counts.merge(rc);
                        if let Some(kt) = *rlt {
                            if last_time.map(|pt| kt > pt).unwrap_or(true) {
                                last_time = Some(kt);
                            }
                        }
                    }
                    let primary_model = sl.primary_model.clone();
                    let is_child_row = sl.is_subagent;
                    let is_pinned = self.pinned_ids.contains(&sl.conversation_id);
                    out.push(DisplaySessionRow {
                        sess_idx: *sess_idx,
                        out_of_scope: false,
                        sliced: Some(Box::new(sl)),
                        counts,
                        primary_model,
                        last_time,
                        subagent_count: sub_cnt,
                        is_child_row,
                        is_pinned,
                    });
                } else {
                    let mut counts = base.counts;
                    let mut last_time = base.last_time;
                    let mut sub_cnt = 0usize;
                    if let Some((sc, rc, rlt)) = rollup.get(base.conversation_id.as_str()) {
                        sub_cnt = *sc;
                        counts.merge(rc);
                        if let Some(kt) = *rlt {
                            if last_time.map(|pt| kt > pt).unwrap_or(true) {
                                last_time = Some(kt);
                            }
                        }
                    }
                    out.push(DisplaySessionRow {
                        sess_idx: idx,
                        out_of_scope: false,
                        sliced: None,
                        counts,
                        primary_model: base.primary_model.clone(),
                        last_time,
                        subagent_count: sub_cnt,
                        is_child_row: base.is_subagent,
                        is_pinned: self.pinned_ids.contains(&base.conversation_id),
                    });
                }
            }
            out
        };

        // Append out-of-scope pinned sessions for the Sessions tab (Scheme A: always reachable
        // without polluting DateScope aggregates / Hero stats / exports). Skip when user explicitly
        // drilled into a specific Date or Week bar/cell.
        let allow_oos = include_out_of_scope_pins
            && !self.pinned_out_of_scope.is_empty()
            && !matches!(filter, Some(SessionFilter::Date(_) | SessionFilter::Week(_)));
        if allow_oos {
            let existing: HashSet<&str> = rows
                .iter()
                .map(|r| {
                    if let Some(ref s) = r.sliced {
                        s.conversation_id.as_str()
                    } else if r.out_of_scope {
                        self.pinned_out_of_scope[r.sess_idx].conversation_id.as_str()
                    } else {
                        sessions[r.sess_idx].conversation_id.as_str()
                    }
                })
                .collect();
            let mut oos_to_push = Vec::new();
            for (idx, s) in self.pinned_out_of_scope.iter().enumerate() {
                if existing.contains(s.conversation_id.as_str()) {
                    continue;
                }
                if let Some(f) = filter {
                    if !f.matches(s) {
                        continue;
                    }
                }
                if apply_search && !self.session_matches_search_lower(snapshot, s, &q) {
                    continue;
                }
                let sliced = slicer.and_then(|f| slice_session(s, f)).map(Box::new);
                let eff = sliced.as_deref().unwrap_or(s);
                oos_to_push.push(DisplaySessionRow {
                    sess_idx: idx,
                    out_of_scope: true,
                    counts: eff.counts,
                    primary_model: eff.primary_model.clone(),
                    last_time: eff.last_time,
                    subagent_count: 0,
                    is_child_row: eff.is_subagent,
                    is_pinned: true,
                    sliced,
                });
            }
            drop(existing);
            rows.extend(oos_to_push);
        }

        if apply_pinned_only {
            rows.retain(|r| r.is_pinned);
        }
        if pin_first {
            self.sort_display_rows_by(snapshot, &mut rows, sort, None);
        } else {
            rows.sort_by(|a, b| b.last_time.cmp(&a.last_time));
        }
        rows
    }

    // ---------- Call Log (per-step records derived from already-scanned turns; no extra file access) ----------

    pub(in crate::dashboard) fn call_session<'a>(&'a self, r: &CallRow, snapshot: Option<&'a ScanSnapshot>) -> &'a SessionInfo {
        if r.out_of_scope() {
            &self.pinned_out_of_scope[r.sess_idx()]
        } else {
            &self.active_sessions(snapshot)[r.sess_idx()]
        }
    }

    #[inline]
    pub(in crate::dashboard) fn maybe_release_calls_cache(&self) {
        if self.active_tab != Tab::Calls {
            let mut slot = self.call_rows_cache.borrow_mut();
            if slot.is_some() {
                *slot = None;
            }
        }
    }

    #[inline]
    pub(in crate::dashboard) fn matches_call_rows_key(&self, key: &CallRowsKey, sessions: &[SessionInfo]) -> bool {
        key.data_gen == self.data_gen
            && key.sess_ptr == sessions.as_ptr() as usize
            && key.sess_len == sessions.len()
            && key.oos_len == self.pinned_out_of_scope.len()
            && key.call_sort == self.call_sort
            && key.privacy_mode == self.privacy_mode
            && key.call_session_filter == self.call_session_filter
            && key.search_query == self.search_query
    }

    pub(in crate::dashboard) fn make_call_rows_key(&self, sessions: &[SessionInfo]) -> CallRowsKey {
        CallRowsKey {
            data_gen: self.data_gen,
            sess_ptr: sessions.as_ptr() as usize,
            sess_len: sessions.len(),
            oos_len: self.pinned_out_of_scope.len(),
            call_sort: self.call_sort,
            privacy_mode: self.privacy_mode,
            call_session_filter: self.call_session_filter.clone(),
            search_query: self.search_query.clone(),
        }
    }

    /// Borrows cached sorted call rows + precomputed totals/speed summary (zero key alloc on hit).
    pub(in crate::dashboard) fn with_call_rows<R>(
        &self,
        snapshot: Option<&ScanSnapshot>,
        f: impl FnOnce(&[CallRow], TokenCounts, u64, u64) -> R,
    ) -> R {
        let sessions = self.active_sessions(snapshot);
        let hit = self
            .call_rows_cache
            .borrow()
            .as_ref()
            .is_some_and(|c| self.matches_call_rows_key(&c.key, sessions));
        if !hit {
            let key = self.make_call_rows_key(sessions);
            let (rows, sum, speed_out, speed_ds) = self.build_call_rows_and_summary(snapshot);
            *self.call_rows_cache.borrow_mut() = Some(CallRowsCache {
                key,
                rows,
                sum,
                speed_out,
                speed_ds,
            });
        }
        let borrow = self.call_rows_cache.borrow();
        let c = borrow.as_ref().expect("call_rows_cache populated");
        f(&c.rows, c.sum, c.speed_out, c.speed_ds)
    }

    /// Builds the call log for the current date scope, honoring the shared search box and the
    /// optional single-session drill-down (falling back to `pinned_out_of_scope` when inspecting
    /// an out-of-scope pinned session's calls). Search matches redacted session labels under
    /// privacy mode (same no-oracle rule as the Sessions tab), plus model and tool names.
    pub(in crate::dashboard) fn build_call_rows_and_summary(&self, snapshot: Option<&ScanSnapshot>) -> (Vec<CallRow>, TokenCounts, u64, u64) {
        let sessions = self.active_sessions(snapshot);
        let q = self.search_query.trim().to_ascii_lowercase();
        let cap_hint = if q.is_empty() && self.call_session_filter.is_none() {
            sessions.iter().map(|s| s.turns.len()).sum()
        } else {
            0
        };
        let mut rows = Vec::with_capacity(cap_hint);
        let mut sum = TokenCounts::default();
        let mut speed_out = 0u64;
        let mut speed_ds = 0u64;

        let mut push_session_calls = |out_of_scope: bool, si: usize, s: &SessionInfo| {
            let session_hit = q.is_empty() || {
                let title = self.format_session_title(snapshot, s);
                contains_ascii_icase(&title, &q)
                    || contains_ascii_icase(&self.format_session_id(snapshot, &s.conversation_id), &q)
                    || contains_ascii_icase(&self.format_workspace_label(snapshot, &s.workspace), &q)
                    || source_matches_query(s.source, &q)
            };
            let mut prev_ms: Option<i64> = None;
            for (ti, t) in s.turns.iter().enumerate() {
                let cur_ms = t.timestamp_ms();
                let gap_secs = match (prev_ms, cur_ms) {
                    (Some(p), Some(cur)) if cur >= p => Some((cur - p) / 1000),
                    _ => None,
                };
                if cur_ms.is_some() {
                    prev_ms = cur_ms;
                }
                let hit = session_hit
                    || contains_ascii_icase(t.model_str(), &q)
                    || s.turn_tool_names(t).any(|n| contains_ascii_icase(n, &q));
                if hit {
                    rows.push(CallRow::new(out_of_scope, si, ti, gap_secs));
                    sum.add_call_with_cost(
                        t.input_tokens(),
                        t.cache_read_tokens(),
                        t.cache_write_tokens(),
                        t.output_tokens(),
                        t.cost_breakdown(),
                    );
                    if t.output_tps().is_some() {
                        speed_out += t.output_tokens();
                        speed_ds += t.gen_ds().unwrap_or(0) as u64;
                    }
                }
            }
        };

        let mut matched_filtered_session = false;
        for (si, s) in sessions.iter().enumerate() {
            if let Some(cid) = self.call_session_filter.as_deref() {
                if s.conversation_id != cid {
                    continue;
                }
                matched_filtered_session = true;
            }
            push_session_calls(false, si, s);
        }
        // Fallback for `ShowSessionCalls` triggered on an out-of-scope pinned session.
        if !matched_filtered_session {
            if let Some(cid) = self.call_session_filter.as_deref() {
                if let Some((si, s)) = self
                    .pinned_out_of_scope
                    .iter()
                    .enumerate()
                    .find(|(_, s)| s.conversation_id == cid)
                {
                    push_session_calls(true, si, s);
                }
            }
        }
        let turn = |r: &CallRow| &self.call_session(r, snapshot).turns[r.turn_idx()];
        let recent = |a: &CallRow, b: &CallRow| {
            let (ta, tb) = (turn(a), turn(b));
            tb.timestamp_ms()
                .cmp(&ta.timestamp_ms())
                .then_with(|| tb.step_index().cmp(&ta.step_index()))
        };
        match self.call_sort {
            CallSort::Recent => rows.sort_by(recent),
            CallSort::Cost => rows.sort_by(|a, b| {
                turn(b)
                    .cost_total_usd()
                    .partial_cmp(&turn(a).cost_total_usd())
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| recent(a, b))
            }),
            CallSort::Total => rows.sort_by(|a, b| {
                turn(b).total_tokens().cmp(&turn(a).total_tokens()).then_with(|| recent(a, b))
            }),
            CallSort::Duration => rows.sort_by(|a, b| {
                turn(b).gen_ds().cmp(&turn(a).gen_ds()).then_with(|| recent(a, b))
            }),
            CallSort::Input => rows.sort_by(|a, b| {
                let fresh = |r: &CallRow| turn(r).input_tokens() + turn(r).cache_write_tokens();
                fresh(b).cmp(&fresh(a)).then_with(|| recent(a, b))
            }),
            CallSort::Output => rows.sort_by(|a, b| {
                turn(b).output_tokens().cmp(&turn(a).output_tokens()).then_with(|| recent(a, b))
            }),
        }
        rows.shrink_to_fit();
        (rows, sum, speed_out, speed_ds)
    }

    #[cfg(test)]
    pub(in crate::dashboard) fn call_rows(&self, snapshot: Option<&ScanSnapshot>) -> Vec<CallRow> {
        self.with_call_rows(snapshot, |rows, _, _, _| rows.to_vec())
    }

    pub(in crate::dashboard) fn call_key(&self, r: &CallRow, snapshot: Option<&ScanSnapshot>) -> (String, i64) {
        let s = self.call_session(r, snapshot);
        (s.conversation_id.clone(), s.turns[r.turn_idx()].step_index())
    }

    pub(in crate::dashboard) fn selected_call_index(&self, rows: &[CallRow], snapshot: Option<&ScanSnapshot>) -> Option<usize> {
        let (cid, step) = self.selected_call.as_ref()?;
        rows.iter().position(|r| {
            let s = self.call_session(r, snapshot);
            s.conversation_id == *cid && s.turns[r.turn_idx()].step_index() == *step
        })
    }

    pub(in crate::dashboard) fn step_call(&mut self, delta: isize, snapshot: Option<&ScanSnapshot>) -> bool {
        let next_sel = self.with_call_rows(snapshot, |rows, _, _, _| {
            if rows.is_empty() {
                return None;
            }
            let cur_idx = self.selected_call_index(rows, snapshot);
            let cur = cur_idx.unwrap_or(0);
            let next = (cur as isize + delta).clamp(0, (rows.len() - 1) as isize) as usize;
            if next == cur && cur_idx.is_some() {
                return None;
            }
            Some((next, self.call_key(&rows[next], snapshot)))
        });
        let Some((next, key)) = next_sel else {
            return false;
        };
        self.selected_call = Some(key);
        let vis = self.sessions_vis_rows.max(1);
        if next < self.scroll_rows {
            self.scroll_rows = next;
        } else if next >= self.scroll_rows + vis {
            self.scroll_rows = (next + 1).saturating_sub(vis);
        }
        true
    }

    pub(in crate::dashboard) fn call_tools_label(tool_pool: &[StrId], t: &TurnRecord, max_shown: usize) -> String {
        if t.is_checkpoint() {
            return "上下文压缩".to_string();
        }
        let ids = turn_tool_ids_from_pool(tool_pool, t);
        if ids.is_empty() {
            return "—".to_string();
        }
        // Collapse repeats (parallel calls of the same tool) into `name×N`, keeping first-seen order.
        let mut groups: Vec<(StrId, usize)> = Vec::new();
        for &id in ids {
            match groups.iter_mut().find(|g| g.0 == id) {
                Some(g) => g.1 += 1,
                None => groups.push((id, 1)),
            }
        }
        let shown: Vec<String> = groups
            .iter()
            .take(max_shown)
            .map(|&(id, c)| {
                let n = id.as_str();
                if c > 1 { format!("{n}×{c}") } else { n.to_string() }
            })
            .collect();
        let more = groups.len().saturating_sub(max_shown);
        if more > 0 {
            format!("{} +{}", shown.join(", "), more)
        } else {
            shown.join(", ")
        }
    }

    pub(in crate::dashboard) fn format_call_detail_clipboard(
        &self,
        snapshot: Option<&ScanSnapshot>,
        s: &SessionInfo,
        t: &TurnRecord,
        gap_secs: Option<i64>,
    ) -> String {
        let ws = self.format_workspace_short(snapshot, &s.workspace);
        let time = t
            .timestamp_utc()
            .map(|u| u.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "-".into());
        let cost_b = t.cost_breakdown();
        let cost = if cost_b.is_fully_unpriced(1) {
            "- (未定价)".to_string()
        } else {
            format!(
                "{} (新输入 {} / 缓存读 {} / 输出 {})",
                fmt_usd_precise(cost_b.total_usd()),
                fmt_usd_precise(cost_b.input_plus_write_usd()),
                fmt_usd_precise(cost_b.cache_read_usd),
                fmt_usd_precise(cost_b.output_usd),
            )
        };
        let tools = if !t.has_tools() {
            "无".to_string()
        } else {
            s.join_turn_tools(t, ", ")
        };
        let speed = match (t.gen_ds(), t.output_tps()) {
            (Some(ds), Some(v)) if t.is_stream_decode_tps() => format!(
                "{} · {:.0} tok/s (流式解码均速，已扣首字延迟)",
                crate::stats::fmt_gen_ds_short(ds),
                v
            ),
            (Some(ds), Some(v)) => format!(
                "{} · {:.0} tok/s (端到端均速，含首字等待与思考)",
                crate::stats::fmt_gen_ds_short(ds),
                v
            ),
            (Some(ds), None) => format!(
                "{} (过短或输出不足，不计均速)",
                crate::stats::fmt_gen_ds_short(ds)
            ),
            (None, _) if s.source.agent_family() != AgentFamily::Antigravity => {
                "- (当前日志无总耗时记录)".to_string()
            }
            (None, _) => "- (纯回复 / 压缩步骤无结束时间)".to_string(),
        };
        let thinking_disp = format_turn_thinking(t).unwrap_or_else(|| "无".to_string());
        format!(
            "调用明细 · {} · Step #{}\n- 时间: {} | 来源: {} | 会话: {} | 模型: {}{}\n- 估算 API 费用: {}\n- 总 Token: {} | 新输入: {} | 输出: {} | 缓存读: {} (命中 {:.1}%) | 缓存写: {}\n- 总耗时: {}\n- 工具({}): {} | 思考: {} | 距上一步: {}",
            self.format_session_title(snapshot, s),
            t.step_index(),
            time,
            s.source.family_label(),
            self.format_session_id(snapshot, &s.conversation_id),
            t.model_str(),
            if ws.is_empty() { String::new() } else { format!(" | 项目: {}", ws) },
            cost,
            fmt_commas(t.total_tokens()),
            fmt_commas(t.input_tokens()),
            fmt_commas(t.output_tokens()),
            fmt_commas(t.cache_read_tokens()),
            t.cache_hit_rate(),
            fmt_commas(t.cache_write_tokens()),
            speed,
            t.tool_count(),
            tools,
            thinking_disp,
            gap_secs.map(fmt_gap).unwrap_or_else(|| "-".into()),
        )
    }



    pub(in crate::dashboard) fn ordered_models_of<'a>(
        by_model: &'a BTreeMap<String, TokenCounts>,
        sort: ModelSort,
    ) -> (Vec<(&'a str, TokenCounts)>, Vec<(&'a str, TokenCounts)>) {
        let mut primary: Vec<(&'a str, TokenCounts)> = Vec::with_capacity(by_model.len());
        let mut secondary: Vec<(&'a str, TokenCounts)> = Vec::new();
        for (name, c) in by_model {
            if is_compaction_model(name) {
                secondary.push((name.as_str(), *c));
            } else {
                primary.push((name.as_str(), *c));
            }
        }
        match sort {
            ModelSort::TotalDesc => {
                primary.sort_by(|a, b| b.1.total_tokens().cmp(&a.1.total_tokens()));
            }
            ModelSort::CostDesc => {
                primary.sort_by(|a, b| {
                    b.1.cost
                        .total_usd()
                        .partial_cmp(&a.1.cost.total_usd())
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.1.total_tokens().cmp(&a.1.total_tokens()))
                });
            }
            ModelSort::HitRateAsc => {
                primary.sort_by(|a, b| {
                    a.1.cache_hit_rate()
                        .partial_cmp(&b.1.cache_hit_rate())
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.1.total_tokens().cmp(&a.1.total_tokens()))
                });
            }
            ModelSort::HitRateDesc => {
                primary.sort_by(|a, b| {
                    b.1.cache_hit_rate()
                        .partial_cmp(&a.1.cache_hit_rate())
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.1.total_tokens().cmp(&a.1.total_tokens()))
                });
            }
        }
        secondary.sort_by(|a, b| b.1.total_tokens().cmp(&a.1.total_tokens()));
        (primary, secondary)
    }

    pub(in crate::dashboard) fn ordered_models<'a>(
        &'a self,
        snapshot: Option<&'a ScanSnapshot>,
        sort: ModelSort,
    ) -> (Vec<(&'a str, TokenCounts)>, Vec<(&'a str, TokenCounts)>) {
        Self::ordered_models_of(&self.active_agg(snapshot).by_model, sort)
    }

    pub fn set_pricing_status(&mut self, msg: impl Into<String>, is_error: bool) {
        let dur = if is_error { 4500 } else { 2600 };
        self.pricing_status = Some((
            msg.into(),
            is_error,
            Instant::now() + std::time::Duration::from_millis(dur),
        ));
    }

    pub fn set_banner_status(&mut self, msg: impl Into<String>, is_error: bool) {
        let dur = if is_error { 4200 } else { 2400 };
        self.banner_status = Some((
            msg.into(),
            is_error,
            Instant::now() + std::time::Duration::from_millis(dur),
        ));
    }

    pub fn is_pricing_editor_active(&self) -> bool {
        self.active_tab == Tab::Models && self.model_view == ModelViewMode::Pricing
    }

    pub fn is_budget_editor_active(&self) -> bool {
        self.active_tab == Tab::Models && self.model_view == ModelViewMode::Budget
    }

    pub fn is_search_active(&self) -> bool {
        matches!(self.active_tab, Tab::Sessions | Tab::Calls)
    }

    /// Whether the active tab is filtered by the top-bar `DateScope` selector.
    /// `按天` and `按周` (incl. `按月`) are full-history time-series views and stay independent of narrow scopes.
    pub fn tab_uses_scope(&self) -> bool {
        !matches!(self.active_tab, Tab::Daily | Tab::Weekly)
    }

    pub fn is_custom_date_active(&self) -> bool {
        self.tab_uses_scope() && self.scope == DateScope::Custom
    }

    pub(in crate::dashboard) fn scope_covers_filter(
        scope: DateScope,
        custom_since: Option<NaiveDate>,
        custom_until: Option<NaiveDate>,
        filter: &SessionFilter,
        today: NaiveDate,
    ) -> bool {
        let (since, until): (Option<NaiveDate>, Option<NaiveDate>) = match scope {
            DateScope::Today => (Some(today), Some(today)),
            DateScope::Days7 => (today.checked_sub_days(chrono::Days::new(6)), Some(today)),
            DateScope::Days30 => (today.checked_sub_days(chrono::Days::new(29)), Some(today)),
            DateScope::All => return true,
            DateScope::Custom => (custom_since, custom_until),
        };
        match filter {
            SessionFilter::Date(day_str) => {
                let Ok(d) = NaiveDate::parse_from_str(day_str, "%Y-%m-%d") else {
                    return true;
                };
                since.map(|s| d >= s).unwrap_or(true) && until.map(|u| d <= u).unwrap_or(true)
            }
            SessionFilter::Week(wk_str) => {
                let Some((mon, sun)) = iso_week_bounds(wk_str) else {
                    return true;
                };
                let eff_end = sun.min(today).max(mon);
                since.map(|s| mon >= s).unwrap_or(true) && until.map(|u| eff_end <= u).unwrap_or(true)
            }
            _ => true,
        }
    }


    #[cfg(test)]
    pub(in crate::dashboard) fn ensure_filtered(&mut self, snapshot: &ScanSnapshot) {
        self.ensure_filtered_at(snapshot, Local::now().date_naive());
    }

    pub(in crate::dashboard) fn ensure_filtered_at(&mut self, snapshot: &ScanSnapshot, today: NaiveDate) {
        let snap_ptr = snapshot.sessions.as_ptr() as usize;
        let same_borrowed = !self.borrowing_all_scope
            || (self.last_snap_ptr == snap_ptr && self.all_sessions_count == snapshot.sessions.len());
        if !self.dirty_filter && self.cached_date == today && same_borrowed {
            return;
        }
        self.cached_date = today;
        let has_any_pinned = snapshot.session_meta.values().any(|m| m.pinned);
        let (all_root, all_sub) = Self::session_split_counts_of(&snapshot.sessions);

        let effective_all = self.scope == DateScope::All
            || (self.scope == DateScope::Custom
                && self.custom_since.is_none()
                && self.custom_until.is_none());
        if effective_all {
            // Zero-clone DateScope::All and unbounded DateScope::Custom(None, None):
            // borrow `snapshot.sessions` and `snapshot.agg` directly instead of deep-cloning
            // 234+ sessions and all BTreeMaps (~4.5 MB saved!).
            self.borrowing_all_scope = true;
            self.last_snap_ptr = snap_ptr;
            self.cached_sessions.clear();
            self.cached_sessions.shrink_to_fit();
            self.cached_agg = AggregatedStats::default();
            self.pinned_out_of_scope.clear();
            self.pinned_out_of_scope.shrink_to_fit();
            if has_any_pinned {
                let all_ids: HashSet<&str> = snapshot
                    .sessions
                    .iter()
                    .map(|s| s.conversation_id.as_str())
                    .collect();
                self.pinned_ids = snapshot
                    .session_meta
                    .iter()
                    .filter(|(k, m)| m.pinned && all_ids.contains(k.as_str()))
                    .map(|(k, _)| k.clone())
                    .collect();
            } else {
                self.pinned_ids.clear();
            }
            self.cached_root_sessions = all_root;
            self.cached_sub_sessions = all_sub;
        } else {
            self.borrowing_all_scope = false;
            self.last_snap_ptr = 0;
            let (sessions, agg) =
                filter_snapshot_range(snapshot, self.scope, self.custom_since, self.custom_until);
            let pinned_out_of_scope: Vec<SessionInfo> = if has_any_pinned {
                let all_ids: HashSet<&str> = snapshot
                    .sessions
                    .iter()
                    .map(|s| s.conversation_id.as_str())
                    .collect();
                self.pinned_ids = snapshot
                    .session_meta
                    .iter()
                    .filter(|(k, m)| m.pinned && all_ids.contains(k.as_str()))
                    .map(|(k, _)| k.clone())
                    .collect();
                if self.pinned_ids.is_empty() {
                    Vec::new()
                } else {
                    let in_scope_ids: HashSet<&str> = sessions
                        .iter()
                        .map(|s| s.conversation_id.as_str())
                        .collect();
                    snapshot
                        .sessions
                        .iter()
                        .filter(|s| {
                            self.pinned_ids.contains(&s.conversation_id)
                                && !in_scope_ids.contains(s.conversation_id.as_str())
                        })
                        .cloned()
                        .collect()
                }
            } else {
                self.pinned_ids.clear();
                Vec::new()
            };
            let (cached_root, cached_sub) = Self::session_split_counts_of(&sessions);
            self.cached_sessions = sessions;
            self.pinned_out_of_scope = pinned_out_of_scope;
            self.cached_agg = agg;
            self.cached_root_sessions = cached_root;
            self.cached_sub_sessions = cached_sub;
        }

        // Invalidate Redactor lazily (zero allocation when privacy_mode == false!).
        *self.redactor.get_mut() = Redactor::default();
        self.redactor_built.set(false);

        if self.pinned_ids.is_empty() {
            self.pinned_only = false;
        }
        if !self.overview_top_chosen {
            let has_official = snapshot
                .statusline
                .as_ref()
                .map(|s| s.provenance(Utc::now()) != QuotaProvenance::LocalEstimate)
                .unwrap_or(false);
            self.overview_top = if has_official {
                OverviewTopMode::QuotaPace
            } else {
                OverviewTopMode::WeeklyCompare
            };
        }
        self.all_total = snapshot.agg.total;
        self.all_sessions_count = snapshot.sessions.len();
        self.all_root_sessions = all_root;
        self.all_sub_sessions = all_sub;
        self.has_non_antigravity = snapshot.has_non_antigravity();
        self.dirty_filter = false;
        self.data_gen = self.data_gen.wrapping_add(1);
        self.clear_view_caches();

        // Only eagerly build `session_rows_cache` when already on `Tab::Sessions`; on all other
        // tabs validate `selected_session` via a zero-alloc scan and defer row-cache building.
        if self.active_tab == Tab::Sessions {
            let replacement = self.with_display_sessions_for_tab(Some(snapshot), |visible| {
                let keep = self
                    .selected_session
                    .as_ref()
                    .map(|id| visible.iter().any(|r| &self.row_session(r, Some(snapshot)).conversation_id == id))
                    .unwrap_or(false);
                if keep {
                    None
                } else {
                    Some(visible.first().map(|r| self.row_session(r, Some(snapshot)).conversation_id.clone()))
                }
            });
            if let Some(new_sel) = replacement {
                self.selected_session = new_sel;
            }
        } else if let Some(ref sel_id) = self.selected_session {
            let exists = self
                .active_sessions(Some(snapshot))
                .iter()
                .chain(self.pinned_out_of_scope.iter())
                .any(|s| &s.conversation_id == sel_id);
            if !exists {
                self.selected_session = None;
            }
        }
    }
}
