//! Surface lifecycle, telemetry repaint gating, pointer/scroll input, and click action dispatch.

use chrono::Local;
use std::time::Instant;
use windows::core::Result;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::d2d::{fill_rect, hit_rect, rect_f, theme_for, D2DFactories, Fonts};
use crate::pricing::{fmt_cost, fmt_usd_precise};
use crate::quota::{default_statusline_config_path, save_statusline_config};
#[cfg(test)]
use crate::stats::AggregatedStats;
use crate::stats::{
    fmt_commas, fmt_compact, DateScope, ModelCacheStats, ScanSnapshot, TokenCounts,
};
use crate::telemetry::{apply_win11_frame, copy_text_to_clipboard, SystemTelemetry};

use super::filter::SessionFilter;
use super::format::Redactor;
use super::types::{
    ClickAction, HeroTelemetrySig, HoverSig, ModelViewMode, OverviewTopMode, Tab,
    TelemetryRepaintMode,
};
use super::DashboardView;

impl DashboardView {

    pub fn mark_data_dirty(&mut self) {
        self.dirty_filter = true;
    }

    /// Keeps `WindowSurface` alive across `WM_SIZE` / `WM_DPICHANGED` so `WindowSurface::resize()`
    /// resizes the `ID2D1HwndRenderTarget` and updates DPI in-place without recreating it.
    pub fn on_resize_or_dpi_change(&mut self) {
        self.last_hero_telemetry_sig = None;
        self.hero_block4_layout = None;
    }

    #[allow(dead_code)]
    pub fn invalidate_surface(&mut self) {
        self.surface = None;
        self.last_hero_telemetry_sig = None;
        self.hero_block4_layout = None;
    }

    /// Releases rendering surface, cloned session/aggregate caches, hit-test vectors, redactor,
    /// and transient banners while preserving user navigation/filter/theme preferences.
    #[cfg(test)]
    pub fn on_hide(&mut self) {
        self.mouse_dip = None;
        self.scrollbar = None;
        self.scrollbar_drag_grab_y = None;
        self.scrollbar_hovered = false;
        self.pricing_focused_field = None;
        self.search_focused = false;
        self.custom_date_focused = None;
        self.pricing_field_rects = None;
        self.budget_field_rects = None;
        self.search_field_rect = None;
        self.custom_date_rects = None;
        self.export_btn_rect = None;
        self.detail_more_btn_rect = None;
        self.last_hover_sig = HoverSig::default();
        self.last_hero_telemetry_sig = None;
        self.hero_block4_layout = None;
        self.last_full_paint = None;
        self.had_active_toast = false;

        // Clear transient banners/toast timers and shrink empty search buffer capacity.
        self.banner_status = None;
        self.pricing_status = None;
        self.copied_until = None;
        self.session_copied_until = None;
        self.resume_cmd_copied_until = None;
        self.call_copied_until = None;
        if self.search_query.is_empty() {
            self.search_query.shrink_to_fit();
        }

        self.surface = None;

        self.cached_sessions.clear();
        self.cached_sessions.shrink_to_fit();
        self.pinned_out_of_scope.clear();
        self.pinned_out_of_scope.shrink_to_fit();
        self.pinned_ids.clear();
        self.pinned_ids.shrink_to_fit();
        self.cached_agg = AggregatedStats::default();
        self.borrowing_all_scope = false;
        self.last_snap_ptr = 0;
        *self.redactor.get_mut() = Redactor::default();
        self.redactor_built.set(false);
        self.cached_root_sessions = 0;
        self.cached_sub_sessions = 0;

        self.hit_boxes.clear();
        self.hit_boxes.shrink_to_fit();
        self.session_row_rects.clear();
        self.session_row_rects.shrink_to_fit();
        self.plot_rects.clear();
        self.plot_rects.shrink_to_fit();
        self.discrete_plots.clear();
        self.discrete_plots.shrink_to_fit();

        self.clear_view_caches();
        self.data_gen = self.data_gen.wrapping_add(1);
        self.dirty_filter = true;
    }

    pub(in crate::dashboard) fn has_active_toast(&self, now: Instant) -> bool {
        self.copied_until.is_some_and(|t| now < t)
            || self.session_copied_until.is_some_and(|t| now < t)
            || self.resume_cmd_copied_until.is_some_and(|t| now < t)
            || self.call_copied_until.is_some_and(|t| now < t)
            || self.banner_status.as_ref().is_some_and(|(_, _, t)| now < *t)
            || self.pricing_status.as_ref().is_some_and(|(_, _, t)| now < *t)
    }

    /// Decides the minimal repaint required for a 1s telemetry tick while the dashboard is visible:
    ///   - `Full` on `Tab::System`, date rollover, dirty data, toast expiry, or periodic countdown refresh
    ///   - `Skip` when Hero Block 4 displayed CPU%/RAM%/GB values are unchanged
    ///   - `PartialHero` when only Hero Block 4 changed on non-System tabs (~2.5% of pixels)
    pub fn on_telemetry_tick(&mut self, telemetry: &SystemTelemetry) -> TelemetryRepaintMode {
        if self.active_tab == Tab::System || self.dirty_filter {
            return TelemetryRepaintMode::Full;
        }
        let now = Instant::now();
        if self.cached_date != Local::now().date_naive() {
            return TelemetryRepaintMode::Full;
        }
        let toast_now = self.has_active_toast(now);
        if self.had_active_toast && !toast_now {
            return TelemetryRepaintMode::Full;
        }
        let has_live_countdown = (self.active_tab == Tab::Overview
            && self.overview_top == OverviewTopMode::QuotaPace)
            || (self.active_tab == Tab::Models && self.model_view == ModelViewMode::Budget);
        if has_live_countdown
            && self
                .last_full_paint
                .map(|t| now.duration_since(t) >= std::time::Duration::from_secs(15))
                .unwrap_or(true)
        {
            return TelemetryRepaintMode::Full;
        }
        let sig = HeroTelemetrySig::from_telemetry(telemetry);
        if self.last_hero_telemetry_sig == Some(sig) {
            return TelemetryRepaintMode::Skip;
        }
        if self.surface.is_some() && self.hero_block4_layout.is_some() {
            TelemetryRepaintMode::PartialHero
        } else {
            TelemetryRepaintMode::Full
        }
    }

    /// Repaints ONLY Hero Strip Block 4 (CPU/RAM rings + GB text) inside the retained
    /// `ID2D1HwndRenderTarget` backbuffer. Returns `Err` if the surface or layout is unavailable
    /// or `D2DERR_RECREATE_TARGET` fires so the caller falls back to a full `InvalidateRect`.
    #[allow(clippy::too_many_arguments)]
    pub fn repaint_hero_telemetry_only(
        &mut self,
        factories: &D2DFactories,
        fonts: &Fonts,
        hwnd: HWND,
        dpi: f32,
        telemetry: &SystemTelemetry,
        light_theme: bool,
    ) -> Result<()> {
        let Some(layout) = self.hero_block4_layout else {
            return Err(windows::core::Error::empty());
        };
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let px_w = (rc.right - rc.left).max(1);
        let px_h = (rc.bottom - rc.top).max(1);
        let matches = self
            .surface
            .as_ref()
            .is_some_and(|s| s.matches(px_w, px_h, dpi));
        if !matches {
            return Err(windows::core::Error::empty());
        }

        let theme = theme_for(light_theme);
        let sys_act = self.active_tab == Tab::System;
        let sys_hov = self
            .mouse_dip
            .map(|(mx, my)| hit_rect(&layout.b4, mx, my))
            .unwrap_or(false);
        let clip_dip = rect_f(
            layout.x3 + 1.0,
            layout.y + 1.0,
            (layout.band.right - layout.x3 - 2.0).max(1.0),
            (layout.h - 2.0).max(1.0),
        );

        let surface = self.surface.take().expect("checked surface");
        let res = fonts.with_dash(factories, |df| {
            surface.render_clip(clip_dip, |rt| {
                fill_rect(rt, clip_dip, theme.surface);
                Self::draw_hero_block4(
                    factories,
                    rt,
                    df,
                    theme,
                    layout,
                    telemetry,
                    sys_act,
                    sys_hov,
                );
            })
        });
        match res {
            Ok(Ok(())) => {
                self.surface = Some(surface);
                self.last_hero_telemetry_sig = Some(HeroTelemetrySig::from_telemetry(telemetry));
                Ok(())
            }
            Ok(Err(e)) => {
                // Surface lost/invalid (`D2DERR_RECREATE_TARGET`, etc.); drop it so fallback full paint recreates cleanly.
                self.last_hero_telemetry_sig = None;
                Err(e)
            }
            Err(e) => {
                self.last_hero_telemetry_sig = None;
                Err(e)
            }
        }
    }

    pub fn on_scroll(&mut self, delta: i16) {
        if delta > 0 {
            self.scroll_rows = self.scroll_rows.saturating_sub(2);
        } else if delta < 0 {
            self.scroll_rows = (self.scroll_rows + 2).min(self.max_scroll);
        }
    }

    #[cfg(test)]
    pub fn is_dragging_scrollbar(&self) -> bool {
        self.scrollbar_drag_grab_y.is_some()
    }

    /// Handles left-button press on the vertical scrollbar. Returns `true` when the scrollbar
    /// captured the press (thumb drag preserving grab offset, or track click jumping + dragging).
    pub fn on_mouse_down(&mut self, x: f32, y: f32) -> bool {
        let Some(sb) = self.scrollbar else {
            return false;
        };
        if !hit_rect(&sb.hit_rect, x, y) {
            return false;
        }
        self.mouse_dip = Some((x, y));
        self.scrollbar_hovered = true;
        if y >= sb.thumb_y && y <= sb.thumb_y + sb.thumb_h {
            self.scrollbar_drag_grab_y = Some(y - sb.thumb_y);
        } else {
            let desired_top = y - sb.thumb_h * 0.5;
            self.scroll_rows = sb.scroll_for_thumb_top(desired_top).min(self.max_scroll);
            self.scrollbar_drag_grab_y = Some(sb.thumb_h * 0.5);
        }
        true
    }

    /// Ends an active scrollbar drag on `WM_LBUTTONUP`. Returns `true` if a drag was active so
    /// the caller suppresses normal click hit-testing underneath.
    pub fn on_mouse_up_scrollbar(&mut self) -> bool {
        if self.scrollbar_drag_grab_y.take().is_some() {
            self.scrollbar_hovered = self
                .mouse_dip
                .and_then(|(mx, my)| self.scrollbar.map(|sb| hit_rect(&sb.hit_rect, mx, my)))
                .unwrap_or(false);
            true
        } else {
            false
        }
    }

    /// Releases scrollbar drag cleanly if Windows steals mouse capture (`WM_CAPTURECHANGED`).
    pub fn on_capture_changed(&mut self) -> bool {
        self.on_mouse_up_scrollbar()
    }

    pub fn is_hovering_interactive(&self) -> bool {
        if self.scrollbar_drag_grab_y.is_some() || self.scrollbar_hovered {
            return true;
        }
        let Some((mx, my)) = self.mouse_dip else {
            return false;
        };
        self.hit_boxes.iter().any(|hb| hit_rect(&hb.rect, mx, my))
    }

    /// Updates cursor position and returns `true` only when hover/drag visuals actually change:
    /// active scrollbar drag, entering/leaving scrollbar or hitbox, changing discrete chart slot
    /// (bar/cell/row/sample), or moving inside/leaving a continuous plot rect.
    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        self.mouse_dip = Some((x, y));
        if let Some(grab_y) = self.scrollbar_drag_grab_y {
            if let Some(sb) = self.scrollbar {
                let next = sb.scroll_for_thumb_top(y - grab_y).min(self.max_scroll);
                let changed = next != self.scroll_rows;
                self.scroll_rows = next;
                self.scrollbar_hovered = true;
                return changed;
            }
            self.scrollbar_drag_grab_y = None;
        }
        let sb_hov = self.scrollbar.is_some_and(|sb| hit_rect(&sb.hit_rect, x, y));
        let sb_changed = sb_hov != self.scrollbar_hovered;
        self.scrollbar_hovered = sb_hov;

        let hb_idx = self.hit_boxes.iter().rposition(|hb| hit_rect(&hb.rect, x, y));
        let continuous_plot = self.plot_rects.iter().any(|r| hit_rect(r, x, y));
        let discrete_slot = self
            .discrete_plots
            .iter()
            .enumerate()
            .find_map(|(pi, dp)| dp.hit_slot(x, y).map(|si| (pi, si)));
        let sig = HoverSig {
            hit_box: hb_idx,
            continuous_plot,
            discrete_slot,
        };
        let changed = sb_changed
            || continuous_plot
            || self.last_hover_sig.continuous_plot
            || sig != self.last_hover_sig;
        self.last_hover_sig = sig;
        changed
    }

    pub fn on_mouse_leave(&mut self) -> bool {
        // Keep active scrollbar drag alive while mouse capture routes events outside the client rect.
        if self.scrollbar_drag_grab_y.is_some() {
            return false;
        }
        self.mouse_dip = None;
        let had_sb = self.scrollbar_hovered;
        self.scrollbar_hovered = false;
        let had_hover = self.last_hover_sig.hit_box.is_some()
            || self.last_hover_sig.continuous_plot
            || self.last_hover_sig.discrete_slot.is_some();
        self.last_hover_sig = HoverSig::default();
        had_hover || had_sb
    }

    pub fn open_sessions_tab(&mut self) {
        self.active_tab = Tab::Sessions;
        self.prev_token_tab = Tab::Sessions;
        self.scroll_rows = 0;
        self.scrollbar_drag_grab_y = None;
        self.scrollbar_hovered = false;
        self.maybe_release_calls_cache();
    }

    pub fn open_budget_bridge_tab(&mut self) {
        self.active_tab = Tab::Models;
        self.prev_token_tab = Tab::Models;
        self.model_view = ModelViewMode::Budget;
        self.scroll_rows = 0;
        self.scrollbar_drag_grab_y = None;
        self.scrollbar_hovered = false;
        self.refresh_statusline_bridge_state();
        self.maybe_release_calls_cache();
    }

    pub fn hit_test_click(&self, x: f32, y: f32) -> Option<ClickAction> {
        for hb in self.hit_boxes.iter().rev() {
            if hit_rect(&hb.rect, x, y) {
                return Some(hb.action.clone());
            }
        }
        None
    }

    /// Independent session-row hit-tester for right-click context menus (`WM_RBUTTONUP`) on both
    /// the Overview recent list and the Sessions list (immune to nested star button hitboxes).
    pub fn hit_test_session_row(&self, x: f32, y: f32) -> Option<String> {
        for (rect, cid) in self.session_row_rects.iter().rev() {
            if hit_rect(rect, x, y) {
                return Some(cid.clone());
            }
        }
        None
    }

    /// Returns `(need_data_refresh, prefs_changed)`.
    pub fn apply_action(
        &mut self,
        hwnd: HWND,
        action: ClickAction,
        snapshot: Option<&ScanSnapshot>,
        human: &mut bool,
        light_theme: &mut bool,
    ) -> (bool, bool) {
        self.scrollbar_drag_grab_y = None;
        let out = match action {
            ClickAction::SelectTab(t) => {
                if t != Tab::System {
                    self.prev_token_tab = t;
                }
                self.active_tab = t;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::ToggleSystemView => {
                if self.active_tab == Tab::System {
                    self.active_tab = self.prev_token_tab;
                } else {
                    self.prev_token_tab = self.active_tab;
                    self.active_tab = Tab::System;
                }
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::SelectDailyView(mode) => {
                self.daily_view = mode;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::SelectOverviewTop(mode) => {
                self.overview_top = mode;
                self.overview_top_chosen = true;
                (false, false)
            }
            ClickAction::SelectWeeklyMode(m) => {
                self.weekly_mode = m;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::SelectBreakdown(mode) => {
                self.breakdown_mode = mode;
                (false, false)
            }
            ClickAction::SelectModelCardMetric(metric) => {
                self.model_card_metric = metric;
                (false, false)
            }
            ClickAction::SelectModelView(mode) => {
                self.model_view = mode;
                self.scroll_rows = 0;
                if mode == ModelViewMode::Budget {
                    self.refresh_statusline_bridge_state();
                }
                (false, false)
            }
            ClickAction::OpenPricingTable => {
                self.active_tab = Tab::Models;
                self.prev_token_tab = Tab::Models;
                self.model_view = ModelViewMode::Pricing;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::OpenBudgetView => {
                self.active_tab = Tab::Models;
                self.prev_token_tab = Tab::Models;
                self.model_view = ModelViewMode::Budget;
                self.scroll_rows = 0;
                self.refresh_statusline_bridge_state();
                (false, false)
            }
            ClickAction::CopyStatuslineConfig => {
                let snippet = Self::format_statusline_config_snippet();
                if copy_text_to_clipboard(hwnd, &snippet) {
                    self.set_banner_status(
                        "已复制 /statusline 配置 JSON（粘入 ~/.gemini/antigravity-cli/settings.json）",
                        false,
                    );
                    self.set_pricing_status("已复制 Antigravity CLI /statusline 配置片段到剪贴板", false);
                }
                (false, false)
            }
            ClickAction::CopyStatuslineCommand => {
                let cmd = Self::format_statusline_tui_command();
                if copy_text_to_clipboard(hwnd, &cmd) {
                    self.set_banner_status(
                        "已复制 /statusline 快捷指令（在 agy 终端内直接粘贴回车即可接入）",
                        false,
                    );
                    self.set_pricing_status("已复制 /statusline 指令到剪贴板，在 agy 内粘贴回车即可", false);
                }
                (false, false)
            }
            ClickAction::SetStatuslineStyle(style) => {
                let mut next = self.statusline_cfg;
                next.style = style;
                if let Some(path) = default_statusline_config_path() {
                    match save_statusline_config(&path, &next) {
                        Ok(()) => {
                            self.statusline_cfg = next;
                            self.set_pricing_status(
                                format!("已切换 agy 底栏风格为「{}」（下次底栏刷新生效）", style.label_cn()),
                                false,
                            );
                        }
                        Err(err) => {
                            self.set_pricing_status(format!("保存底栏风格失败：{err}"), true);
                        }
                    }
                }
                (false, false)
            }
            ClickAction::ToggleStatuslineTps
            | ClickAction::ToggleStatuslineCacheHit
            | ClickAction::ToggleStatuslineToday => {
                let mut next = self.statusline_cfg;
                let (label, enabled) = match action {
                    ClickAction::ToggleStatuslineTps => {
                        next.show_tps = !next.show_tps;
                        ("速度 t/s", next.show_tps)
                    }
                    ClickAction::ToggleStatuslineCacheHit => {
                        next.show_cache_hit = !next.show_cache_hit;
                        ("缓存率", next.show_cache_hit)
                    }
                    ClickAction::ToggleStatuslineToday => {
                        next.show_today = !next.show_today;
                        ("日费用", next.show_today)
                    }
                    _ => unreachable!(),
                };
                if let Some(path) = default_statusline_config_path() {
                    match save_statusline_config(&path, &next) {
                        Ok(()) => {
                            self.statusline_cfg = next;
                            self.set_pricing_status(
                                format!(
                                    "已{}底栏「{}」（下次底栏刷新生效）",
                                    if enabled { "开启" } else { "关闭" },
                                    label
                                ),
                                false,
                            );
                        }
                        Err(err) => {
                            self.set_pricing_status(format!("保存底栏指标设置失败：{err}"), true);
                        }
                    }
                }
                (false, false)
            }
            ClickAction::ClearSearch => {
                self.search_query.clear();
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::PickPricingRow(_)
            | ClickAction::NewPricingEntry
            | ClickAction::SavePricingEntry
            | ClickAction::ResetPricingEntry
            | ClickAction::SaveBudgetEntry
            | ClickAction::ClearBudgetEntry
            | ClickAction::InstallStatuslineBridge
            | ClickAction::UninstallStatuslineBridge
            | ClickAction::ExportMenu
            | ClickAction::ApplyCustomDate
            | ClickAction::TogglePinSession(_)
            | ClickAction::ResumeSession(_)
            | ClickAction::CopyResumeCmd(_)
            | ClickAction::OpenWorkspace(_)
            | ClickAction::SessionMoreMenu(_) => (false, false),
            ClickAction::ShowBlockedReason(msg) => {
                self.set_banner_status(msg, true);
                (false, false)
            }
            ClickAction::TogglePinnedOnly => {
                self.pinned_only = !self.pinned_only;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::SelectModelSort(sort) => {
                self.model_sort = sort;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::SelectScope(s) => {
                self.scope = s;
                self.scroll_rows = 0;
                self.dirty_filter = true;
                (false, true)
            }
            ClickAction::SetCostMode(v) => {
                let changed = self.cost_mode != v;
                self.cost_mode = v;
                (false, changed)
            }
            ClickAction::ToggleCostMode => {
                self.cost_mode = !self.cost_mode;
                (false, true)
            }
            ClickAction::TogglePrivacyMode => {
                self.privacy_mode = !self.privacy_mode;
                if !self.privacy_mode {
                    *self.redactor.get_mut() = Redactor::default();
                    self.redactor_built.set(false);
                }
                (false, true)
            }
            ClickAction::ToggleGroupSubagents => {
                self.group_subagents = !self.group_subagents;
                self.scroll_rows = 0;
                (false, true)
            }
            ClickAction::ToggleFreshOnly => {
                self.fresh_only = !self.fresh_only;
                (false, true)
            }
            ClickAction::ToggleLightTheme => {
                *light_theme = !*light_theme;
                let th = theme_for(*light_theme);
                apply_win11_frame(hwnd, th.is_dark, th.caption_colorref);
                (false, true)
            }
            ClickAction::ToggleHuman => {
                *human = !*human;
                (false, true)
            }
            ClickAction::CopySummary => {
                let use_full = !self.tab_uses_scope();
                let active_agg = self.active_agg(snapshot);
                let active_sess = self.active_sessions(snapshot);
                let t = if use_full { self.all_total } else { active_agg.total };
                let sess_cnt = if use_full { self.all_sessions_count } else { active_sess.len() };
                let scope_lbl = if use_full {
                    "全量历史"
                } else {
                    match self.scope {
                        DateScope::Today => "今日",
                        DateScope::Days7 => "近7天",
                        DateScope::Days30 => "近30天",
                        DateScope::All => "全部",
                        DateScope::Custom => "自定义范围",
                    }
                };
                let brand_hdr = "Gauge ";
                let text = if self.active_tab == Tab::Models {
                    let (primary, secondary) = self.ordered_models(snapshot, self.model_sort);
                    let mut lines = vec![
                        format!("{brand_hdr}按模型用量与估算费用 ({})", scope_lbl),
                        "| 模型 | 调用 | 命中率 | 稳定命中(第2轮起) | 未命中 | 输出速度(tok/s) | 新增输入 | 缓存读取 | 缓存写入 | 输出 | 总 Token | 估算费用(USD) | 峰值Ctx |".to_string(),
                        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |".to_string(),
                    ];
                    let fmt_row = |name: &str, c: &TokenCounts, mcs: Option<&ModelCacheStats>, tag: &str| {
                        let mt = mcs
                            .and_then(ModelCacheStats::multi_turn_hit_rate)
                            .map(|r| format!("{r:.1}%"))
                            .unwrap_or_else(|| "-".into());
                        let miss = mcs
                            .filter(|m| m.miss_count > 0)
                            .map(|m| format!("{}次", m.miss_count))
                            .unwrap_or_else(|| "-".into());
                        let speed = mcs
                            .and_then(ModelCacheStats::output_tps)
                            .map(|v| format!("{v:.0}"))
                            .unwrap_or_else(|| "-".into());
                        format!(
                            "| {}{} | {} | {:.1}% | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                            name,
                            tag,
                            c.calls,
                            c.cache_hit_rate(),
                            mt,
                            miss,
                            speed,
                            fmt_compact(c.input_tokens),
                            fmt_compact(c.cache_read_tokens),
                            fmt_compact(c.cache_write_tokens),
                            fmt_compact(c.output_tokens),
                            fmt_compact(c.total_tokens()),
                            fmt_cost(&c.cost, c.calls, false),
                            fmt_compact(c.peak_context),
                        )
                    };
                    for &(name, ref c) in &primary {
                        lines.push(fmt_row(name, c, active_agg.by_model_cache.get(name), ""));
                    }
                    for &(name, ref c) in &secondary {
                        lines.push(fmt_row(name, c, active_agg.by_model_cache.get(name), " [次要]"));
                    }
                    lines.push(format!(
                        "\n总计: {} 次调用 · 总 Token {} · 估算费用 {} (缓存已省 {}) · 综合缓存命中 {:.1}% · 峰值Ctx {}",
                        t.calls,
                        fmt_commas(t.total_tokens()),
                        fmt_cost(&t.cost, t.calls, false),
                        fmt_usd_precise(t.cost.cache_saved_usd),
                        t.cache_hit_rate(),
                        fmt_commas(t.peak_context),
                    ));
                    lines.join("\n")
                } else {
                    format!(
                        "{brand_hdr}Token & API 费用统计 ({})\n- 会话: {} | 调用: {}\n- 估算 API 费用: {} (新输入 {} / 缓存读 {} / 输出 {} · 缓存已省 {})\n- 新增输入: {} | 缓存读取: {} (命中 {:.1}%) | 缓存写入: {}\n- 输出: {} | 总 Token: {} (非缓存增量: {})\n- 峰值Ctx: {}",
                        scope_lbl,
                        sess_cnt,
                        t.calls,
                        fmt_cost(&t.cost, t.calls, false),
                        fmt_usd_precise(t.cost.input_plus_write_usd()),
                        fmt_usd_precise(t.cost.cache_read_usd),
                        fmt_usd_precise(t.cost.output_usd),
                        fmt_usd_precise(t.cost.cache_saved_usd),
                        fmt_commas(t.input_tokens),
                        fmt_commas(t.cache_read_tokens),
                        t.cache_hit_rate(),
                        fmt_commas(t.cache_write_tokens),
                        fmt_commas(t.output_tokens),
                        fmt_commas(t.total_tokens()),
                        fmt_commas(t.non_cached_tokens()),
                        fmt_commas(t.peak_context),
                    )
                };
                if copy_text_to_clipboard(hwnd, &text) {
                    self.copied_until = Some(Instant::now() + std::time::Duration::from_millis(1600));
                }
                (false, false)
            }
            ClickAction::CopySessionDetail => {
                let text = self
                    .selected_session
                    .as_deref()
                    .and_then(|id| self.session_ref_for_detail(id, snapshot))
                    .map(|s| self.format_session_detail_clipboard(snapshot, s.as_ref()));
                if let Some(text) = text {
                    if copy_text_to_clipboard(hwnd, &text) {
                        self.session_copied_until =
                            Some(Instant::now() + std::time::Duration::from_millis(1600));
                    }
                }
                (false, false)
            }
            ClickAction::Refresh => (true, false),
            ClickAction::SelectSort(sort) => {
                self.sort = sort;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::SelectSession(cid) => {
                self.selected_session = Some(cid);
                (false, false)
            }
            ClickAction::InspectSession(cid) => {
                self.selected_session = Some(cid);
                self.session_filter = None;
                self.pinned_only = false;
                self.active_tab = Tab::Sessions;
                self.prev_token_tab = Tab::Sessions;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::FilterSessions(filter) => {
                let expanded_scope = !Self::scope_covers_filter(
                    self.scope,
                    self.custom_since,
                    self.custom_until,
                    &filter,
                    Local::now().date_naive(),
                );
                if expanded_scope {
                    let msg = match &filter {
                        SessionFilter::Week(_) => "已切换至「全部」以查看整周会话",
                        _ => "已切换至「全部」以查看所选日期的会话",
                    };
                    self.scope = DateScope::All;
                    self.dirty_filter = true;
                    self.selected_session = None;
                    self.set_banner_status(msg, false);
                }
                self.session_filter = Some(filter);
                self.pinned_only = false;
                self.active_tab = Tab::Sessions;
                self.prev_token_tab = Tab::Sessions;
                self.scroll_rows = 0;
                if !expanded_scope {
                    let replacement = self.with_display_sessions_for_tab(snapshot, |matches| {
                        let keep = self
                            .selected_session
                            .as_deref()
                            .map(|id| matches.iter().any(|r| self.row_session(r, snapshot).conversation_id == id))
                            .unwrap_or(false);
                        if keep {
                            None
                        } else {
                            Some(matches.first().map(|r| self.row_session(r, snapshot).conversation_id.clone()))
                        }
                    });
                    if let Some(new_sel) = replacement {
                        self.selected_session = new_sel;
                    }
                }
                (false, false)
            }
            ClickAction::ClearSessionFilter => {
                if self.active_tab == Tab::Calls {
                    self.call_session_filter = None;
                } else if self.session_filter.is_some() {
                    self.session_filter = None;
                } else {
                    self.pinned_only = false;
                }
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::SelectCallSort(sort) => {
                self.call_sort = sort;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::SelectCall(cid, step) => {
                self.selected_call = Some((cid, step));
                (false, false)
            }
            ClickAction::ShowSessionCalls(cid) => {
                self.call_session_filter = Some(cid);
                self.selected_call = None;
                self.active_tab = Tab::Calls;
                self.prev_token_tab = Tab::Calls;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::ClearCallSessionFilter => {
                self.call_session_filter = None;
                self.scroll_rows = 0;
                (false, false)
            }
            ClickAction::CopyCallDetail => {
                let text = self.with_call_rows(snapshot, |rows, _, _, _| {
                    self.selected_call_index(rows, snapshot).map(|i| {
                        let r = rows[i];
                        let s = self.call_session(&r, snapshot);
                        self.format_call_detail_clipboard(
                            snapshot,
                            s,
                            &s.turns[r.turn_idx()],
                            r.gap_secs(),
                        )
                    })
                });
                if let Some(text) = text {
                    if copy_text_to_clipboard(hwnd, &text) {
                        self.call_copied_until = Some(Instant::now() + std::time::Duration::from_millis(1600));
                    }
                }
                (false, false)
            }
        };
        self.maybe_release_calls_cache();
        out
    }
}
