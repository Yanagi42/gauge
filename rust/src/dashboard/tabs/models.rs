//! Tab 4: Model Comparison, Live Pricing Editor, Multi-Provider Quota & Budget Bridge,
//! and WYSIWYG `/statusline` Terminal Preview.

use chrono::{DateTime, Local, Utc};
use std::fmt::Write as _;
use std::time::Instant;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{D2D1_ANTIALIAS_MODE_ALIASED, ID2D1RenderTarget};

use crate::d2d::{
    draw_line, draw_text, fill_circle, fill_round_rect, hit_rect, rect_f, stroke_round_rect,
    with_alpha, D2DFactories, DashFonts, Theme,
};
use crate::pricing::{
    fmt_cost, fmt_rate_plain, fmt_usd, fmt_usd_compact, fmt_usd_precise, PriceSource,
};
use crate::quota::{
    fmt_countdown, AlertSeverity, CliStatuslineStatus, ProviderQuotaSnapshot, QuotaProvenance,
    QuotaProviderKind, StatuslineStyle,
};
use crate::stats::{
    fmt_commas, fmt_duration_short, fmt_num, iso_week_key, DateScope, ModelCacheStats,
    ScanSnapshot, TokenCounts,
};

use super::super::filter::SessionFilter;
use super::super::format::{
    fmt_cost_buf, fmt_num_buf, preview_short_model, redact_pricing_path, FmtBuf,
};
use super::super::types::{ClickAction, DiscretePlot, HitBox, ModelSort, ModelViewMode};
use super::super::widgets::cache_hit_color;
use super::super::DashboardView;

impl DashboardView {
    // ---------- Tab 4: Per-Model Cache Hit Rate Comparison & Full Breakdown ----------

    fn draw_model_view_toggle(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        card_left: f32,
        card_top: f32,
    ) -> f32 {
        let mut gx = card_left + 14.0;
        for (mode, lbl, gw) in [
            (ModelViewMode::CacheCompare, "缓存对比", 64.0),
            (ModelViewMode::Pricing, "单价表 ($)", 72.0),
            (ModelViewMode::Budget, "预算 / 桥接", 78.0),
        ] {
            let r = rect_f(gx, card_top + 9.0, gw, 22.0);
            let act = self.model_view == mode;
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
            self.hit_boxes.push(HitBox {
                rect: r,
                action: ClickAction::SelectModelView(mode),
            });
            gx += gw + 4.0;
        }
        gx
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_models_tab(
        &mut self,
        factories: &D2DFactories,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        body: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        human: bool,
        now_local: DateTime<Local>,
    ) {
        if self.model_view == ModelViewMode::Pricing {
            self.draw_pricing_subview(rt, fonts, theme, body, snapshot);
            return;
        }
        if self.model_view == ModelViewMode::Budget {
            self.draw_budget_subview(factories, rt, fonts, theme, body, snapshot, human, now_local);
            return;
        }

        let bw = body.right - body.left;
        let bh = body.bottom - body.top;
        let chart_h = (bh * 0.45).clamp(176.0, 245.0);
        let chart_c = rect_f(body.left, body.top, bw, chart_h);
        fill_round_rect(rt, chart_c, 10.0, theme.surface);
        stroke_round_rect(rt, chart_c, 10.0, theme.border, 1.0);

        let toggle_end = self.draw_model_view_toggle(rt, fonts, theme, chart_c.left, chart_c.top);
        if self.scope == DateScope::Today {
            let hint_r = rect_f(toggle_end + 6.0, chart_c.top + 9.0, 108.0, 22.0);
            self.draw_ghost_btn(
                rt,
                fonts,
                theme,
                hint_r,
                "仅今日 · 展开全部",
                true,
                ClickAction::SelectScope(DateScope::All),
            );
        }

        // Right header sort controls
        let sorts = [
            (ModelSort::TotalDesc, "按总量", 50.0),
            (ModelSort::CostDesc, "按费用", 50.0),
            (ModelSort::HitRateAsc, "命中低→高", 68.0),
            (ModelSort::HitRateDesc, "命中高→低", 68.0),
        ];
        let mut sx = chart_c.right - 14.0 - (50.0 + 50.0 + 68.0 + 68.0 + 9.0);
        for (sort_k, lbl, sw) in sorts {
            let r = rect_f(sx, chart_c.top + 9.0, sw, 22.0);
            let act = self.model_sort == sort_k;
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
            self.hit_boxes.push(HitBox {
                rect: r,
                action: ClickAction::SelectModelSort(sort_k),
            });
            sx += sw + 3.0;
        }

        let active_agg = if self.borrowing_all_scope {
            &snapshot.agg
        } else {
            &self.cached_agg
        };
        let (primary, secondary) = Self::ordered_models_of(&active_agg.by_model, self.model_sort);
        let plot = rect_f(chart_c.left + 14.0, chart_c.top + 38.0, bw - 28.0, chart_h - 46.0);

        if primary.is_empty() && secondary.is_empty() {
            draw_text(
                rt,
                "当前范围暂无模型用量 · 可切换右上角 7天 / 30天 / 全部",
                &fonts.ui_reg_center,
                plot,
                theme.muted,
            );
        } else {
            let plot_w = plot.right - plot.left;
            let axis_h = 18.0;
            let rows_top = plot.top + 4.0;
            let rows_bot = (plot.bottom - axis_h).max(rows_top + 28.0);
            let max_chart_rows = (((rows_bot - rows_top) / 26.0).floor() as usize).clamp(2, 6);
            let show_sec_in_chart = !secondary.is_empty() && (primary.is_empty() || max_chart_rows >= 2);
            let max_pri = if show_sec_in_chart { max_chart_rows - 1 } else { max_chart_rows };
            let mut chart_items: Vec<(&str, TokenCounts, bool)> = primary
                .iter()
                .take(max_pri)
                .map(|&(n, c)| (n, c, false))
                .collect();
            if show_sec_in_chart {
                if let Some(&(n, c)) = secondary.first() {
                    chart_items.push((n, c, true));
                }
            }

            let max_name_px = chart_items
                .iter()
                .map(|(n, _, _)| factories.measure_text_width(n, &fonts.mono_small))
                .fold(140.0_f32, f32::max);
            let label_w = (max_name_px + 10.0).clamp(146.0, (plot_w * 0.34).max(232.0));
            let right_w = 182.0_f32.min(plot_w * 0.28);
            let track_l = plot.left + label_w + 10.0;
            let track_r = (plot.right - right_w - 10.0).max(track_l + 80.0);
            let track_w = track_r - track_l;

            // Vertical percentage gridlines + 85% healthy guide
            let mut fbuf = FmtBuf::new();
            for pct in [0, 25, 50, 75, 100] {
                let gx = track_l + (pct as f32 / 100.0) * track_w;
                let col = if pct == 0 || pct == 100 { theme.border } else { theme.grid };
                draw_line(rt, gx, rows_top, gx, rows_bot, col, 1.0);
                if pct == 0 || pct == 50 || pct == 100 {
                    fbuf.clear();
                    let _ = write!(fbuf, "{pct}%");
                    draw_text(
                        rt,
                        fbuf.as_str(),
                        &fonts.mono_small_center,
                        rect_f(gx - 20.0, rows_bot + 2.0, 40.0, 14.0),
                        theme.muted,
                    );
                }
            }
            let gx85 = track_l + 0.85 * track_w;
            draw_line(rt, gx85, rows_top, gx85, rows_bot, with_alpha(theme.sage, 0.30), 1.0);
            draw_text(
                rt,
                "85%",
                &fonts.mono_small_center,
                rect_f(gx85 - 16.0, rows_bot + 2.0, 32.0, 14.0),
                with_alpha(theme.sage, 0.85),
            );

            let n_rows = chart_items.len().max(1);
            let row_h = ((rows_bot - rows_top) / n_rows as f32).clamp(24.0, 36.0);
            let mut hovered_tip: Option<(f32, f32, Vec<String>)> = None;
            let mut row_rects = Vec::with_capacity(chart_items.len());

            for (i, &(name, c, is_sec)) in chart_items.iter().enumerate() {
                let ry = rows_top + i as f32 * row_h;
                if is_sec && i > 0 {
                    draw_line(rt, plot.left, ry - 1.5, plot.right, ry - 1.5, theme.border, 0.9);
                }
                let rr = rect_f(plot.left - 4.0, ry + 1.0, (plot.right - plot.left) + 8.0, row_h - 3.0);
                row_rects.push(rr);
                let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&rr, mx, my)).unwrap_or(false);
                if hov {
                    fill_round_rect(rt, rr, 6.0, with_alpha(theme.text, 0.04));
                }

                let hit = c.cache_hit_rate();
                let col = if is_sec { theme.cache } else { cache_hit_color(theme, &c) };
                let name_col = if hov {
                    theme.accent
                } else if is_sec {
                    theme.muted
                } else {
                    theme.text
                };
                draw_text(rt, name, &fonts.mono_small, rect_f(plot.left, ry, label_w, row_h), name_col);

                let bar_h = (row_h * 0.34).clamp(7.0, 10.0);
                let bar_y = ry + (row_h - bar_h) * 0.5;
                fill_round_rect(rt, rect_f(track_l, bar_y, track_w, bar_h), bar_h * 0.5, theme.grid);
                let fill_w = ((hit as f32 / 100.0).clamp(0.0, 1.0) * track_w).max(if c.cache_read_tokens > 0 { 4.0 } else { 0.0 });
                if fill_w > 0.0 {
                    fill_round_rect(rt, rect_f(track_l, bar_y, fill_w, bar_h), bar_h * 0.5, col);
                }

                fbuf.clear();
                let _ = write!(fbuf, "{:.1}%", hit);
                draw_text(
                    rt,
                    fbuf.as_str(),
                    if is_sec { &fonts.mono_small_right } else { &fonts.mono_med_right },
                    rect_f(track_r + 8.0, ry, 50.0, row_h),
                    if is_sec { theme.muted } else { col },
                );
                fbuf.clear();
                let _ = write!(fbuf, "{}次 · ", c.calls);
                if is_sec {
                    fmt_cost_buf(&mut fbuf, &c.cost, c.calls, true);
                } else if self.cost_mode {
                    fmt_cost_buf(&mut fbuf, &c.cost, c.calls, human);
                } else {
                    fmt_num_buf(&mut fbuf, c.total_tokens(), human);
                }
                draw_text(
                    rt,
                    fbuf.as_str(),
                    &fonts.mono_small_right,
                    rect_f(track_r + 62.0, ry, (plot.right - (track_r + 62.0)).max(50.0), row_h),
                    if self.cost_mode && !is_sec { theme.output } else { theme.muted },
                );

                self.hit_boxes.push(HitBox {
                    rect: rr,
                    action: ClickAction::FilterSessions(SessionFilter::Model(name.to_string())),
                });

                if hov {
                    let mcs = active_agg.by_model_cache.get(name);
                    let mt_str = mcs
                        .and_then(ModelCacheStats::multi_turn_hit_rate)
                        .map(|r| format!("{r:.1}% (第2轮起 {} 次)", mcs.map(|m| m.multi_turn_calls).unwrap_or(0)))
                        .unwrap_or_else(|| "-".into());
                    let mut tip = vec![
                        if is_sec {
                            format!("{} · {} 次调用 (按会话主模型计价)", name, c.calls)
                        } else {
                            format!("{} · {} 次调用 (点击筛选会话)", name, c.calls)
                        },
                    ];
                    if let Some(rate_lbl) = snapshot.model_rate_labels.get(name) {
                        tip.push(format!("API单价  : {}", rate_lbl));
                    }
                    tip.push(format!(
                        "估算费用 : {} (入{} / 缓{} / 出{})",
                        fmt_cost(&c.cost, c.calls, false),
                        fmt_usd_compact(c.cost.input_plus_write_usd()),
                        fmt_usd_compact(c.cost.cache_read_usd),
                        fmt_usd_compact(c.cost.output_usd),
                    ));
                    if c.cost.cache_saved_usd > 0.0 {
                        tip.push(format!("缓存已省 : {}", fmt_usd_precise(c.cost.cache_saved_usd)));
                    }
                    tip.push(format!("总命中率 : {:.1}%  |  稳定命中: {}", hit, mt_str));
                    if !is_sec {
                        let (mc, mu) = mcs.map(|m| (m.miss_count, m.miss_uncached_tokens)).unwrap_or((0, 0));
                        tip.push(if mc > 0 {
                            format!("缓存未命 : {} 次 (重传 {})", mc, fmt_commas(mu))
                        } else {
                            "缓存未命 : 0 次".to_string()
                        });
                    }
                    tip.push(format!("新增输入 : {}  |  缓存读 : {}", fmt_commas(c.input_tokens), fmt_commas(c.cache_read_tokens)));
                    tip.push(format!("输出     : {}  |  总计   : {}", fmt_commas(c.output_tokens), fmt_commas(c.total_tokens())));
                    tip.push(format!("峰值Ctx  : {}", fmt_commas(c.peak_context)));
                    // Anchor tooltip deterministically to bar geometry (enables discrete row hover gating)
                    let anchor_x = track_l + (fill_w * 0.65).clamp(16.0, (track_w - 20.0).max(16.0));
                    hovered_tip = Some((anchor_x, ry, tip));
                }
            }
            self.discrete_plots.push(DiscretePlot::RowRects {
                bounds: rect_f(plot.left - 4.0, rows_top, plot_w + 8.0, rows_bot - rows_top),
                rows: row_rects,
            });

            if let Some((anchor_x, ry, lines)) = hovered_tip {
                let max_units = lines
                    .iter()
                    .map(|l| {
                        l.chars()
                            .map(|ch| if ch.is_ascii() { 1.0_f32 } else { 1.82_f32 })
                            .sum::<f32>()
                    })
                    .fold(0.0_f32, f32::max);
                let tw = (max_units * 6.4 + 24.0).clamp(240.0, (plot.right - plot.left - 16.0).max(240.0));
                let th = lines.len() as f32 * 16.0 + 14.0;
                let tx = (anchor_x + 12.0).min(plot.right - tw - 4.0).max(plot.left + 4.0);
                let ty = (ry - 4.0).clamp(plot.top, (plot.bottom - th).max(plot.top));
                let tr = rect_f(tx, ty, tw, th);
                fill_round_rect(rt, tr, 8.0, theme.tooltip_bg);
                stroke_round_rect(rt, tr, 8.0, theme.border, 1.0);
                for (li, line) in lines.iter().enumerate() {
                    draw_text(
                        rt,
                        line,
                        &fonts.mono_small,
                        rect_f(tx + 10.0, ty + 7.0 + li as f32 * 16.0, tw - 20.0, 16.0),
                        if li == 0 { theme.text } else { theme.sub },
                    );
                }
            }
        }

        // Bottom full-width breakdown table (compaction pinned to bottom secondary rows)
        let tbl_r = rect_f(body.left, chart_c.bottom + 12.0, bw, (body.bottom - chart_c.bottom - 12.0).max(110.0));
        let pri_len = primary.len();
        let total_models = pri_len + secondary.len();
        let secondary_from = if secondary.is_empty() { None } else { Some(pri_len) };

        let cols: &[(&str, f32, bool)] = if self.cost_mode {
            &[
                ("模型", 0.24, false),
                ("调用", 0.05, true),
                ("估算总费", 0.095, true),
                ("新入费用", 0.08, true),
                ("输出费用", 0.08, true),
                ("缓存费用", 0.075, true),
                ("缓存已省", 0.08, true),
                ("命中率", 0.07, true),
                ("稳定命中", 0.07, true),
                ("输出速度", 0.07, true),
                ("总 Token", 0.09, true),
            ]
        } else {
            &[
                ("模型", 0.245, false),
                ("调用", 0.05, true),
                ("总 Token", 0.10, true),
                ("新输入", 0.085, true),
                ("输出", 0.08, true),
                ("命中率", 0.07, true),
                ("稳定命中", 0.075, true),
                ("未命中", 0.06, true),
                ("输出速度", 0.07, true),
                ("峰值Ctx", 0.075, true),
                ("估算费用", 0.09, true),
            ]
        };
        let cost_mode = self.cost_mode;
        let sb_dragging = self.scrollbar_drag_grab_y.is_some();
        let by_model_cache = &active_agg.by_model_cache;
        Self::draw_table_virtual_state(
            rt,
            fonts,
            theme,
            tbl_r,
            cols,
            total_models,
            secondary_from,
            None,
            &mut self.scroll_rows,
            &mut self.max_scroll,
            &mut self.scrollbar,
            sb_dragging,
            &mut self.hit_boxes,
            self.mouse_dip,
            cost_mode,
            |abs_idx, cells| {
                let (name, c, is_sec) = if abs_idx < pri_len {
                    let &(n, c) = &primary[abs_idx];
                    (n, c, false)
                } else {
                    let &(n, c) = &secondary[abs_idx - pri_len];
                    (n, c, true)
                };
                let mcs = by_model_cache.get(name);
                let speed_str = mcs
                    .and_then(ModelCacheStats::output_tps)
                    .map(|v| format!("{v:.0}/s"))
                    .unwrap_or_else(|| "-".into());
                let mt_str = if is_sec {
                    "-".to_string()
                } else {
                    mcs.and_then(ModelCacheStats::multi_turn_hit_rate)
                        .map(|r| format!("{r:.1}%"))
                        .unwrap_or_else(|| "-".into())
                };
                let miss_str = if is_sec {
                    "-".to_string()
                } else {
                    match mcs.map(|m| m.miss_count).unwrap_or(0) {
                        0 => "-".to_string(),
                        n => format!("{}次", n),
                    }
                };
                if cost_mode {
                    cells.extend([
                        name.to_string(),
                        c.calls.to_string(),
                        fmt_cost(&c.cost, c.calls, human),
                        fmt_usd(c.cost.input_plus_write_usd(), human),
                        fmt_usd(c.cost.output_usd, human),
                        fmt_usd(c.cost.cache_read_usd, human),
                        fmt_usd(c.cost.cache_saved_usd, human),
                        format!("{:.1}%", c.cache_hit_rate()),
                        mt_str,
                        speed_str,
                        fmt_num(c.total_tokens(), human),
                    ]);
                } else {
                    cells.extend([
                        name.to_string(),
                        c.calls.to_string(),
                        fmt_num(c.total_tokens(), human),
                        fmt_num(c.input_tokens + c.cache_write_tokens, human),
                        fmt_num(c.output_tokens, human),
                        format!("{:.1}%", c.cache_hit_rate()),
                        mt_str,
                        miss_str,
                        speed_str,
                        fmt_num(c.peak_context, human),
                        fmt_cost(&c.cost, c.calls, human),
                    ]);
                }
                Some(ClickAction::FilterSessions(SessionFilter::Model(name.to_string())))
            },
        );
    }

    fn draw_pricing_subview(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        body: D2D_RECT_F,
        snapshot: &ScanSnapshot,
    ) {
        let bw = body.right - body.left;
        let edit_h = 138.0;
        let edit_c = rect_f(body.left, body.top, bw, edit_h);
        fill_round_rect(rt, edit_c, 10.0, theme.surface);
        stroke_round_rect(rt, edit_c, 10.0, theme.border, 1.0);

        let toggle_end = self.draw_model_view_toggle(rt, fonts, theme, edit_c.left, edit_c.top);

        // Right "+ 新增模型" button in top bar
        let new_r = rect_f(edit_c.right - 90.0, edit_c.top + 9.0, 76.0, 22.0);
        self.draw_ghost_btn(rt, fonts, theme, new_r, "+ 新增模型", false, ClickAction::NewPricingEntry);

        // Inline status banner (validation error / save confirmation / quiet help)
        let active_status = self
            .pricing_status
            .as_ref()
            .filter(|(_, _, until)| Instant::now() < *until)
            .map(|(m, err, _)| (m.as_str(), *err));
        let (st_text, st_col) = match active_status {
            Some((msg, true)) => (msg.to_string(), theme.danger),
            Some((msg, false)) => (msg.to_string(), theme.sage),
            None => (
                "点击下方任意模型即可载入编辑 · 保存立即重算全盘费用".to_string(),
                theme.muted,
            ),
        };
        let st_l = toggle_end + 10.0;
        let st_w = (new_r.left - 10.0 - st_l).max(80.0);
        draw_text(rt, &st_text, &fonts.ui_small, rect_f(st_l, edit_c.top + 10.0, st_w, 20.0), st_col);

        // 5 input boxes + right Save / Reset buttons
        let inner_l = edit_c.left + 16.0;
        let inner_r = edit_c.right - 16.0;
        let btn_save_w = 56.0;
        let btn_reset_w = 68.0;
        let btns_w = btn_save_w + 6.0 + btn_reset_w;
        let fields_r = inner_r - btns_w - 12.0;
        let fields_w = (fields_r - inner_l).max(260.0);
        let gap = 8.0;
        let net_w = (fields_w - gap * 4.0).max(220.0);
        let fracs = [0.36_f32, 0.16, 0.16, 0.16, 0.16];
        let labels = [
            "模型名 / 前缀",
            "输入 ($/1M)",
            "缓存读 ($/1M)",
            "缓存写 (空=入)",
            "输出 ($/1M)",
        ];

        let lbl_y = edit_c.top + 38.0;
        let box_y = edit_c.top + 53.0;
        let box_h = 28.0;
        let input_bg = if theme.is_dark {
            crate::d2d::rgb(20, 20, 22)
        } else {
            crate::d2d::rgb(246, 244, 241)
        };

        let mut fx = inner_l;
        let mut child_rects = [rect_f(0.0, 0.0, 10.0, 10.0); 5];
        for i in 0..5 {
            let fw = (net_w * fracs[i]).floor();
            draw_text(rt, labels[i], &fonts.ui_micro, rect_f(fx + 2.0, lbl_y, fw, 14.0), theme.muted);
            let outer = rect_f(fx, box_y, fw, box_h);
            fill_round_rect(rt, outer, 6.0, input_bg);
            let is_foc = self.pricing_focused_field == Some(i);
            stroke_round_rect(
                rt,
                outer,
                6.0,
                if is_foc { theme.accent } else { theme.border },
                if is_foc { 1.3 } else { 1.0 },
            );
            child_rects[i] = rect_f(fx + 7.0, box_y + 5.0, (fw - 14.0).max(16.0), (box_h - 9.0).max(14.0));
            fx += fw + gap;
        }
        self.pricing_field_rects = Some(child_rects);

        // Save button (primary accent)
        let r_save = rect_f(inner_r - btns_w, box_y, btn_save_w, box_h);
        let save_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r_save, mx, my)).unwrap_or(false);
        fill_round_rect(
            rt,
            r_save,
            6.0,
            if save_hov { theme.accent } else { theme.accent_soft },
        );
        stroke_round_rect(rt, r_save, 6.0, theme.accent, 1.0);
        draw_text(
            rt,
            "保存",
            &fonts.ui_small_center,
            r_save,
            if save_hov { theme.bg } else { theme.accent },
        );
        self.hit_boxes.push(HitBox {
            rect: r_save,
            action: ClickAction::SavePricingEntry,
        });

        // Reset / Delete custom override button
        let r_reset = rect_f(inner_r - btn_reset_w, box_y, btn_reset_w, box_h);
        let can_reset = self.pricing_editing_custom_key.is_some();
        let reset_hov = can_reset && self.mouse_dip.map(|(mx, my)| hit_rect(&r_reset, mx, my)).unwrap_or(false);
        fill_round_rect(
            rt,
            r_reset,
            6.0,
            if reset_hov { theme.hover } else { theme.surface_subtle },
        );
        stroke_round_rect(rt, r_reset, 6.0, theme.border, 1.0);
        draw_text(
            rt,
            "恢复默认",
            &fonts.ui_small_center,
            r_reset,
            if !can_reset { theme.muted } else if reset_hov { theme.text } else { theme.sub },
        );
        if can_reset {
            self.hit_boxes.push(HitBox {
                rect: r_reset,
                action: ClickAction::ResetPricingEntry,
            });
        }

        // Bottom metadata hints
        let path_hint = if self.privacy_mode {
            redact_pricing_path(snapshot.pricing_path.as_deref())
        } else {
            snapshot
                .pricing_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "pricing.json".to_string())
        };
        let line1 = "优先级：精确模型名 > 前缀匹配（如 gemini-4-neon 匹配全档位） > 内置默认  ·  Tab 切框 / Enter 保存";
        let line2 = format!(
            "共 {} 条单价 · 已自定义 {} 项 · 写入本地 {}（对所有 Agent 日志目录保持绝对只读）",
            snapshot.pricing_rows.len(),
            snapshot.custom_pricing_count,
            path_hint,
        );
        draw_text(rt, line1, &fonts.ui_micro, rect_f(inner_l, edit_c.top + 89.0, inner_r - inner_l, 15.0), theme.sub);
        draw_text(rt, &line2, &fonts.ui_micro, rect_f(inner_l, edit_c.top + 109.0, inner_r - inner_l, 15.0), theme.muted);

        // Full-width scrollable API pricing table (virtualized row formatting)
        let tbl_r = rect_f(body.left, edit_c.bottom + 12.0, bw, (body.bottom - edit_c.bottom - 12.0).max(110.0));
        let secondary_from = snapshot.pricing_rows.iter().position(|r| r.is_reference);
        let selected_idx = self.pricing_selected_model.as_deref().and_then(|sel| {
            snapshot
                .pricing_rows
                .iter()
                .position(|r| r.model.eq_ignore_ascii_case(sel))
        });

        self.draw_table_virtual(
            rt,
            fonts,
            theme,
            tbl_r,
            &[
                ("模型名 / 规则", 0.29, false),
                ("来源", 0.11, false),
                ("匹配规则 / 说明", 0.21, false),
                ("输入 $/M", 0.0975, true),
                ("缓存读 $/M", 0.0975, true),
                ("缓存写 $/M", 0.0975, true),
                ("输出 $/M", 0.0975, true),
            ],
            snapshot.pricing_rows.len(),
            secondary_from,
            selected_idx,
            |abs_idx, cells| {
                let r = &snapshot.pricing_rows[abs_idx];
                let (in_s, cr_s, cw_s, out_s) = match r.rate {
                    Some(rate) => (
                        format!("${}", fmt_rate_plain(rate.input)),
                        format!("${}", fmt_rate_plain(rate.cache_read)),
                        format!("${}", fmt_rate_plain(rate.cache_write)),
                        format!("${}", fmt_rate_plain(rate.output)),
                    ),
                    None => ("-".into(), "-".into(), "-".into(), "-".into()),
                };
                let rule_col = if !r.note.is_empty()
                    && (r.source == PriceSource::Builtin || r.source.is_litellm())
                {
                    format!("{} ({})", r.matched_rule, r.note)
                } else if !r.note.is_empty() && r.source == PriceSource::Unpriced {
                    r.note.clone()
                } else {
                    r.matched_rule.clone()
                };
                cells.extend([
                    r.model.clone(),
                    r.source.label_cn().to_string(),
                    rule_col,
                    in_s,
                    cr_s,
                    cw_s,
                    out_s,
                ]);
                Some(ClickAction::PickPricingRow(abs_idx))
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_budget_subview(
        &mut self,
        factories: &D2DFactories,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        body: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        human: bool,
        now_local: DateTime<Local>,
    ) {
        let bw = body.right - body.left;
        let edit_h = 208.0;
        let edit_c = rect_f(body.left, body.top, bw, edit_h);
        fill_round_rect(rt, edit_c, 10.0, theme.surface);
        stroke_round_rect(rt, edit_c, 10.0, theme.border, 1.0);

        let toggle_end = self.draw_model_view_toggle(rt, fonts, theme, edit_c.left, edit_c.top);

        let copy_json_w = 78.0;
        let copy_cmd_w = 88.0;
        let copy_json_r = rect_f(edit_c.right - 16.0 - copy_json_w, edit_c.top + 9.0, copy_json_w, 22.0);
        let copy_cmd_r = rect_f(copy_json_r.left - 6.0 - copy_cmd_w, edit_c.top + 9.0, copy_cmd_w, 22.0);
        self.draw_ghost_btn(rt, fonts, theme, copy_cmd_r, "复制 /statusline", false, ClickAction::CopyStatuslineCommand);
        self.draw_ghost_btn(rt, fonts, theme, copy_json_r, "复制 JSON", false, ClickAction::CopyStatuslineConfig);

        let active_status = self
            .pricing_status
            .as_ref()
            .filter(|(_, _, until)| Instant::now() < *until)
            .map(|(m, err, _)| (m.as_str(), *err));
        let (st_text, st_col) = match active_status {
            Some((msg, true)) => (msg.to_string(), theme.danger),
            Some((msg, false)) => (msg.to_string(), theme.sage),
            None => (
                "每日/每周美元预算汇总全部已发现 Agent · 留空或填 0 不限，超阈值自动提醒".to_string(),
                theme.muted,
            ),
        };
        let st_l = toggle_end + 10.0;
        let st_w = (copy_cmd_r.left - 10.0 - st_l).max(60.0);
        draw_text(rt, &st_text, &fonts.ui_small, rect_f(st_l, edit_c.top + 10.0, st_w, 20.0), st_col);

        let inner_l = edit_c.left + 16.0;
        let inner_r = edit_c.right - 16.0;
        let btn_save_w = 56.0;
        let btn_clear_w = 68.0;
        let btns_w = btn_save_w + 6.0 + btn_clear_w;
        let fields_r = inner_r - btns_w - 12.0;
        let fields_w = (fields_r - inner_l).max(260.0);
        let gap = 8.0;
        let net_w = (fields_w - gap * 3.0).max(220.0);
        let fracs = [0.28_f32, 0.28, 0.22, 0.22];
        let labels = [
            "每日预算 ($)",
            "每周预算 ($)",
            "预警比例 (%)",
            "临界比例 (%)",
        ];

        let lbl_y = edit_c.top + 38.0;
        let box_y = edit_c.top + 53.0;
        let box_h = 28.0;
        let input_bg = if theme.is_dark {
            crate::d2d::rgb(20, 20, 22)
        } else {
            crate::d2d::rgb(246, 244, 241)
        };

        let mut fx = inner_l;
        let mut child_rects = [rect_f(0.0, 0.0, 10.0, 10.0); 4];
        for i in 0..4 {
            let fw = (net_w * fracs[i]).floor();
            draw_text(rt, labels[i], &fonts.ui_micro, rect_f(fx + 2.0, lbl_y, fw, 14.0), theme.muted);
            let outer = rect_f(fx, box_y, fw, box_h);
            fill_round_rect(rt, outer, 6.0, input_bg);
            let is_foc = self.pricing_focused_field == Some(i);
            stroke_round_rect(
                rt,
                outer,
                6.0,
                if is_foc { theme.accent } else { theme.border },
                if is_foc { 1.3 } else { 1.0 },
            );
            child_rects[i] = rect_f(fx + 7.0, box_y + 5.0, (fw - 14.0).max(16.0), (box_h - 9.0).max(14.0));
            fx += fw + gap;
        }
        self.budget_field_rects = Some(child_rects);

        let r_save = rect_f(inner_r - btns_w, box_y, btn_save_w, box_h);
        let save_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r_save, mx, my)).unwrap_or(false);
        fill_round_rect(rt, r_save, 6.0, if save_hov { theme.accent } else { theme.accent_soft });
        stroke_round_rect(rt, r_save, 6.0, theme.accent, 1.0);
        draw_text(rt, "保存", &fonts.ui_small_center, r_save, if save_hov { theme.bg } else { theme.accent });
        self.hit_boxes.push(HitBox { rect: r_save, action: ClickAction::SaveBudgetEntry });

        let r_clear = rect_f(inner_r - btn_clear_w, box_y, btn_clear_w, box_h);
        let clear_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r_clear, mx, my)).unwrap_or(false);
        fill_round_rect(rt, r_clear, 6.0, if clear_hov { theme.hover } else { theme.surface_subtle });
        stroke_round_rect(rt, r_clear, 6.0, theme.border, 1.0);
        draw_text(rt, "清空预算", &fonts.ui_small_center, r_clear, if clear_hov { theme.text } else { theme.sub });
        self.hit_boxes.push(HitBox { rect: r_clear, action: ClickAction::ClearBudgetEntry });

        // Graphical `/statusline` bridge bar: live status + 1-click install/uninstall + style picker.
        let bar_y = edit_c.top + 89.0;
        let bar_h = 30.0;
        let bar_r = rect_f(inner_l, bar_y, inner_r - inner_l, bar_h);
        fill_round_rect(rt, bar_r, 7.0, theme.surface_subtle);
        stroke_round_rect(rt, bar_r, 7.0, theme.border, 0.8);

        let (action_lbl, action_kind, action_accent, action_warn) = match &self.cli_statusline_status {
            CliStatuslineStatus::ManagedCurrent { .. } => {
                ("取消接入", ClickAction::UninstallStatuslineBridge, false, false)
            }
            CliStatuslineStatus::ManagedOtherPath { .. } => {
                ("更新路径", ClickAction::InstallStatuslineBridge, true, false)
            }
            CliStatuslineStatus::ThirdParty { .. } => {
                ("替换接入", ClickAction::InstallStatuslineBridge, false, true)
            }
            CliStatuslineStatus::CliDirMissing => {
                ("复制指令", ClickAction::CopyStatuslineCommand, false, false)
            }
            _ => ("一键接入", ClickAction::InstallStatuslineBridge, true, false),
        };
        let act_w = 74.0;
        let act_r = rect_f(bar_r.right - 6.0 - act_w, bar_y + 4.0, act_w, 22.0);
        let act_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&act_r, mx, my)).unwrap_or(false);
        let (act_bg, act_bd, act_fg) = if action_accent {
            (
                if act_hov { theme.accent } else { theme.accent_soft },
                theme.accent,
                if act_hov { theme.bg } else { theme.accent },
            )
        } else if action_warn {
            (
                if act_hov { with_alpha(theme.warn, 0.22) } else { theme.surface },
                with_alpha(theme.warn, 0.65),
                theme.warn,
            )
        } else {
            (
                if act_hov { theme.hover } else { theme.surface },
                theme.border,
                if act_hov { theme.text } else { theme.sub },
            )
        };
        fill_round_rect(rt, act_r, 5.5, act_bg);
        stroke_round_rect(rt, act_r, 5.5, act_bd, 0.9);
        draw_text(rt, action_lbl, &fonts.ui_small_center, act_r, act_fg);
        self.hit_boxes.push(HitBox { rect: act_r, action: action_kind });

        // Style segmented control (`胶囊` | `进度条` | `极简`) saved to app-local `statusline_config.json`.
        let seg_w = 148.0;
        let seg_r = rect_f(act_r.left - 8.0 - seg_w, bar_y + 4.0, seg_w, 22.0);
        fill_round_rect(rt, seg_r, 5.5, theme.surface);
        stroke_round_rect(rt, seg_r, 5.5, theme.border, 0.8);
        let each_w = (seg_w - 4.0) / 3.0;
        for (idx, st) in StatuslineStyle::ALL.iter().enumerate() {
            let sr = rect_f(seg_r.left + 2.0 + each_w * idx as f32, seg_r.top + 2.0, each_w, 18.0);
            let active = self.statusline_cfg.style == *st;
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&sr, mx, my)).unwrap_or(false);
            if active {
                fill_round_rect(rt, sr, 4.0, theme.accent_soft);
            } else if hov {
                fill_round_rect(rt, sr, 4.0, theme.hover);
            }
            let col = if active {
                theme.accent
            } else if hov {
                theme.text
            } else {
                theme.muted
            };
            draw_text(rt, st.label_cn(), &fonts.ui_small_center, sr, col);
            self.hit_boxes.push(HitBox {
                rect: sr,
                action: ClickAction::SetStatuslineStyle(*st),
            });
        }
        let style_lbl_r = rect_f(seg_r.left - 56.0, bar_y + 7.0, 52.0, 16.0);
        draw_text(rt, "底栏风格", &fonts.ui_micro, style_lbl_r, theme.muted);

        let now_utc = Utc::now();
        let model_hint = snapshot.active_antigravity_model_hint();
        let (dot_col, sl_summary) = match (&self.cli_statusline_status, snapshot.statusline.as_ref()) {
            (CliStatuslineStatus::ManagedCurrent { .. }, Some(sl)) => {
                let prov = sl.provenance(now_utc);
                let age = fmt_duration_short(
                    sl.effective_observed_age_secs(model_hint, now_utc).max(0) as u64,
                );
                let b_txt: Vec<String> = sl
                    .prioritized_active_buckets(model_hint)
                    .into_iter()
                    .take(2)
                    .filter_map(|b| {
                        let p = b.effective_remaining_pct()?;
                        if b.is_projected() {
                            Some(format!("{} ~{:.0}%", b.label, p))
                        } else {
                            Some(format!("{} {:.0}%", b.label, p))
                        }
                    })
                    .collect();
                let col = match prov {
                    QuotaProvenance::OfficialProjected => theme.accent,
                    QuotaProvenance::OfficialStale => theme.warn,
                    _ => theme.sage,
                };
                (
                    col,
                    format!(
                        "agy /statusline 已接入 · {}（锚点 {}前）{}",
                        prov.label_cn(),
                        age,
                        if b_txt.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", b_txt.join(" · "))
                        }
                    ),
                )
            }
            (CliStatuslineStatus::ManagedCurrent { .. }, None) => (
                theme.sage,
                "agy /statusline 已接入 · 在 agy CLI 发起一次对话即自动同步官方配额".into(),
            ),
            (CliStatuslineStatus::ManagedOtherPath { .. }, _) => (
                theme.warn,
                "agy /statusline 指向旧目录 · 点右侧「更新路径」同步到当前程序".into(),
            ),
            (CliStatuslineStatus::ThirdParty { .. }, _) => (
                theme.warn,
                "检测到其他 /statusline 配置（已自动保护未覆盖）· 可点「替换接入」先备份再切换".into(),
            ),
            (CliStatuslineStatus::CliDirMissing, _) => (
                theme.muted,
                "未检测到 ~/.gemini/antigravity-cli 目录 · 运行一次 agy CLI 后可一键接入".into(),
            ),
            (CliStatuslineStatus::ParseError(err), _) => (
                theme.danger,
                format!("settings.json 读取异常（已保护未写入）：{err}"),
            ),
            (CliStatuslineStatus::NotConfigured, Some(sl)) => {
                let age = fmt_duration_short(sl.age_secs(now_utc).max(0) as u64);
                (
                    theme.accent,
                    format!("agy /statusline 未配置（沿用 {}前缓存）· 点右侧「一键接入」自动备份配置", age),
                )
            }
            (CliStatuslineStatus::NotConfigured, None) => (
                theme.muted,
                "agy /statusline 未接入 · 点右侧「一键接入」（写入前自动备份，仅修改 statusLine 字段）".into(),
            ),
        };
        fill_circle(rt, bar_r.left + 12.0, bar_y + bar_h * 0.5, 3.0, dot_col);
        let summary_l = bar_r.left + 22.0;
        let summary_w = (style_lbl_r.left - 8.0 - summary_l).max(80.0);
        draw_text(
            rt,
            &sl_summary,
            &fonts.ui_micro,
            rect_f(summary_l, bar_y + 7.5, summary_w, 15.0),
            theme.sub,
        );

        // Metric toggles row (`速度 t/s` / `缓存率` / `费用 $`) + style description.
        let opt_y = edit_c.top + 123.0;
        let opt_h = 21.0;
        draw_text(
            rt,
            "显示指标",
            &fonts.ui_micro,
            rect_f(inner_l, opt_y + 3.0, 48.0, 15.0),
            theme.muted,
        );
        let mut ox = inner_l + 52.0;
        let metric_chips = [
            (
                if self.statusline_cfg.show_tps { "✓ 速度 t/s" } else { "速度 t/s" },
                self.statusline_cfg.show_tps,
                70.0_f32,
                ClickAction::ToggleStatuslineTps,
            ),
            (
                if self.statusline_cfg.show_cache_hit { "✓ 缓存率" } else { "缓存率" },
                self.statusline_cfg.show_cache_hit,
                60.0_f32,
                ClickAction::ToggleStatuslineCacheHit,
            ),
            (
                if self.statusline_cfg.show_today { "✓ 日费用" } else { "日费用" },
                self.statusline_cfg.show_today,
                60.0_f32,
                ClickAction::ToggleStatuslineToday,
            ),
        ];
        for (lbl, active, cw, act) in metric_chips {
            let cr = rect_f(ox, opt_y, cw, opt_h);
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&cr, mx, my)).unwrap_or(false);
            let (bg, bd, fg) = if active {
                (theme.accent_soft, with_alpha(theme.accent, 0.72), theme.accent)
            } else if hov {
                (theme.hover, theme.border, theme.text)
            } else {
                (theme.surface_subtle, theme.border, theme.muted)
            };
            fill_round_rect(rt, cr, 5.0, bg);
            stroke_round_rect(rt, cr, 5.0, bd, 0.85);
            draw_text(rt, lbl, &fonts.ui_small_center, cr, fg);
            self.hit_boxes.push(HitBox { rect: cr, action: act });
            ox += cw + 6.0;
        }
        let style_desc = match self.statusline_cfg.style {
            StatuslineStyle::Pill => "比例填充胶囊 · 双色底直观醒目",
            StatuslineStyle::Bar => "无底色 1/8 刻度条 · 清爽原生",
            StatuslineStyle::Compact => "极窄纯文字 · 仅占约 32 列",
        };
        let desc_w = (inner_r - ox - 8.0).max(60.0);
        draw_text(
            rt,
            style_desc,
            &fonts.ui_small_right,
            rect_f(ox + 8.0, opt_y + 2.0, desc_w, 17.0),
            theme.muted,
        );

        // Live WYSIWYG terminal statusline preview bar.
        let prev_r = rect_f(inner_l, edit_c.top + 149.0, inner_r - inner_l, 33.0);
        self.draw_statusline_preview_bar(factories, rt, fonts, prev_r, snapshot, now_local);

        let bpath = if self.privacy_mode {
            "./budget.json".to_string()
        } else {
            snapshot
                .budget_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "budget.json".to_string())
        };
        draw_text(
            rt,
            &format!(
                "每日/每周美元预算汇总全部 Agent（保存至 {}）· agy 配额提醒 ≤{:.0}% / ≤{:.0}% · Tab 切框 / Enter 保存",
                bpath, snapshot.budget.quota_warn_rem_pct, snapshot.budget.quota_crit_rem_pct
            ),
            &fonts.ui_micro,
            rect_f(inner_l, edit_c.top + 187.0, inner_r - inner_l, 15.0),
            theme.muted,
        );

        let tbl_r = rect_f(body.left, edit_c.bottom + 12.0, bw, (body.bottom - edit_c.bottom - 12.0).max(110.0));
        let mut rows: Vec<Vec<String>> = Vec::new();

        // 1) Official provider quota buckets (Antigravity `/statusline`, Codex `rate_limits`, etc.)
        let fallback_agy: Vec<ProviderQuotaSnapshot> = if snapshot.quota_providers.is_empty() {
            snapshot
                .statusline
                .as_ref()
                .filter(|s| !s.buckets.is_empty())
                .map(|s| vec![s.to_provider_snapshot()])
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let providers: &[ProviderQuotaSnapshot] = if !snapshot.quota_providers.is_empty() {
            &snapshot.quota_providers
        } else {
            &fallback_agy
        };
        for ps in providers {
            let prov = ps.provenance(now_utc);
            if prov == QuotaProvenance::LocalEstimate {
                continue;
            }
            let p_hint = if ps.provider == QuotaProviderKind::Antigravity {
                model_hint
            } else {
                None
            };
            for b in ps.prioritized_active_buckets(p_hint, now_utc) {
                let rem_s = match (b.effective_remaining_pct(), b.remaining_pct(), b.is_projected()) {
                    (Some(eff), Some(off), true) => format!("~{:.0}% (官{:.0}%)", eff, off),
                    (Some(eff), _, _) => format!("剩 {:.0}%", eff),
                    _ => "-".into(),
                };
                let used_s = match (b.effective_used_pct(), b.is_projected()) {
                    (Some(p), true) => format!("已用 ~{:.0}%", p),
                    (Some(p), false) => format!("已用 {:.0}%", p),
                    _ => "-".into(),
                };
                let reset_s = b
                    .live_remaining_secs(ps.captured_at_utc, now_utc)
                    .map(|s| format!("{}后重置", fmt_countdown(s)))
                    .unwrap_or_else(|| "-".into());
                let st_s = match b
                    .effective_remaining_pct()
                    .map(|p| snapshot.budget.classify_quota_remaining(p))
                {
                    Some(AlertSeverity::Critical) => "临界",
                    Some(AlertSeverity::Warn) => "预警",
                    Some(AlertSeverity::Normal) => "正常",
                    None => "-",
                };
                let base_prov = if b.is_projected() {
                    QuotaProvenance::OfficialProjected.label_cn()
                } else if prov == QuotaProvenance::OfficialProjected {
                    QuotaProvenance::OfficialLive.label_cn()
                } else {
                    prov.label_cn()
                };
                let row_prov = if ps.provider == QuotaProviderKind::Antigravity {
                    base_prov.to_string()
                } else {
                    format!("{base_prov} · {}", ps.provider.label_short())
                };
                rows.push(vec![
                    b.label.clone(),
                    row_prov,
                    rem_s,
                    used_s,
                    reset_s,
                    st_s.to_string(),
                ]);
            }
        }

        // 2) Daily & Weekly USD budget utilization (always visible so user can benchmark caps against real spend)
        let today_date = now_local.date_naive();
        let today_key = today_date.format("%Y-%m-%d").to_string();
        let week_key = iso_week_key(today_date);
        let today_c = snapshot.agg.by_day.get(&today_key).copied().unwrap_or_default();
        let week_c = snapshot.agg.by_week.get(&week_key).copied().unwrap_or_default();

        for (label, period, counts, cap) in [
            ("今日预算", today_key.clone(), today_c, snapshot.budget.daily_usd),
            ("本周预算", week_key.clone(), week_c, snapshot.budget.weekly_usd),
        ] {
            let spent = counts.cost.total_usd();
            let spent_s = format!(
                "{} ({})",
                fmt_cost(&counts.cost, counts.calls, human),
                fmt_num(counts.total_tokens(), human)
            );
            let (cap_s, pct_s, st_s) = if cap > 0.0 {
                let pct = (spent / cap) * 100.0;
                let sev = snapshot.budget.classify_usage_pct(pct);
                let st = match sev {
                    AlertSeverity::Critical => "临界",
                    AlertSeverity::Warn => "预警",
                    AlertSeverity::Normal => "正常",
                };
                (format!("${:.2}", cap), format!("{:.1}%", pct), st)
            } else {
                ("未限制".to_string(), "-".to_string(), "未设限")
            };
            rows.push(vec![
                format!("{label} ({period})"),
                "本地汇总 (全源)".to_string(),
                spent_s,
                cap_s,
                pct_s,
                st_s.to_string(),
            ]);
        }

        self.draw_table_virtual(
            rt,
            fonts,
            theme,
            tbl_r,
            &[
                ("配额 / 预算项", 0.28, false),
                ("来源", 0.14, false),
                ("当前状态 / 消耗", 0.22, true),
                ("已用 / 上限", 0.14, true),
                ("重置 / 进度", 0.13, true),
                ("状态", 0.09, true),
            ],
            rows.len(),
            None,
            None,
            |i, cells| {
                cells.extend(std::mem::take(&mut rows[i]));
                None
            },
        );
    }

    /// Renders a live WYSIWYG preview of how `agy-statusline.exe` looks in the terminal under the
    /// active `StatuslineStyle` (`Pill` / `Bar` / `Compact`) and metric toggles.
    fn draw_statusline_preview_bar(
        &self,
        factories: &D2DFactories,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        prev_r: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        now_local: DateTime<Local>,
    ) {
        let term_bg = crate::d2d::rgb(18, 21, 28);
        let term_bd = crate::d2d::rgb(46, 53, 66);
        let col_chrome = crate::d2d::rgb(132, 138, 148);
        let col_auto = crate::d2d::rgb(234, 179, 8);
        let col_sep = crate::d2d::rgb(88, 100, 118);
        let col_bright = crate::d2d::rgb(232, 238, 246);
        let col_muted = crate::d2d::rgb(148, 163, 184);
        let col_good = crate::d2d::rgb(52, 211, 153);
        let col_info = crate::d2d::rgb(56, 189, 248);
        let col_warn = crate::d2d::rgb(251, 191, 36);
        let col_danger = crate::d2d::rgb(248, 113, 113);
        let col_track = crate::d2d::rgb(36, 41, 52);

        fill_round_rect(rt, prev_r, 6.5, term_bg);
        stroke_round_rect(rt, prev_r, 6.5, term_bd, 0.9);

        let today_key = now_local.date_naive().format("%Y-%m-%d").to_string();
        let today_c = snapshot.agg.by_day.get(&today_key).copied().unwrap_or_default();

        let tps_val = 42.3_f64;
        let cache_hit = if today_c.total_input() > 0 {
            today_c.cache_hit_rate()
        } else {
            94.0
        };
        let sl = snapshot.statusline.as_ref();
        let model_hint = snapshot.active_antigravity_model_hint();
        let ctx_pct = sl.and_then(|s| s.context_used_pct).unwrap_or(36.0).clamp(0.0, 100.0);
        let (quota_tag, quota_rem, quota_proj) = sl
            .and_then(|s| s.primary_bucket(model_hint))
            .and_then(|picked| {
                let mut tag = picked.compact_tag();
                if tag == "Q" && !picked.label.trim().is_empty() {
                    tag = picked.label.trim().chars().take(4).collect();
                }
                Some((
                    tag,
                    picked.effective_remaining_pct()?.clamp(0.0, 100.0),
                    picked.is_projected(),
                ))
            })
            .unwrap_or_else(|| ("G5h".to_string(), 74.0, false));
        let quota_prefix = if quota_proj { "~" } else { "" };
        let usd_val = if today_c.calls > 0 && today_c.cost.total_usd() > 0.004 {
            today_c.cost.total_usd()
        } else {
            sl.and_then(|s| s.official_cost_usd)
                .filter(|&u| u > 0.004)
                .unwrap_or(2.35)
        };
        let model_short = sl
            .map(|s| preview_short_model(&s.model_display))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "Gemini 3.1 Pro".to_string());

        let cfg = self.statusline_cfg;
        let style = cfg.style;
        let compact = style == StatuslineStyle::Compact;

        enum PreviewPart {
            Dot(D2D1_COLOR_F),
            Text { text: String, col: D2D1_COLOR_F, w: f32 },
            PropPill { label: String, pct: f64, fill: D2D1_COLOR_F, w: f32 },
            MiniBar { label: String, pct: f64, pct_txt: String, fill: D2D1_COLOR_F, lbl_w: f32, bar_w: f32, pct_w: f32 },
            Gap(f32),
        }

        let m_w = |s: &str| factories.measure_text_width_uncached(s, &fonts.mono_small).ceil();
        let mut parts: Vec<PreviewPart> = Vec::new();
        parts.push(PreviewPart::Dot(col_good));
        parts.push(PreviewPart::Gap(5.0));

        let push_sep = |parts: &mut Vec<PreviewPart>, sep: &str, pad: f32| {
            if pad > 0.0 {
                parts.push(PreviewPart::Gap(pad));
            }
            parts.push(PreviewPart::Text {
                text: sep.to_string(),
                col: col_sep,
                w: m_w(sep),
            });
            if pad > 0.0 {
                parts.push(PreviewPart::Gap(pad));
            }
        };

        let mut had_item = false;
        if cfg.show_tps {
            let txt = if compact {
                format!("{:.0}t/s", tps_val)
            } else {
                format!("{:.1}t/s", tps_val)
            };
            parts.push(PreviewPart::Text {
                w: m_w(&txt),
                text: txt,
                col: col_bright,
            });
            had_item = true;
        }
        if cfg.show_cache_hit {
            if had_item {
                match style {
                    StatuslineStyle::Pill => push_sep(&mut parts, "·", 3.5),
                    StatuslineStyle::Bar => push_sep(&mut parts, "│", 4.5),
                    StatuslineStyle::Compact => push_sep(&mut parts, "·", 1.5),
                }
            }
            let hit_col = if cache_hit >= 85.0 {
                col_good
            } else if cache_hit >= 60.0 {
                col_warn
            } else {
                col_danger
            };
            let txt = if compact {
                format!("{:.0}%", cache_hit)
            } else {
                format!("缓{:.0}%", cache_hit)
            };
            parts.push(PreviewPart::Text {
                w: m_w(&txt),
                text: txt,
                col: hit_col,
            });
            had_item = true;
        }

        // Context + primary quota gauges.
        match style {
            StatuslineStyle::Pill => {
                if had_item {
                    parts.push(PreviewPart::Gap(9.0));
                }
                let ctx_fill = if ctx_pct >= 80.0 {
                    crate::d2d::rgb(128, 42, 48)
                } else if ctx_pct >= 55.0 {
                    crate::d2d::rgb(122, 86, 20)
                } else {
                    crate::d2d::rgb(34, 74, 132)
                };
                let ctx_lbl = format!("Ctx {:.0}%", ctx_pct);
                let ctx_w = (factories.measure_text_width_uncached(&ctx_lbl, &fonts.mono_small_center) + 14.0).max(58.0);
                parts.push(PreviewPart::PropPill {
                    label: ctx_lbl,
                    pct: ctx_pct,
                    fill: ctx_fill,
                    w: ctx_w,
                });
                parts.push(PreviewPart::Gap(6.0));
                let q_fill = if quota_rem <= 10.0 {
                    crate::d2d::rgb(128, 42, 48)
                } else if quota_rem <= 25.0 {
                    crate::d2d::rgb(122, 86, 20)
                } else {
                    crate::d2d::rgb(24, 98, 68)
                };
                let q_lbl = format!("{} {}{:.0}%", quota_tag, quota_prefix, quota_rem);
                let q_w = (factories.measure_text_width_uncached(&q_lbl, &fonts.mono_small_center) + 14.0).max(58.0);
                parts.push(PreviewPart::PropPill {
                    label: q_lbl,
                    pct: quota_rem,
                    fill: q_fill,
                    w: q_w,
                });
                had_item = true;
            }
            StatuslineStyle::Bar => {
                if had_item {
                    push_sep(&mut parts, "│", 4.5);
                }
                let ctx_col = if ctx_pct >= 80.0 {
                    col_danger
                } else if ctx_pct >= 55.0 {
                    col_warn
                } else {
                    col_info
                };
                let ctx_pct_txt = format!("{:.0}%", ctx_pct);
                parts.push(PreviewPart::MiniBar {
                    lbl_w: m_w("Ctx"),
                    label: "Ctx".to_string(),
                    pct: ctx_pct,
                    pct_w: m_w(&ctx_pct_txt),
                    pct_txt: ctx_pct_txt,
                    fill: ctx_col,
                    bar_w: 28.0,
                });
                push_sep(&mut parts, "│", 4.5);
                let q_col = if quota_rem <= 10.0 {
                    col_danger
                } else if quota_rem <= 25.0 {
                    col_warn
                } else {
                    col_good
                };
                let q_pct_txt = format!("{}{:.0}%", quota_prefix, quota_rem);
                parts.push(PreviewPart::MiniBar {
                    lbl_w: m_w(&quota_tag),
                    label: quota_tag.clone(),
                    pct: quota_rem,
                    pct_w: m_w(&q_pct_txt),
                    pct_txt: q_pct_txt,
                    fill: q_col,
                    bar_w: 28.0,
                });
                had_item = true;
            }
            StatuslineStyle::Compact => {
                if had_item {
                    push_sep(&mut parts, "·", 1.5);
                }
                let ctx_col = if ctx_pct >= 80.0 {
                    col_danger
                } else if ctx_pct >= 55.0 {
                    col_warn
                } else {
                    col_info
                };
                let c_txt = format!("C{:.0}%", ctx_pct);
                parts.push(PreviewPart::Text {
                    w: m_w(&c_txt),
                    text: c_txt,
                    col: ctx_col,
                });
                push_sep(&mut parts, "·", 1.5);
                let q_col = if quota_rem <= 10.0 {
                    col_danger
                } else if quota_rem <= 25.0 {
                    col_warn
                } else {
                    col_good
                };
                let q_txt = format!("{}{}{:.0}%", quota_tag, quota_prefix, quota_rem);
                parts.push(PreviewPart::Text {
                    w: m_w(&q_txt),
                    text: q_txt,
                    col: q_col,
                });
                had_item = true;
            }
        }

        if cfg.show_today {
            if had_item {
                match style {
                    StatuslineStyle::Pill => parts.push(PreviewPart::Gap(9.0)),
                    StatuslineStyle::Bar => push_sep(&mut parts, "│", 4.5),
                    StatuslineStyle::Compact => push_sep(&mut parts, "·", 1.5),
                }
            }
            let usd_txt = if compact {
                if usd_val >= 100.0 {
                    format!("日${:.0}", usd_val)
                } else {
                    format!("日${:.1}", usd_val)
                }
            } else {
                format!("日${:.2}", usd_val)
            };
            parts.push(PreviewPart::Text {
                w: m_w(&usd_txt),
                text: usd_txt,
                col: col_muted,
            });
        }

        let center_w: f32 = parts
            .iter()
            .map(|p| match p {
                PreviewPart::Dot(_) => 6.0,
                PreviewPart::Text { w, .. } => *w,
                PreviewPart::PropPill { w, .. } => *w,
                PreviewPart::MiniBar { lbl_w, bar_w, pct_w, .. } => lbl_w + 4.0 + bar_w + 4.0 + pct_w,
                PreviewPart::Gap(g) => *g,
            })
            .sum();

        let prev_w = prev_r.right - prev_r.left;
        let pad_x = 12.0;
        let left_chrome = "? for shortcuts";
        let left_w = m_w(left_chrome);
        let right_auto = "auto";
        let right_tail = format!(" · {model_short}");
        let right_auto_w = m_w(right_auto);
        let right_tail_w = m_w(&right_tail);
        let right_w = right_auto_w + right_tail_w;

        let show_both = left_w + center_w + right_w + pad_x * 2.0 + 28.0 <= prev_w;
        let show_left = show_both || (left_w + center_w + pad_x * 2.0 + 16.0 <= prev_w);

        let cy = (prev_r.top + prev_r.bottom) * 0.5;
        let text_r_y = prev_r.top + 6.0;
        let text_r_h = prev_r.bottom - prev_r.top - 12.0;

        if show_left {
            draw_text(
                rt,
                left_chrome,
                &fonts.mono_small,
                rect_f(prev_r.left + pad_x, text_r_y, left_w + 4.0, text_r_h),
                col_chrome,
            );
        }
        if show_both {
            let rx = prev_r.right - pad_x - right_w;
            draw_text(
                rt,
                right_auto,
                &fonts.mono_small,
                rect_f(rx, text_r_y, right_auto_w + 2.0, text_r_h),
                col_auto,
            );
            draw_text(
                rt,
                &right_tail,
                &fonts.mono_small,
                rect_f(rx + right_auto_w, text_r_y, right_tail_w + 4.0, text_r_h),
                col_chrome,
            );
        }

        let min_cx = if show_left {
            prev_r.left + pad_x + left_w + 10.0
        } else {
            prev_r.left + pad_x
        };
        let max_cx = if show_both {
            (prev_r.right - pad_x - right_w - 10.0 - center_w).max(min_cx)
        } else {
            (prev_r.right - pad_x - center_w).max(min_cx)
        };
        let mut x = (prev_r.left + (prev_w - center_w) * 0.5).clamp(min_cx, max_cx);

        for part in parts {
            match part {
                PreviewPart::Dot(col) => {
                    fill_circle(rt, x + 3.0, cy, 3.0, col);
                    x += 6.0;
                }
                PreviewPart::Gap(g) => {
                    x += g;
                }
                PreviewPart::Text { text, col, w } => {
                    draw_text(rt, &text, &fonts.mono_small, rect_f(x, text_r_y, w + 2.0, text_r_h), col);
                    x += w;
                }
                PreviewPart::PropPill { label, pct, fill, w } => {
                    let pr = rect_f(x, cy - 10.0, w, 20.0);
                    fill_round_rect(rt, pr, 4.0, col_track);
                    let fw = (w * (pct as f32 / 100.0)).clamp(0.0, w);
                    if fw > 0.5 {
                        let clip = rect_f(pr.left, pr.top, fw, pr.bottom - pr.top);
                        unsafe {
                            rt.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
                        }
                        fill_round_rect(rt, pr, 4.0, fill);
                        unsafe {
                            rt.PopAxisAlignedClip();
                        }
                    }
                    draw_text(rt, &label, &fonts.mono_small_center, pr, col_bright);
                    x += w;
                }
                PreviewPart::MiniBar {
                    label,
                    pct,
                    pct_txt,
                    fill,
                    lbl_w,
                    bar_w,
                    pct_w,
                } => {
                    draw_text(rt, &label, &fonts.mono_small, rect_f(x, text_r_y, lbl_w + 2.0, text_r_h), col_muted);
                    let bx = x + lbl_w + 4.0;
                    let br = rect_f(bx, cy - 3.0, bar_w, 6.0);
                    fill_round_rect(rt, br, 1.5, col_track);
                    let fw = (bar_w * (pct as f32 / 100.0)).clamp(0.0, bar_w);
                    if fw > 0.5 {
                        fill_round_rect(rt, rect_f(bx, cy - 3.0, fw, 6.0), 1.5, fill);
                    }
                    draw_text(
                        rt,
                        &pct_txt,
                        &fonts.mono_small,
                        rect_f(bx + bar_w + 4.0, text_r_y, pct_w + 2.0, text_r_h),
                        col_bright,
                    );
                    x += lbl_w + 4.0 + bar_w + 4.0 + pct_w;
                }
            }
        }
    }

}
