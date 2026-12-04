//! Reusable editorial chrome and widget renderers (header, hero strip, virtual table, scrollbar).

use chrono::{DateTime, Local};
use std::fmt::Write as _;
use std::time::Instant;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;

use crate::d2d::{
    draw_brand_dial_icon, draw_line, draw_ring_gauge, draw_text, fill_circle, fill_rect,
    fill_round_rect, hit_rect, rect_f, stroke_circle, stroke_round_rect, with_alpha, D2DFactories,
    DashFonts, Theme,
};
use crate::pricing::{fmt_cost, fmt_usd_compact};
use crate::stats::{fmt_compact, fmt_num, DateScope, ScanSnapshot, SessionInfo, TokenCounts};
use crate::telemetry::SystemTelemetry;

use super::format::{fmt_num_buf, FmtBuf};
use super::types::{ClickAction, HeroBlock4Layout, HitBox, ScrollbarGeom, Tab};
use super::DashboardView;


pub(in crate::dashboard) fn draw_session_status_dot(
    rt: &ID2D1RenderTarget,
    theme: &Theme,
    cx: f32,
    cy: f32,
    s: &SessionInfo,
    last_time: Option<DateTime<Local>>,
    now: DateTime<Local>,
) {
    if s.is_running_hint && !s.is_archived {
        fill_circle(rt, cx, cy, 4.6, with_alpha(theme.accent, 0.24));
        fill_circle(rt, cx, cy, 2.5, theme.accent);
    } else if s.is_archived {
        stroke_circle(rt, cx, cy, 2.1, theme.muted, 0.9);
    } else if let Some(lt) = last_time {
        let age = now.signed_duration_since(lt).num_seconds();
        if age < 3600 {
            fill_circle(rt, cx, cy, 2.2, theme.sage);
        }
    }
}

pub(in crate::dashboard) fn hit_rate_color(theme: &Theme, rate: f64) -> D2D1_COLOR_F {
    if rate >= 85.0 {
        theme.sage
    } else if rate >= 60.0 {
        theme.warn
    } else {
        theme.danger
    }
}

pub(in crate::dashboard) fn cache_hit_color(theme: &Theme, c: &TokenCounts) -> D2D1_COLOR_F {
    if c.calls <= 1 && c.cache_read_tokens == 0 {
        theme.muted
    } else {
        hit_rate_color(theme, c.cache_hit_rate())
    }
}

/// Unified 3-chunk Gestalt metric columns for Overview Recent Sessions and Sessions List:
///   [轮数]  —10px—  [总Token | 新输入 | 输出]  —10px—  [命中率 | 费用]
pub(in crate::dashboard) const SESSION_METRIC_LABELS: [&str; 6] = ["轮数", "总Token", "新输入", "输出", "命中率", "费用"];

pub(in crate::dashboard) fn session_metric_columns(rx: f32) -> ([f32; 6], [f32; 6], f32) {
    let widths = [38.0_f32, 64.0, 56.0, 52.0, 50.0, 62.0];
    // Gap after each column (index 0 -> 10px before token trio; index 3 -> 10px before hit/cost)
    let gaps = [10.0_f32, 4.0, 4.0, 10.0, 4.0, 0.0];
    let mut xs = [0.0_f32; 6];
    let mut cx = rx;
    for i in (0..6).rev() {
        cx -= widths[i];
        xs[i] = cx;
        if i > 0 {
            cx -= gaps[i - 1];
        }
    }
    let total_w = rx - xs[0] + 6.0;
    (xs, widths, total_w)
}

#[allow(clippy::too_many_arguments)]
pub(in crate::dashboard) fn draw_session_metric_cells(
    rt: &ID2D1RenderTarget,
    fonts: &DashFonts,
    theme: &Theme,
    xs: &[f32; 6],
    ws: &[f32; 6],
    ry: f32,
    cell_h: f32,
    counts: &TokenCounts,
    hit_str: &str,
    hit_col: D2D1_COLOR_F,
    cost_str: &str,
    cost_mode: bool,
    human: bool,
) {
    let r = |i: usize| rect_f(xs[i], ry, ws[i], cell_h);
    // All 6 metric cells formatted on stack via FmtBuf (0 heap allocs per row)
    let mut fbuf = FmtBuf::new();
    let _ = write!(fbuf, "{}轮", counts.calls);
    draw_text(rt, fbuf.as_str(), &fonts.mono_small_right, r(0), theme.muted);
    // Tier 1 (Tok mode) / Tier 3 ($ mode): 总Token
    fbuf.clear();
    fmt_num_buf(&mut fbuf, counts.total_tokens(), human);
    draw_text(
        rt,
        fbuf.as_str(),
        if cost_mode { &fonts.mono_small_right } else { &fonts.mono_med_right },
        r(1),
        if cost_mode { theme.sub } else { theme.text },
    );
    // Tier 2: fresh input & output (crisp ink in Tok mode, subdued in $ mode)
    let driver_col = if cost_mode { theme.sub } else { theme.text };
    fbuf.clear();
    fmt_num_buf(&mut fbuf, counts.input_tokens + counts.cache_write_tokens, human);
    draw_text(rt, fbuf.as_str(), &fonts.mono_small_right, r(2), driver_col);
    fbuf.clear();
    fmt_num_buf(&mut fbuf, counts.output_tokens, human);
    draw_text(rt, fbuf.as_str(), &fonts.mono_small_right, r(3), driver_col);
    // Tier 2: semantic cache hit rate
    draw_text(rt, hit_str, &fonts.mono_small_right, r(4), hit_col);
    // Tier 1 ($ mode) / Tier 2 accent (Tok mode): cost
    draw_text(
        rt,
        cost_str,
        if cost_mode { &fonts.mono_med_right } else { &fonts.mono_small_right },
        r(5),
        if cost_mode { theme.text } else { theme.output },
    );
}

pub(in crate::dashboard) fn compute_vertical_scrollbar(
    card_right: f32,
    track_top: f32,
    track_bottom: f32,
    vis_rows: usize,
    total_rows: usize,
    scroll_rows: usize,
    max_scroll: usize,
) -> Option<ScrollbarGeom> {
    if max_scroll == 0 || total_rows == 0 {
        return None;
    }
    let track_h = (track_bottom - track_top).max(20.0);
    let thumb_h = ((vis_rows as f32 / total_rows as f32) * track_h).clamp(24.0, track_h);
    let ratio = (scroll_rows.min(max_scroll) as f32) / (max_scroll as f32);
    let thumb_y = track_top + ratio * (track_h - thumb_h);
    // Generous 14 DIP hit target along the right card edge so grabbing a slim editorial thumb
    // feels effortless without overlapping rightmost metric values.
    let hit_rect = rect_f(card_right - 14.0, track_top - 4.0, 14.0, track_h + 8.0);
    Some(ScrollbarGeom {
        hit_rect,
        track_top,
        track_h,
        thumb_y,
        thumb_h,
        max_scroll,
    })
}

#[allow(clippy::too_many_arguments)]
pub(in crate::dashboard) fn draw_vertical_scrollbar(
    rt: &ID2D1RenderTarget,
    theme: &Theme,
    card_right: f32,
    track_top: f32,
    track_bottom: f32,
    vis_rows: usize,
    total_rows: usize,
    scroll_rows: usize,
    max_scroll: usize,
    mouse_dip: Option<(f32, f32)>,
    dragging: bool,
) -> Option<ScrollbarGeom> {
    let sb = compute_vertical_scrollbar(
        card_right,
        track_top,
        track_bottom,
        vis_rows,
        total_rows,
        scroll_rows,
        max_scroll,
    )?;
    let hovered = dragging || mouse_dip.is_some_and(|(mx, my)| hit_rect(&sb.hit_rect, mx, my));
    if hovered {
        fill_round_rect(
            rt,
            rect_f(card_right - 8.5, sb.track_top, 5.0, sb.track_h),
            2.5,
            with_alpha(theme.border, if theme.is_dark { 0.48 } else { 0.58 }),
        );
        let thumb_col = if dragging { theme.accent } else { theme.sub };
        fill_round_rect(
            rt,
            rect_f(card_right - 8.5, sb.thumb_y, 5.0, sb.thumb_h),
            2.5,
            thumb_col,
        );
    } else {
        fill_round_rect(
            rt,
            rect_f(card_right - 7.0, sb.thumb_y, 3.0, sb.thumb_h),
            1.5,
            theme.muted,
        );
    }
    Some(sb)
}

impl DashboardView {

    pub(in crate::dashboard) fn draw_custom_date_bar(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        w: f32,
    ) {
        let y = 52.0;
        let h = 28.0;
        let bar = rect_f(20.0, y, (w - 40.0).max(200.0), h);
        fill_round_rect(rt, bar, 7.0, theme.surface);
        stroke_round_rect(rt, bar, 7.0, theme.border, 1.0);

        draw_text(rt, "自定义区间", &fonts.ui_small, rect_f(bar.left + 12.0, y, 66.0, h), theme.sub);
        let input_bg = if theme.is_dark {
            crate::d2d::rgb(20, 20, 22)
        } else {
            crate::d2d::rgb(246, 244, 241)
        };
        let box_w = 96.0;
        let box_h = 20.0;
        let box_y = y + 4.0;
        let x1 = bar.left + 84.0;
        let r1 = rect_f(x1, box_y, box_w, box_h);
        fill_round_rect(rt, r1, 5.0, input_bg);
        stroke_round_rect(
            rt,
            r1,
            5.0,
            if self.custom_date_focused == Some(0) { theme.accent } else { theme.border },
            1.0,
        );
        draw_text(rt, "至", &fonts.ui_small_center, rect_f(x1 + box_w + 4.0, y, 18.0, h), theme.muted);
        let x2 = x1 + box_w + 26.0;
        let r2 = rect_f(x2, box_y, box_w, box_h);
        fill_round_rect(rt, r2, 5.0, input_bg);
        stroke_round_rect(
            rt,
            r2,
            5.0,
            if self.custom_date_focused == Some(1) { theme.accent } else { theme.border },
            1.0,
        );
        self.custom_date_rects = Some([
            rect_f(r1.left + 6.0, r1.top + 2.0, box_w - 12.0, box_h - 4.0),
            rect_f(r2.left + 6.0, r2.top + 2.0, box_w - 12.0, box_h - 4.0),
        ]);

        let apply_r = rect_f(x2 + box_w + 10.0, box_y, 44.0, box_h);
        self.draw_ghost_btn(rt, fonts, theme, apply_r, "应用", true, ClickAction::ApplyCustomDate);

        draw_text(
            rt,
            "格式 YYYY-MM-DD（留空不限 · 按 Enter 生效）",
            &fonts.ui_micro,
            rect_f(apply_r.right + 12.0, y, (bar.right - apply_r.right - 22.0).max(80.0), h),
            theme.muted,
        );
    }

    // ---------- Minimalist Editorial Header (4-Tab Flat Underline Nav) ----------

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_header(
        &mut self,
        factories: &D2DFactories,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        w: f32,
        human: bool,
        light_theme: bool,
        alert_level: u8,
    ) {
        let h = 46.0;
        draw_line(rt, 0.0, h, w, h, theme.border, 1.0);

        // 14 DIP Concept C Braun Paper Dial brand micro-icon
        draw_brand_dial_icon(factories, rt, 20.0, h * 0.5, theme.is_dark, alert_level);
        draw_text(rt, "GAUGE", &fonts.ui_brand, rect_f(31.0, 0.0, 56.0, h), theme.text);
        draw_text(
            rt,
            if self.cost_mode { "/ $" } else { "/ 额" },
            &fonts.ui_small,
            rect_f(87.0, 1.0, 27.0, h),
            theme.muted,
        );

        // Flattened 6 direct token tabs (System monitor lives on Hero CPU/RAM rings)
        let tabs = [
            (Tab::Overview, "概览", 36.0),
            (Tab::Daily, "按天", 36.0),
            (Tab::Weekly, "按周", 36.0),
            (Tab::Models, "模型", 36.0),
            (Tab::Sessions, "会话", 36.0),
            (Tab::Calls, "调用", 36.0),
        ];
        let mut tx = 118.0;
        for (tab, lbl, tw) in tabs {
            let r = rect_f(tx, 0.0, tw, h);
            let act = self.active_tab == tab;
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r, mx, my)).unwrap_or(false);
            draw_text(
                rt,
                lbl,
                &fonts.ui_tab,
                r,
                if act { theme.text } else if hov { theme.sub } else { theme.muted },
            );
            if act {
                fill_round_rect(rt, rect_f(tx + 5.0, h - 2.5, tw - 10.0, 2.5), 1.25, theme.accent);
            }
            self.hit_boxes.push(HitBox { rect: r, action: ClickAction::SelectTab(tab) });
            tx += tw + 3.0;
        }

        // Right minimalist utility actions
        let mut rx = w - 20.0;
        let btn_y = 10.0;
        let btn_h = 26.0;

        let r_ref = rect_f(rx - 34.0, btn_y, 34.0, btn_h);
        self.draw_ghost_btn(rt, fonts, theme, r_ref, "刷新", false, ClickAction::Refresh);
        rx -= 37.0;

        let r_exp = rect_f(rx - 36.0, btn_y, 36.0, btn_h);
        self.export_btn_rect = Some(r_exp);
        self.draw_ghost_btn(rt, fonts, theme, r_exp, "导出", false, ClickAction::ExportMenu);
        rx -= 39.0;

        let copied = self.copied_until.map(|t| Instant::now() < t).unwrap_or(false);
        let r_copy = rect_f(rx - 40.0, btn_y, 40.0, btn_h);
        self.draw_ghost_btn(
            rt,
            fonts,
            theme,
            r_copy,
            if copied { "已复" } else { "复制" },
            copied,
            ClickAction::CopySummary,
        );
        rx -= 43.0;

        let r_km = rect_f(rx - 34.0, btn_y, 34.0, btn_h);
        self.draw_ghost_btn(rt, fonts, theme, r_km, if human { "K/M" } else { "精确" }, false, ClickAction::ToggleHuman);
        rx -= 37.0;

        let r_th = rect_f(rx - 34.0, btn_y, 34.0, btn_h);
        self.draw_ghost_btn(
            rt,
            fonts,
            theme,
            r_th,
            if light_theme { "暗色" } else { "浅色" },
            false,
            ClickAction::ToggleLightTheme,
        );
        rx -= 37.0;

        // One-click Privacy / Redaction toggle (persisted in Registry, hotkey: P)
        let priv_w = if self.privacy_mode { 44.0 } else { 36.0 };
        let r_priv = rect_f(rx - priv_w, btn_y, priv_w, btn_h);
        self.draw_ghost_btn(
            rt,
            fonts,
            theme,
            r_priv,
            if self.privacy_mode { "已脱敏" } else { "脱敏" },
            self.privacy_mode,
            ClickAction::TogglePrivacyMode,
        );
        if self.privacy_mode {
            stroke_round_rect(rt, r_priv, 6.0, with_alpha(theme.accent, 0.72), 0.9);
        }
        rx -= priv_w + 4.0;

        // Tactile Tok | $ display mode switch (persisted in Registry, hotkey: D)
        let sw_w = 60.0;
        let r_mode = rect_f(rx - sw_w, btn_y + 1.0, sw_w, btn_h - 2.0);
        let mode_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r_mode, mx, my)).unwrap_or(false);
        fill_round_rect(rt, r_mode, 6.0, theme.surface_subtle);
        stroke_round_rect(
            rt,
            r_mode,
            6.0,
            if mode_hov { theme.accent } else { theme.border },
            0.8,
        );
        let r_tok = rect_f(r_mode.left + 2.0, r_mode.top + 2.0, 30.0, r_mode.bottom - r_mode.top - 4.0);
        let r_usd = rect_f(r_mode.left + 33.0, r_mode.top + 2.0, 25.0, r_mode.bottom - r_mode.top - 4.0);
        if !self.cost_mode {
            fill_round_rect(rt, r_tok, 4.5, theme.hover);
        } else {
            fill_round_rect(rt, r_usd, 4.5, theme.accent_soft);
        }
        draw_text(rt, "Tok", &fonts.ui_small_center, r_tok, if !self.cost_mode { theme.text } else { theme.muted });
        draw_text(rt, "$", &fonts.ui_small_center, r_usd, if self.cost_mode { theme.accent } else { theme.muted });
        self.hit_boxes.push(HitBox {
            rect: r_tok,
            action: ClickAction::SetCostMode(false),
        });
        self.hit_boxes.push(HitBox {
            rect: r_usd,
            action: ClickAction::SetCostMode(true),
        });
        rx -= sw_w + 6.0;

        draw_line(rt, rx, 14.0, rx, h - 14.0, theme.border, 1.0);
        rx -= 6.0;

        // Scope filter (borderless editorial text toggles; persisted in Registry).
        // Hidden on full-history time-series tabs (`按天` / `按周`) to prevent truncated periods.
        if self.tab_uses_scope() {
            let scopes = [
                (DateScope::Custom, "自定义", 42.0),
                (DateScope::All, "全部", 32.0),
                (DateScope::Days30, "30天", 34.0),
                (DateScope::Days7, "7天", 28.0),
                (DateScope::Today, "今日", 32.0),
            ];
            for (sc, lbl, sw) in scopes {
                let r = rect_f(rx - sw, btn_y, sw, btn_h);
                if r.left > tx + 4.0 {
                    let act = self.scope == sc;
                    let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r, mx, my)).unwrap_or(false);
                    if act {
                        fill_round_rect(rt, r, 6.0, theme.hover);
                    } else if hov {
                        fill_round_rect(rt, r, 6.0, with_alpha(theme.text, 0.04));
                    }
                    draw_text(
                        rt,
                        lbl,
                        &fonts.ui_small_center,
                        r,
                        if act { theme.text } else if hov { theme.sub } else { theme.muted },
                    );
                    self.hit_boxes.push(HitBox { rect: r, action: ClickAction::SelectScope(sc) });
                }
                rx -= sw + 2.0;
            }
        } else {
            let badge_w = 62.0;
            let r = rect_f(rx - badge_w, btn_y + 1.0, badge_w, btn_h - 2.0);
            if r.left > tx + 4.0 {
                fill_round_rect(rt, r, 6.0, theme.surface_subtle);
                stroke_round_rect(rt, r, 6.0, theme.border, 0.8);
                draw_text(rt, "全量历史", &fonts.ui_small_center, r, theme.muted);
            }
        }
    }

    pub(in crate::dashboard) fn draw_ghost_btn(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        r: D2D_RECT_F,
        label: &str,
        accent: bool,
        action: ClickAction,
    ) {
        let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r, mx, my)).unwrap_or(false);
        if accent {
            fill_round_rect(rt, r, 6.0, theme.accent_soft);
        } else if hov {
            fill_round_rect(rt, r, 6.0, theme.hover);
        }
        draw_text(
            rt,
            label,
            &fonts.ui_small_center,
            r,
            if accent { theme.accent } else if hov { theme.text } else { theme.sub },
        );
        self.hit_boxes.push(HitBox { rect: r, action });
    }

    // ---------- Typographic Hero Strip (Clickable CPU/RAM Ring Block) ----------

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_hero_block4(
        factories: &D2DFactories,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        layout: HeroBlock4Layout,
        telemetry: &SystemTelemetry,
        sys_act: bool,
        sys_hov: bool,
    ) {
        let HeroBlock4Layout { band, x3, y, h, b4 } = layout;
        if sys_act {
            fill_round_rect(rt, b4, 7.0, with_alpha(theme.accent, 0.08));
            fill_round_rect(
                rt,
                rect_f(b4.left + 14.0, band.bottom - 2.5, (b4.right - b4.left - 28.0).max(20.0), 2.5),
                1.25,
                theme.accent,
            );
        } else if sys_hov {
            fill_round_rect(rt, b4, 7.0, theme.hover);
        }

        let tel = telemetry.latest;
        let g_cy = y + h * 0.5;
        let c_cx = x3 + 32.0;
        let mut fbuf = FmtBuf::new();
        draw_ring_gauge(factories, rt, c_cx, g_cy, 17.0, 3.0, tel.cpu_pct, theme.grid, theme.accent);
        let _ = write!(fbuf, "{:.0}%", tel.cpu_pct);
        draw_text(rt, fbuf.as_str(), &fonts.mono_small_center, rect_f(c_cx - 18.0, g_cy - 8.0, 36.0, 16.0), theme.text);

        let r_cx = x3 + 80.0;
        draw_ring_gauge(factories, rt, r_cx, g_cy, 17.0, 3.0, tel.mem_pct, theme.grid, theme.ram);
        fbuf.clear();
        let _ = write!(fbuf, "{:.0}%", tel.mem_pct);
        draw_text(rt, fbuf.as_str(), &fonts.mono_small_center, rect_f(r_cx - 18.0, g_cy - 8.0, 36.0, 16.0), theme.text);

        let tx_l = x3 + 106.0;
        let tx_w = (band.right - tx_l - 10.0).max(60.0);
        draw_text(
            rt,
            if sys_act { "系统监控  ‹ 返回" } else { "CPU / 内存  ›" },
            &fonts.ui_micro,
            rect_f(tx_l, y + 14.0, tx_w, 14.0),
            if sys_act { theme.accent } else if sys_hov { theme.text } else { theme.muted },
        );
        fbuf.clear();
        if tx_w >= 104.0 {
            let _ = write!(fbuf, "{:.1}/{:.1} GB", tel.mem_used_gb, tel.mem_total_gb);
        } else {
            let _ = write!(fbuf, "{:.1}/{:.0}G", tel.mem_used_gb, tel.mem_total_gb);
        }
        draw_text(
            rt,
            fbuf.as_str(),
            &fonts.mono_med,
            rect_f(tx_l, y + 31.0, tx_w, 18.0),
            theme.text,
        );
        fbuf.clear();
        let _ = write!(fbuf, "{} 核实时", tel.cpu_cores);
        draw_text(rt, fbuf.as_str(), &fonts.ui_micro, rect_f(tx_l, y + 50.0, tx_w, 14.0), theme.sub);
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_hero_strip(
        &mut self,
        factories: &D2DFactories,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        w: f32,
        y: f32,
        snapshot: &ScanSnapshot,
        telemetry: &SystemTelemetry,
        human: bool,
    ) {
        let h = 76.0;
        let band = rect_f(20.0, y, (w - 40.0).max(200.0), h);
        fill_round_rect(rt, band, 10.0, theme.surface);
        stroke_round_rect(rt, band, 10.0, theme.border, 1.0);

        let bw = band.right - band.left;
        let c1 = bw * 0.30;
        let c2 = bw * 0.24;
        let c3 = bw * 0.20;
        let x0 = band.left;
        let x1 = x0 + c1;
        let x2 = x1 + c2;
        let x3 = x2 + c3;

        for dx in [x1, x2, x3] {
            draw_line(rt, dx, y + 14.0, dx, y + h - 14.0, theme.border, 1.0);
        }

        let use_full = !self.tab_uses_scope();
        let (t, days_cnt, root_sess, sub_sess, total_sess) = if use_full {
            (
                snapshot.agg.total,
                snapshot.agg.by_day.len(),
                self.all_root_sessions,
                self.all_sub_sessions,
                snapshot.sessions.len(),
            )
        } else {
            let active_agg = self.active_agg(Some(snapshot));
            let (r, s) = self.session_split_counts(Some(snapshot));
            (
                active_agg.total,
                active_agg.by_day.len(),
                r,
                s,
                self.active_sessions(Some(snapshot)).len(),
            )
        };

        // Block 1: Hero Total (Token or USD) + subtle ratio ribbon
        let bar_l = x0 + 18.0;
        let bar_w = c1 - 36.0;
        let bar_y = y + h - 6.0;
        fill_round_rect(rt, rect_f(bar_l, bar_y, bar_w, 2.5), 1.25, theme.grid);

        if self.cost_mode {
            let hdr_lbl = if t.cost.has_unpriced() {
                "估算费用 (USD · 含未定价)"
            } else {
                "估算 API 费用 (USD)"
            };
            draw_text(rt, hdr_lbl, &fonts.ui_micro, rect_f(x0 + 18.0, y + 9.0, (c1 - 102.0).max(80.0), 14.0), theme.muted);
            let pr_r = rect_f(x0 + c1 - 76.0, y + 6.0, 60.0, 18.0);
            self.draw_ghost_btn(rt, fonts, theme, pr_r, "单价表 ›", false, ClickAction::OpenPricingTable);
            draw_text(
                rt,
                &fmt_cost(&t.cost, t.calls, human),
                &fonts.mono_hero,
                rect_f(x0 + 18.0, y + 23.0, c1 - 28.0, 30.0),
                theme.text,
            );
            let sub1 = format!(
                "缓存已省 {}  ·  {} tok",
                fmt_usd_compact(t.cost.cache_saved_usd),
                fmt_compact(t.total_tokens()),
            );
            draw_text(rt, &sub1, &fonts.ui_micro, rect_f(x0 + 18.0, y + 53.0, c1 - 28.0, 14.0), theme.sage);

            let tot_usd = t.cost.total_usd();
            if tot_usd > 0.0 {
                let mut bx = bar_l;
                for (v, col) in [
                    (t.cost.cache_read_usd, theme.cache),
                    (t.cost.input_plus_write_usd(), theme.accent),
                    (t.cost.output_usd, theme.output),
                ] {
                    if v <= 0.0 {
                        continue;
                    }
                    let sw = ((v / tot_usd) as f32 * bar_w).max(2.0);
                    fill_rect(rt, rect_f(bx, bar_y, sw.min(bar_l + bar_w - bx), 2.5), col);
                    bx += sw;
                }
            }
        } else {
            draw_text(rt, "总 Token 消耗", &fonts.ui_micro, rect_f(x0 + 18.0, y + 9.0, c1 - 110.0, 14.0), theme.muted);
            if t.calls > 0 {
                let cost_r = rect_f(x0 + c1 - 108.0, y + 6.0, 92.0, 18.0);
                let cost_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&cost_r, mx, my)).unwrap_or(false);
                if cost_hov {
                    fill_round_rect(rt, cost_r, 5.0, theme.hover);
                }
                draw_text(
                    rt,
                    &format!("≈ {} ›", fmt_cost(&t.cost, t.calls, true)),
                    &fonts.mono_small_right,
                    rect_f(cost_r.left, cost_r.top + 1.0, cost_r.right - cost_r.left - 4.0, 16.0),
                    if cost_hov { theme.accent } else { theme.output },
                );
                self.hit_boxes.push(HitBox {
                    rect: cost_r,
                    action: ClickAction::OpenPricingTable,
                });
            }
            draw_text(rt, &fmt_num(t.total_tokens(), human), &fonts.mono_hero, rect_f(x0 + 18.0, y + 23.0, c1 - 28.0, 30.0), theme.text);
            let sub1 = format!("非缓存增量 {}  ·  缓存命中 {:.1}%", fmt_compact(t.non_cached_tokens()), t.cache_hit_rate());
            draw_text(rt, &sub1, &fonts.ui_micro, rect_f(x0 + 18.0, y + 53.0, c1 - 28.0, 14.0), theme.sub);

            if t.total_tokens() > 0 {
                let tot = t.total_tokens() as f32;
                let mut bx = bar_l;
                for (v, col) in [
                    (t.cache_read_tokens, theme.cache),
                    (t.input_tokens + t.cache_write_tokens, theme.accent),
                    (t.output_tokens, theme.output),
                ] {
                    if v == 0 {
                        continue;
                    }
                    let sw = ((v as f32 / tot) * bar_w).max(2.0);
                    fill_rect(rt, rect_f(bx, bar_y, sw.min(bar_l + bar_w - bx), 2.5), col);
                    bx += sw;
                }
            }
        }

        // Block 2: Fresh Input & Output (Tokens or USD)
        if self.cost_mode {
            draw_text(rt, "新输入 / 输出 费用", &fonts.ui_micro, rect_f(x1 + 18.0, y + 9.0, c2 - 28.0, 14.0), theme.muted);
            let io_str = format!(
                "{}  /  {}",
                fmt_usd_compact(t.cost.input_plus_write_usd()),
                fmt_usd_compact(t.cost.output_usd)
            );
            draw_text(rt, &io_str, &fonts.mono_kpi, rect_f(x1 + 18.0, y + 26.0, c2 - 28.0, 24.0), theme.text);
            let sub2 = format!(
                "缓存读 {}  ·  非缓存 {}",
                fmt_usd_compact(t.cost.cache_read_usd),
                fmt_usd_compact(t.cost.non_cached_usd())
            );
            draw_text(rt, &sub2, &fonts.ui_micro, rect_f(x1 + 18.0, y + 53.0, c2 - 28.0, 14.0), theme.sub);
        } else {
            draw_text(rt, "新输入 / 输出", &fonts.ui_micro, rect_f(x1 + 18.0, y + 9.0, c2 - 28.0, 14.0), theme.muted);
            let io_str = format!(
                "{}  /  {}",
                fmt_compact(t.input_tokens + t.cache_write_tokens),
                fmt_compact(t.output_tokens)
            );
            draw_text(rt, &io_str, &fonts.mono_kpi, rect_f(x1 + 18.0, y + 26.0, c2 - 28.0, 24.0), theme.text);
            let sub2 = format!(
                "缓存读 {}  ·  缓存已省 {}",
                fmt_compact(t.cache_read_tokens),
                fmt_usd_compact(t.cost.cache_saved_usd)
            );
            draw_text(rt, &sub2, &fonts.ui_micro, rect_f(x1 + 18.0, y + 53.0, c2 - 28.0, 14.0), theme.sub);
        }

        // Block 3: Sessions & Calls
        let sess_lbl = if sub_sess > 0 {
            format!("活跃规模 (含{}子会话)", sub_sess)
        } else {
            "活跃规模".to_string()
        };
        draw_text(rt, &sess_lbl, &fonts.ui_micro, rect_f(x2 + 16.0, y + 9.0, c3 - 22.0, 14.0), theme.muted);
        let disp_sess = if self.group_subagents && root_sess > 0 { root_sess } else { total_sess };
        let act_str = if c3 >= 195.0 {
            format!("{} 会话 · {} 次", disp_sess, t.calls)
        } else {
            format!("{}会话·{}次", disp_sess, t.calls)
        };
        draw_text(rt, &act_str, &fonts.mono_kpi, rect_f(x2 + 16.0, y + 26.0, c3 - 22.0, 24.0), theme.text);
        let sub3 = if self.cost_mode {
            let avg_call = if t.calls > 0 { t.cost.total_usd() / t.calls as f64 } else { 0.0 };
            let avg_sess = if disp_sess > 0 {
                t.cost.total_usd() / disp_sess as f64
            } else {
                0.0
            };
            format!("均单次 {}  ·  均会话 {}", fmt_usd_compact(avg_call), fmt_usd_compact(avg_sess))
        } else {
            let avg = if t.calls > 0 { t.total_tokens() / t.calls } else { 0 };
            format!("均单次 {}  ·  {} 天", fmt_compact(avg), days_cnt)
        };
        draw_text(rt, &sub3, &fonts.ui_micro, rect_f(x2 + 16.0, y + 53.0, c3 - 22.0, 14.0), theme.sub);

        // Block 4: Clickable Radial Ring Gauges for CPU & RAM (toggles System Monitor view!)
        let b4 = rect_f(x3 + 4.0, y + 4.0, (band.right - x3 - 8.0).max(80.0), h - 8.0);
        let layout = HeroBlock4Layout { band, x3, y, h, b4 };
        self.hero_block4_layout = Some(layout);
        let sys_act = self.active_tab == Tab::System;
        let sys_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&b4, mx, my)).unwrap_or(false);
        self.hit_boxes.push(HitBox {
            rect: b4,
            action: ClickAction::ToggleSystemView,
        });
        Self::draw_hero_block4(factories, rt, fonts, theme, layout, telemetry, sys_act, sys_hov);
    }



    pub(in crate::dashboard) fn draw_chart_legend_and_toggle(&mut self, rt: &ID2D1RenderTarget, fonts: &DashFonts, theme: &Theme, card: D2D_RECT_F) {
        let _ = self.draw_chart_legend_and_toggle_at(rt, fonts, theme, card, card.top + 9.0);
    }

    /// Draws the stacked-bar color legend + `总计 | 仅增量` switch at a caller-specified `y_top`
    /// and returns the left-most X coordinate occupied so caller text never collides on narrow windows.
    pub(in crate::dashboard) fn draw_chart_legend_and_toggle_at(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        card: D2D_RECT_F,
        y_top: f32,
    ) -> f32 {
        let tw = 112.0;
        let tr = rect_f(card.right - tw - 14.0, y_top, tw, 22.0);
        fill_round_rect(rt, tr, 6.0, theme.surface_subtle);
        let r_tot = rect_f(tr.left + 2.0, tr.top + 2.0, 52.0, 18.0);
        let r_inc = rect_f(tr.left + 56.0, tr.top + 2.0, 54.0, 18.0);
        if !self.fresh_only {
            fill_round_rect(rt, r_tot, 4.5, theme.hover);
        } else {
            fill_round_rect(rt, r_inc, 4.5, theme.accent_soft);
        }
        draw_text(
            rt,
            if self.cost_mode { "总费用" } else { "总计" },
            &fonts.ui_small_center,
            r_tot,
            if !self.fresh_only { theme.text } else { theme.muted },
        );
        draw_text(
            rt,
            if self.cost_mode { "非缓存" } else { "仅增量" },
            &fonts.ui_small_center,
            r_inc,
            if self.fresh_only { theme.accent } else { theme.muted },
        );
        self.hit_boxes.push(HitBox { rect: tr, action: ClickAction::ToggleFreshOnly });

        let mut lx = tr.left - 168.0;
        let ly = y_top + 11.0;
        let mut left_edge = tr.left;
        if lx > card.left + 152.0 {
            left_edge = lx - 6.0;
            if !self.fresh_only {
                fill_circle(rt, lx, ly, 3.0, theme.cache);
                draw_text(rt, "缓存", &fonts.ui_micro, rect_f(lx + 6.0, ly - 7.0, 34.0, 14.0), theme.muted);
                lx += 48.0;
            } else {
                lx += 48.0;
            }
            fill_circle(rt, lx, ly, 3.0, theme.accent);
            draw_text(rt, "新入", &fonts.ui_micro, rect_f(lx + 6.0, ly - 7.0, 34.0, 14.0), theme.muted);
            lx += 48.0;
            fill_circle(rt, lx, ly, 3.0, theme.output);
            draw_text(rt, "输出", &fonts.ui_micro, rect_f(lx + 6.0, ly - 7.0, 34.0, 14.0), theme.muted);
        }
        left_edge
    }


    // ---------- Minimalist Editorial Table (Virtualized Row Formatting) ----------

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_table_virtual<F>(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        bounds: D2D_RECT_F,
        cols: &[(&str, f32, bool)],
        total_rows: usize,
        secondary_from: Option<usize>,
        selected_row: Option<usize>,
        row_at: F,
    ) where
        F: FnMut(usize, &mut Vec<String>) -> Option<ClickAction>,
    {
        let sb_dragging = self.scrollbar_drag_grab_y.is_some();
        Self::draw_table_virtual_state(
            rt,
            fonts,
            theme,
            bounds,
            cols,
            total_rows,
            secondary_from,
            selected_row,
            &mut self.scroll_rows,
            &mut self.max_scroll,
            &mut self.scrollbar,
            sb_dragging,
            &mut self.hit_boxes,
            self.mouse_dip,
            self.cost_mode,
            row_at,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_table_virtual_state<F>(
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        bounds: D2D_RECT_F,
        cols: &[(&str, f32, bool)],
        total_rows: usize,
        secondary_from: Option<usize>,
        selected_row: Option<usize>,
        scroll_rows: &mut usize,
        max_scroll: &mut usize,
        scrollbar_out: &mut Option<ScrollbarGeom>,
        scrollbar_dragging: bool,
        hit_boxes: &mut Vec<HitBox>,
        mouse_dip: Option<(f32, f32)>,
        cost_mode: bool,
        mut row_at: F,
    ) where
        F: FnMut(usize, &mut Vec<String>) -> Option<ClickAction>,
    {
        fill_round_rect(rt, bounds, 10.0, theme.surface);
        stroke_round_rect(rt, bounds, 10.0, theme.border, 1.0);

        let pad_x = 16.0;
        let inner_w = (bounds.right - bounds.left - pad_x * 2.0 - 8.0).max(100.0);
        let hdr_h = 30.0;
        draw_line(rt, bounds.left + 12.0, bounds.top + hdr_h, bounds.right - 12.0, bounds.top + hdr_h, theme.border, 1.0);

        let mut cx = bounds.left + pad_x;
        for &(title, frac, right_align) in cols {
            let cw = inner_w * frac;
            draw_text(
                rt,
                title,
                if right_align { &fonts.ui_small_right } else { &fonts.ui_small },
                rect_f(cx, bounds.top, cw - 6.0, hdr_h),
                theme.muted,
            );
            cx += cw;
        }

        if total_rows == 0 {
            draw_text(rt, "暂无明细数据", &fonts.ui_reg_center, rect_f(bounds.left, bounds.top + hdr_h, bounds.right - bounds.left, bounds.bottom - bounds.top - hdr_h), theme.muted);
            *max_scroll = 0;
            return;
        }

        let row_h = 28.0;
        let body_top = bounds.top + hdr_h + 2.0;
        let vis_rows = (((bounds.bottom - 6.0 - body_top) / row_h).floor() as usize).max(1);
        *max_scroll = total_rows.saturating_sub(vis_rows);
        if *scroll_rows > *max_scroll {
            *scroll_rows = *max_scroll;
        }

        let has_cost_total_col = cols.iter().any(|(t, _, _)| *t == "估算总费");
        let end_idx = (*scroll_rows + vis_rows).min(total_rows);
        let mut cells_buf: Vec<String> = Vec::with_capacity(cols.len());
        for (vi, abs_idx) in (*scroll_rows..end_idx).enumerate() {
            cells_buf.clear();
            let maybe_act = row_at(abs_idx, &mut cells_buf);
            let row = &cells_buf;
            let is_secondary = secondary_from.map(|s| abs_idx >= s).unwrap_or(false);
            let is_sec_boundary = secondary_from == Some(abs_idx) && vi > 0;
            let is_selected = selected_row == Some(abs_idx);
            let ry = body_top + vi as f32 * row_h;
            let rr = rect_f(bounds.left + 8.0, ry, bounds.right - bounds.left - 20.0, row_h - 1.0);
            let hovered = mouse_dip.map(|(mx, my)| hit_rect(&rr, mx, my)).unwrap_or(false);
            if is_selected {
                fill_round_rect(rt, rr, 6.0, theme.hover);
                fill_round_rect(rt, rect_f(rr.left, rr.top + 5.0, 2.5, rr.bottom - rr.top - 10.0), 1.25, theme.accent);
            } else if hovered {
                fill_round_rect(rt, rr, 6.0, theme.hover);
            }
            if let Some(act) = maybe_act {
                hit_boxes.push(HitBox {
                    rect: rr,
                    action: act,
                });
            }
            if is_sec_boundary {
                draw_line(rt, bounds.left + 12.0, ry, bounds.right - 12.0, ry, theme.border, 1.0);
            } else if vi > 0 {
                draw_line(rt, bounds.left + 14.0, ry, bounds.right - 14.0, ry, theme.grid, 0.8);
            }

            let mut rx = bounds.left + pad_x;
            for (ci, &(col_title, frac, right_align)) in cols.iter().enumerate() {
                let cw = inner_w * frac;
                let cell = row.get(ci).map(String::as_str).unwrap_or("");
                let is_headline = !is_secondary
                    && right_align
                    && if cost_mode {
                        col_title == "估算总费" || (!has_cost_total_col && col_title == "估算费用")
                    } else {
                        col_title == "总 Token"
                    };
                let color = if col_title == "来源" {
                    if cell.starts_with("自定义") {
                        theme.accent
                    } else if cell == "未定价" {
                        theme.warn
                    } else {
                        theme.muted
                    }
                } else if is_secondary && !is_selected {
                    theme.muted
                } else if cell.starts_with('+') && cell.ends_with('%') {
                    theme.accent
                } else if cell.starts_with('-') && cell.ends_with('%') {
                    theme.sage
                } else if col_title == "命中率" || col_title == "稳定命中" {
                    match cell.trim_end_matches('%').parse::<f64>() {
                        Ok(v) if cell.ends_with('%') => hit_rate_color(theme, v),
                        _ => theme.muted,
                    }
                } else if col_title == "未命中" {
                    if cell == "-" { theme.muted } else { theme.warn }
                } else if col_title == "缓存已省" {
                    theme.sage
                } else if is_headline {
                    theme.text
                } else if col_title == "估算费用" || col_title == "输出 $/M" {
                    theme.output
                } else if matches!(
                    col_title,
                    "缓存读" | "缓存读取" | "缓存费用" | "峰值Ctx" | "调用" | "活跃" | "星期"
                ) {
                    theme.muted
                } else if ci == 0
                    || (!cost_mode && matches!(col_title, "新输入" | "新增输入" | "输出"))
                    || (cost_mode && matches!(col_title, "新入费用" | "输出费用"))
                {
                    theme.text
                } else {
                    theme.sub
                };
                let font = if is_headline {
                    &fonts.mono_med_right
                } else if right_align {
                    &fonts.mono_small_right
                } else {
                    &fonts.mono_small
                };
                draw_text(
                    rt,
                    cell,
                    font,
                    rect_f(rx, ry, cw - 6.0, row_h),
                    color,
                );
                rx += cw;
            }
        }

        *scrollbar_out = draw_vertical_scrollbar(
            rt,
            theme,
            bounds.right,
            body_top,
            bounds.bottom - 8.0,
            vis_rows,
            total_rows,
            *scroll_rows,
            *max_scroll,
            mouse_dip,
            scrollbar_dragging,
        );
    }

}
