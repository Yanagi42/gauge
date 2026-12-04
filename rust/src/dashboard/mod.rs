//! Direct2D Editorial Analytics Dashboard (`rust/src/dashboard/`).
//!
//! Cohesive module layout:
//!   - `types`: view modes, click actions, hit-test geometry, and row cache keys
//!   - `format`: zero-alloc hot-path formatters, source tags, and `Redactor`
//!   - `filter`: date-scope slicing, session/call filtering, and cached row indices
//!   - `export`: privacy-aware CSV/JSON exporters & editor field formatters
//!   - `input`: surface lifecycle, telemetry repaint gating, pointer/scroll & `apply_action`
//!   - `widgets`: header, hero strip, virtual table, and scrollbar primitives
//!   - `tabs/*`: per-view renderers (`overview`, `timeline`, `models`, `sessions`, `calls`, `system`)

mod export;
mod filter;
mod format;
mod input;
mod tabs;
mod types;
mod widgets;

#[cfg(test)]
mod tests;

use chrono::{Local, NaiveDate};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;
use windows::core::Result;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::d2d::{
    draw_text, fill_round_rect, is_recreate_target_err, rect_f, stroke_round_rect, theme_for,
    D2DFactories, Fonts, WindowSurface,
};
use crate::quota::{
    default_statusline_config_path, inspect_default_cli_statusline, load_statusline_config,
    CliStatuslineStatus, StatuslineConfig,
};
use crate::stats::{
    AggregatedStats, DateScope, ScanSnapshot, SessionInfo, SessionSort, TokenCounts,
};
use crate::telemetry::SystemTelemetry;

pub use filter::SessionFilter;
pub use format::{
    fmt_relative_time_cn, format_active_sources_line, format_source_tag, format_turn_thinking,
    redact_data_dir, redact_pricing_path, Redactor,
};
pub use types::{
    BreakdownMode, CallSort, ClickAction, DailyViewMode, ModelCardMetric, ModelSort,
    ModelViewMode, OverviewTopMode, Tab, TelemetryRepaintMode, WeeklyMode,
};

use types::{
    CallRowsCache, DiscretePlot, HeroBlock4Layout, HeroTelemetrySig, HitBox, HoverSig,
    ScrollbarGeom, SessionDetailCache, SessionRowsCache,
};


pub struct DashboardView {
    surface: Option<WindowSurface>,
    pub active_tab: Tab,
    prev_token_tab: Tab,
    pub daily_view: DailyViewMode,
    pub overview_top: OverviewTopMode,
    overview_top_chosen: bool,
    pub weekly_mode: WeeklyMode,
    pub breakdown_mode: BreakdownMode,
    pub model_card_metric: ModelCardMetric,
    pub model_view: ModelViewMode,
    pub model_sort: ModelSort,
    pub scope: DateScope,
    pub custom_since: Option<NaiveDate>,
    pub custom_until: Option<NaiveDate>,
    pub custom_date_rects: Option<[D2D_RECT_F; 2]>,
    pub custom_date_focused: Option<usize>,
    pub search_query: String,
    pub search_field_rect: Option<D2D_RECT_F>,
    pub search_focused: bool,
    pub sort: SessionSort,
    pub session_filter: Option<SessionFilter>,
    pub cost_mode: bool,
    pub group_subagents: bool,
    pub pinned_only: bool,
    pub privacy_mode: bool,
    pub fresh_only: bool,
    pub selected_session: Option<String>,
    pub call_sort: CallSort,
    /// Selected call as `(conversation_id, step_index)`.
    pub selected_call: Option<(String, i64)>,
    /// Restricts the call log to one session (drill-down from the Sessions tab).
    pub call_session_filter: Option<String>,
    call_copied_until: Option<Instant>,
    pub pricing_selected_model: Option<String>,
    pub pricing_editing_custom_key: Option<String>,
    pub pricing_status: Option<(String, bool, Instant)>,
    pub pricing_field_rects: Option<[D2D_RECT_F; 5]>,
    pub budget_field_rects: Option<[D2D_RECT_F; 4]>,
    pub pricing_focused_field: Option<usize>,
    pub export_btn_rect: Option<D2D_RECT_F>,
    pub detail_more_btn_rect: Option<D2D_RECT_F>,
    pub mouse_dip: Option<(f32, f32)>,
    pub scroll_rows: usize,
    max_scroll: usize,
    sessions_vis_rows: usize,
    scrollbar: Option<ScrollbarGeom>,
    scrollbar_drag_grab_y: Option<f32>,
    scrollbar_hovered: bool,
    hit_boxes: Vec<HitBox>,
    session_row_rects: Vec<(D2D_RECT_F, String)>,
    plot_rects: Vec<D2D_RECT_F>,
    discrete_plots: Vec<DiscretePlot>,
    last_hover_sig: HoverSig,
    copied_until: Option<Instant>,
    session_copied_until: Option<Instant>,
    pub resume_cmd_copied_until: Option<Instant>,
    banner_status: Option<(String, bool, Instant)>,
    cached_sessions: Vec<SessionInfo>,
    pinned_out_of_scope: Vec<SessionInfo>,
    pinned_ids: HashSet<String>,
    cached_agg: AggregatedStats,
    /// When true, `scope == DateScope::All` borrows `snapshot.sessions` & `snapshot.agg` zero-copy.
    borrowing_all_scope: bool,
    last_snap_ptr: usize,
    all_total: TokenCounts,
    all_sessions_count: usize,
    all_root_sessions: usize,
    all_sub_sessions: usize,
    cached_root_sessions: usize,
    cached_sub_sessions: usize,
    has_non_antigravity: bool,
    redactor: RefCell<Redactor>,
    redactor_built: Cell<bool>,
    cached_date: NaiveDate,
    dirty_filter: bool,
    data_gen: u64,
    session_rows_cache: RefCell<Option<SessionRowsCache>>,
    overview_rows_cache: RefCell<Option<SessionRowsCache>>,
    call_rows_cache: RefCell<Option<CallRowsCache>>,
    session_detail_cache: RefCell<Option<SessionDetailCache>>,
    last_hero_telemetry_sig: Option<HeroTelemetrySig>,
    hero_block4_layout: Option<HeroBlock4Layout>,
    last_full_paint: Option<Instant>,
    had_active_toast: bool,
    pub cli_statusline_status: CliStatuslineStatus,
    pub statusline_cfg: StatuslineConfig,
}



impl DashboardView {
    pub fn new(
        fresh_only: bool,
        scope: DateScope,
        cost_mode: bool,
        group_subagents: bool,
        privacy_mode: bool,
    ) -> Self {
        let today = Local::now().date_naive();
        Self {
            surface: None,
            active_tab: Tab::Overview,
            prev_token_tab: Tab::Overview,
            daily_view: DailyViewMode::Bars,
            overview_top: OverviewTopMode::WeeklyCompare,
            overview_top_chosen: false,
            weekly_mode: WeeklyMode::Weekly,
            breakdown_mode: BreakdownMode::Model,
            model_card_metric: ModelCardMetric::Volume,
            model_view: ModelViewMode::CacheCompare,
            model_sort: ModelSort::TotalDesc,
            scope,
            custom_since: today.checked_sub_days(chrono::Days::new(6)),
            custom_until: Some(today),
            custom_date_rects: None,
            custom_date_focused: None,
            search_query: String::new(),
            search_field_rect: None,
            search_focused: false,
            sort: SessionSort::Recent,
            session_filter: None,
            cost_mode,
            group_subagents,
            pinned_only: false,
            privacy_mode,
            fresh_only,
            selected_session: None,
            call_sort: CallSort::Recent,
            selected_call: None,
            call_session_filter: None,
            call_copied_until: None,
            pricing_selected_model: None,
            pricing_editing_custom_key: None,
            pricing_status: None,
            pricing_field_rects: None,
            budget_field_rects: None,
            pricing_focused_field: None,
            export_btn_rect: None,
            detail_more_btn_rect: None,
            mouse_dip: None,
            scroll_rows: 0,
            max_scroll: 0,
            sessions_vis_rows: 6,
            scrollbar: None,
            scrollbar_drag_grab_y: None,
            scrollbar_hovered: false,
            hit_boxes: Vec::new(),
            session_row_rects: Vec::new(),
            plot_rects: Vec::new(),
            discrete_plots: Vec::new(),
            last_hover_sig: HoverSig::default(),
            copied_until: None,
            session_copied_until: None,
            resume_cmd_copied_until: None,
            banner_status: None,
            cached_sessions: Vec::new(),
            pinned_out_of_scope: Vec::new(),
            pinned_ids: HashSet::new(),
            cached_agg: AggregatedStats::default(),
            borrowing_all_scope: false,
            last_snap_ptr: 0,
            all_total: TokenCounts::default(),
            all_sessions_count: 0,
            all_root_sessions: 0,
            all_sub_sessions: 0,
            cached_root_sessions: 0,
            cached_sub_sessions: 0,
            has_non_antigravity: false,
            redactor: RefCell::new(Redactor::default()),
            redactor_built: Cell::new(false),
            cached_date: today,
            dirty_filter: true,
            data_gen: 0,
            session_rows_cache: RefCell::new(None),
            overview_rows_cache: RefCell::new(None),
            call_rows_cache: RefCell::new(None),
            session_detail_cache: RefCell::new(None),
            last_hero_telemetry_sig: None,
            hero_block4_layout: None,
            last_full_paint: None,
            had_active_toast: false,
            cli_statusline_status: inspect_default_cli_statusline(),
            statusline_cfg: default_statusline_config_path()
                .map(|p| load_statusline_config(&p))
                .unwrap_or_default(),
        }
    }


    #[allow(clippy::too_many_arguments)]
    pub fn render_to_hwnd(
        &mut self,
        factories: &D2DFactories,
        fonts: &Fonts,
        hwnd: HWND,
        dpi: f32,
        snapshot: &ScanSnapshot,
        telemetry: &SystemTelemetry,
        human: bool,
        light_theme: bool,
        alert_level: u8,
    ) -> Result<()> {
        let now_local = Local::now();
        self.ensure_filtered_at(snapshot, now_local.date_naive());
        self.maybe_release_calls_cache();

        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let px_w = (rc.right - rc.left).max(1);
        let px_h = (rc.bottom - rc.top).max(1);
        let scale = dpi / 96.0;
        let w = px_w as f32 / scale;
        let h = px_h as f32 / scale;

        let mut surface = match self.surface.take() {
            Some(mut existing) => {
                if !existing.matches(px_w, px_h, dpi) {
                    if existing.resize(px_w, px_h, dpi).is_ok() {
                        existing
                    } else {
                        WindowSurface::new(factories, hwnd, px_w, px_h, dpi)?
                    }
                } else {
                    existing
                }
            }
            None => WindowSurface::new(factories, hwnd, px_w, px_h, dpi)?,
        };

        let theme = theme_for(light_theme);

        // Retry once if `EndDraw` returns `D2DERR_RECREATE_TARGET` (device/surface reset).
        let mut last_err = None;
        for attempt in 0..2 {
            self.hit_boxes.clear();
            self.session_row_rects.clear();
            self.plot_rects.clear();
            self.discrete_plots.clear();
            self.scrollbar = None;
            self.pricing_field_rects = None;
            self.budget_field_rects = None;
            self.search_field_rect = None;
            self.custom_date_rects = None;
            self.export_btn_rect = None;
            self.detail_more_btn_rect = None;
            self.hero_block4_layout = None;

            let res = fonts.with_dash(factories, |df| {
                surface.render(|rt| {
                    unsafe {
                        rt.Clear(Some(&theme.bg));
                    }
                    self.draw_header(factories, rt, df, theme, w, human, light_theme, alert_level);
                    let y_off = if self.is_custom_date_active() {
                        self.draw_custom_date_bar(rt, df, theme, w);
                        32.0
                    } else {
                        0.0
                    };
                    self.draw_hero_strip(factories, rt, df, theme, w, 58.0 + y_off, snapshot, telemetry, human);

                    let body = rect_f(
                        20.0,
                        148.0 + y_off,
                        (w - 40.0).max(200.0),
                        (h - 166.0 - y_off).max(180.0),
                    );
                    match self.active_tab {
                        Tab::Overview => self.draw_overview_tab(factories, rt, df, theme, body, snapshot, human, now_local),
                        Tab::Daily => self.draw_daily_tab(rt, df, theme, body, snapshot, human, now_local),
                        Tab::Weekly => self.draw_weekly_tab(rt, df, theme, body, snapshot, human),
                        Tab::Models => self.draw_models_tab(factories, rt, df, theme, body, snapshot, human, now_local),
                        Tab::Sessions => self.draw_sessions_tab(factories, rt, df, theme, body, snapshot, human, now_local),
                        Tab::Calls => self.draw_calls_tab(factories, rt, df, theme, body, snapshot, human),
                        Tab::System => self.draw_system_tab(factories, rt, df, theme, body, snapshot, telemetry),
                    }

                    // Quiet bottom-center ephemeral confirmation toast (export / statusline copy)
                    if let Some((ref msg, is_err, until)) = self.banner_status {
                        if Instant::now() < until {
                            let tw = (factories.measure_text_width_uncached(msg, &df.ui_small) + 28.0).clamp(180.0, w - 60.0);
                            let th = 28.0;
                            let tr = rect_f((w - tw) * 0.5, h - th - 14.0, tw, th);
                            fill_round_rect(rt, tr, 7.0, theme.tooltip_bg);
                            stroke_round_rect(rt, tr, 7.0, if is_err { theme.danger } else { theme.sage }, 1.0);
                            draw_text(rt, msg, &df.ui_small_center, tr, if is_err { theme.danger } else { theme.text });
                        }
                    }
                })
            });

            match res {
                Ok(Ok(())) => {
                    self.surface = Some(surface);
                    let now = Instant::now();
                    self.last_full_paint = Some(now);
                    self.had_active_toast = self.has_active_toast(now);
                    self.last_hero_telemetry_sig = Some(HeroTelemetrySig::from_telemetry(telemetry));
                    return Ok(());
                }
                Ok(Err(e)) if attempt == 0 && is_recreate_target_err(&e) => {
                    drop(surface);
                    surface = WindowSurface::new(factories, hwnd, px_w, px_h, dpi)?;
                }
                Ok(Err(e)) | Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        self.last_hero_telemetry_sig = None;
        Err(last_err.unwrap_or_else(windows::core::Error::empty))
    }
}
