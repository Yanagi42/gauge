//! Tab 2 (Daily Analytics + 20-week Heatmap) & Tab 3 (Weekly / Monthly Aggregation).

use chrono::{DateTime, Datelike, Local, NaiveDate};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;

use crate::d2d::{
    draw_activity_heatmap, draw_editorial_bars, draw_text, fill_round_rect, hit_rect, rect_f,
    stroke_round_rect, with_alpha, BarItem, DashFonts, HeatmapDay, Theme,
};
use crate::pricing::{fmt_cost, fmt_usd, fmt_usd_compact, fmt_usd_precise};
use crate::stats::{
    fmt_commas, fmt_compact, fmt_num, iso_week_range_label, weekday_cn, ScanSnapshot, TokenCounts,
};

use super::super::filter::SessionFilter;
use super::super::types::{ClickAction, DailyViewMode, DiscretePlot, HitBox, WeeklyMode};
use super::super::DashboardView;

impl DashboardView {
    // ---------- Tab 2: Direct Daily Analytics ----------

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_daily_tab(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        body: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        human: bool,
        now_local: DateTime<Local>,
    ) {
        let bw = body.right - body.left;
        let bh = body.bottom - body.top;
        let chart_h = (bh * 0.50).clamp(190.0, 275.0);
        let chart_c = rect_f(body.left, body.top, bw, chart_h);
        fill_round_rect(rt, chart_c, 10.0, theme.surface);
        stroke_round_rect(rt, chart_c, 10.0, theme.border, 1.0);

        let mut dx = chart_c.left + 14.0;
        for (mode, lbl, dw) in [
            (DailyViewMode::Bars, "按天柱图", 64.0),
            (DailyViewMode::Heatmap, "活跃热力图", 74.0),
        ] {
            let r = rect_f(dx, chart_c.top + 9.0, dw, 22.0);
            let act = self.daily_view == mode;
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r, mx, my)).unwrap_or(false);
            if act {
                fill_round_rect(rt, r, 6.0, theme.hover);
            } else if hov {
                fill_round_rect(rt, r, 6.0, with_alpha(theme.text, 0.04));
            }
            draw_text(rt, lbl, &fonts.ui_small_center, r, if act { theme.text } else if hov { theme.sub } else { theme.muted });
            self.hit_boxes.push(HitBox { rect: r, action: ClickAction::SelectDailyView(mode) });
            dx += dw + 4.0;
        }
        if self.daily_view == DailyViewMode::Bars {
            self.draw_chart_legend_and_toggle(rt, fonts, theme, chart_c);
        } else {
            draw_text(
                rt,
                if self.cost_mode { "近 20 周每日估算费用热度" } else { "近 20 周每日 Token 热度" },
                &fonts.ui_small_right,
                rect_f(chart_c.right - 190.0, chart_c.top + 11.0, 174.0, 18.0),
                theme.muted,
            );
        }

        let plot = rect_f(chart_c.left + 12.0, chart_c.top + 40.0, bw - 24.0, chart_h - 48.0);
        let tbl_r = rect_f(body.left, chart_c.bottom + 12.0, bw, (body.bottom - chart_c.bottom - 12.0).max(110.0));

        let days_asc: Vec<(&String, &TokenCounts)> = snapshot.agg.by_day.iter().collect();
        let today = now_local.date_naive();

        if self.daily_view == DailyViewMode::Heatmap {
            let n_weeks: usize = 20;
            let wd_today = today.weekday().num_days_from_monday() as i64;
            let end_sun = today + chrono::Duration::days(6 - wd_today);
            let start_mon = end_sun - chrono::Duration::days((n_weeks as i64) * 7 - 1);
            let mut h_days = Vec::with_capacity(n_weeks * 7);
            let mut h_meta: Vec<(NaiveDate, TokenCounts)> = Vec::with_capacity(n_weeks * 7);
            let mut prev_month = 0u32;
            let mut ymd_buf = [0u8; 10];
            for offset in 0..(n_weeks * 7) {
                let d = start_mon + chrono::Duration::days(offset as i64);
                if d > today {
                    continue;
                }
                let y = d.year().unsigned_abs();
                let m = d.month();
                let day_num = d.day();
                ymd_buf[0] = b'0' + ((y / 1000) % 10) as u8;
                ymd_buf[1] = b'0' + ((y / 100) % 10) as u8;
                ymd_buf[2] = b'0' + ((y / 10) % 10) as u8;
                ymd_buf[3] = b'0' + (y % 10) as u8;
                ymd_buf[4] = b'-';
                ymd_buf[5] = b'0' + (m / 10) as u8;
                ymd_buf[6] = b'0' + (m % 10) as u8;
                ymd_buf[7] = b'-';
                ymd_buf[8] = b'0' + (day_num / 10) as u8;
                ymd_buf[9] = b'0' + (day_num % 10) as u8;
                let k_str = std::str::from_utf8(&ymd_buf).unwrap_or("");
                let c = snapshot.agg.by_day.get(k_str).copied().unwrap_or_default();
                let val = if self.cost_mode {
                    c.cost.total_usd()
                } else {
                    c.total_tokens() as f64
                };
                let month_label = if m != prev_month && d.weekday() == chrono::Weekday::Mon {
                    prev_month = m;
                    Some(format!("{m}月"))
                } else if offset == 0 {
                    prev_month = m;
                    Some(format!("{m}月"))
                } else {
                    None
                };
                h_meta.push((d, c));
                h_days.push(HeatmapDay {
                    date_key: if c.calls > 0 { k_str.to_string() } else { String::new() },
                    weekday_idx: d.weekday().num_days_from_monday() as usize,
                    week_col: offset / 7,
                    month_label,
                    value: val,
                    calls: c.calls,
                });
            }
            let (cells, geom) = draw_activity_heatmap(
                rt,
                fonts,
                theme,
                plot,
                n_weeks,
                &h_days,
                self.mouse_dip,
                |idx| {
                    let (d, c) = h_meta[idx];
                    let k = d.format("%Y-%m-%d");
                    if c.calls > 0 {
                        vec![
                            format!("{} ({}) · {} 次调用", k, weekday_cn(d), c.calls),
                            format!("总计   : {}", fmt_commas(c.total_tokens())),
                            format!("估算费 : {} (省 {})", fmt_cost(&c.cost, c.calls, false), fmt_usd_compact(c.cost.cache_saved_usd)),
                            format!("命中率 : {:.1}%  |  峰值Ctx: {}", c.cache_hit_rate(), fmt_compact(c.peak_context)),
                        ]
                    } else {
                        vec![format!("{} ({}) · 无使用记录", k, weekday_cn(d))]
                    }
                },
            );
            if let Some(g) = geom {
                self.discrete_plots.push(DiscretePlot::Heatmap(g));
            }
            for (rect, day_key) in cells {
                self.hit_boxes.push(HitBox {
                    rect,
                    action: ClickAction::FilterSessions(SessionFilter::Date(day_key)),
                });
            }
        } else {
            let chart_days: Vec<(String, TokenCounts)> = if days_asc.len() < 7 && !days_asc.is_empty() {
                (0..7u64)
                    .rev()
                    .filter_map(|off| today.checked_sub_days(chrono::Days::new(off)))
                    .map(|d| {
                        let k = d.format("%Y-%m-%d").to_string();
                        (k.clone(), snapshot.agg.by_day.get(&k).copied().unwrap_or_default())
                    })
                    .collect()
            } else {
                let s = days_asc.len().saturating_sub(30);
                days_asc[s..].iter().map(|(k, c)| ((*k).clone(), **c)).collect()
            };
            let bars: Vec<BarItem> = chart_days
                .iter()
                .map(|(day, c)| {
                    let lbl = if day.len() >= 10 { day[5..].to_string() } else { day.clone() };
                    self.make_bar(lbl, c, false)
                })
                .collect();
            let cost_mode = self.cost_mode;
            let (day_slots, inner) = draw_editorial_bars(
                rt,
                fonts,
                theme,
                plot,
                &bars,
                self.fresh_only,
                self.bar_unit(),
                self.mouse_dip,
                "暂无按天数据",
                true,
                |idx| {
                    let (day, c) = &chart_days[idx];
                    if cost_mode {
                        vec![
                            format!("{} · {} 次调用", day, c.calls),
                            format!("估算费用: {} (省 {})", fmt_cost(&c.cost, c.calls, false), fmt_usd_compact(c.cost.cache_saved_usd)),
                            format!("新输入  : {} ({})", fmt_usd_precise(c.cost.input_plus_write_usd()), fmt_compact(c.input_tokens)),
                            format!("缓存读  : {} ({:.1}%)", fmt_usd_precise(c.cost.cache_read_usd), c.cache_hit_rate()),
                            format!("输出    : {} ({})", fmt_usd_precise(c.cost.output_usd), fmt_compact(c.output_tokens)),
                            format!("总Token : {}", fmt_commas(c.total_tokens())),
                        ]
                    } else {
                        vec![
                            format!("{} · {} 次调用", day, c.calls),
                            format!("总计   : {}", fmt_commas(c.total_tokens())),
                            format!("估算费 : {}", fmt_cost(&c.cost, c.calls, false)),
                            format!("新输入 : {}", fmt_commas(c.input_tokens)),
                            format!("缓存读 : {} ({:.1}%)", fmt_commas(c.cache_read_tokens), c.cache_hit_rate()),
                            format!("输出   : {}", fmt_commas(c.output_tokens)),
                            format!("峰值Ctx: {}", fmt_commas(c.peak_context)),
                        ]
                    }
                },
            );
            if let Some(p) = inner {
                self.discrete_plots.push(DiscretePlot::VerticalBars {
                    plot: p,
                    n: bars.len(),
                });
            }
            for (rect, (day, c)) in day_slots.into_iter().zip(chart_days.iter()) {
                if c.calls > 0 {
                    self.hit_boxes.push(HitBox {
                        rect,
                        action: ClickAction::FilterSessions(SessionFilter::Date(day.clone())),
                    });
                }
            }
        }

        let cols: &[(&str, f32, bool)] = if self.cost_mode {
            &[
                ("日期", 0.11, false),
                ("星期", 0.055, false),
                ("调用", 0.055, true),
                ("估算总费", 0.12, true),
                ("新入费用", 0.11, true),
                ("输出费用", 0.10, true),
                ("缓存费用", 0.10, true),
                ("缓存已省", 0.11, true),
                ("命中率", 0.10, true),
                ("总 Token", 0.14, true),
            ]
        } else {
            &[
                ("日期", 0.12, false),
                ("星期", 0.06, false),
                ("调用", 0.06, true),
                ("总 Token", 0.14, true),
                ("新输入", 0.13, true),
                ("输出", 0.11, true),
                ("缓存读", 0.13, true),
                ("命中率", 0.11, true),
                ("估算费用", 0.14, true),
            ]
        };
        let cost_mode = self.cost_mode;
        let total_days = days_asc.len();
        self.draw_table_virtual(rt, fonts, theme, tbl_r, cols, total_days, None, None, |abs_idx, cells| {
            let (day, c) = days_asc[total_days - 1 - abs_idx];
            let wd = NaiveDate::parse_from_str(day, "%Y-%m-%d").map(weekday_cn).unwrap_or("-");
            if cost_mode {
                cells.extend([
                    day.clone(),
                    wd.into(),
                    c.calls.to_string(),
                    fmt_cost(&c.cost, c.calls, human),
                    fmt_usd(c.cost.input_plus_write_usd(), human),
                    fmt_usd(c.cost.output_usd, human),
                    fmt_usd(c.cost.cache_read_usd, human),
                    fmt_usd(c.cost.cache_saved_usd, human),
                    format!("{:.1}%", c.cache_hit_rate()),
                    fmt_num(c.total_tokens(), human),
                ]);
            } else {
                cells.extend([
                    day.clone(),
                    wd.into(),
                    c.calls.to_string(),
                    fmt_num(c.total_tokens(), human),
                    fmt_num(c.input_tokens + c.cache_write_tokens, human),
                    fmt_num(c.output_tokens, human),
                    fmt_num(c.cache_read_tokens, human),
                    format!("{:.1}%", c.cache_hit_rate()),
                    fmt_cost(&c.cost, c.calls, human),
                ]);
            }
            Some(ClickAction::FilterSessions(SessionFilter::Date(day.clone())))
        });
    }

    // ---------- Tab 3: Direct ISO Weekly (with quiet Monthly sub-toggle) ----------

    pub(in crate::dashboard) fn draw_weekly_tab(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        body: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        human: bool,
    ) {
        let bw = body.right - body.left;
        let bh = body.bottom - body.top;
        let chart_h = (bh * 0.50).clamp(190.0, 275.0);
        let chart_c = rect_f(body.left, body.top, bw, chart_h);
        fill_round_rect(rt, chart_c, 10.0, theme.surface);
        stroke_round_rect(rt, chart_c, 10.0, theme.border, 1.0);

        // Quiet Weekly / Monthly sub-toggle inside card header
        let mut gx = chart_c.left + 14.0;
        for (mode, lbl, gw) in [
            (WeeklyMode::Weekly, "按周 (ISO)", 76.0),
            (WeeklyMode::Monthly, "按月", 46.0),
        ] {
            let r = rect_f(gx, chart_c.top + 9.0, gw, 22.0);
            let act = self.weekly_mode == mode;
            if act {
                fill_round_rect(rt, r, 6.0, theme.hover);
            }
            draw_text(rt, lbl, &fonts.ui_small_center, r, if act { theme.text } else { theme.muted });
            self.hit_boxes.push(HitBox { rect: r, action: ClickAction::SelectWeeklyMode(mode) });
            gx += gw + 4.0;
        }
        self.draw_chart_legend_and_toggle(rt, fonts, theme, chart_c);

        let plot = rect_f(chart_c.left + 12.0, chart_c.top + 40.0, bw - 24.0, chart_h - 48.0);
        let tbl_r = rect_f(body.left, chart_c.bottom + 12.0, bw, (body.bottom - chart_c.bottom - 12.0).max(110.0));

        match self.weekly_mode {
            WeeklyMode::Weekly => {
                let weeks_asc: Vec<(&String, &TokenCounts)> = snapshot.agg.by_week.iter().collect();
                let cost_mode = self.cost_mode;
                let wow_at = |asc_idx: usize| -> String {
                    if asc_idx == 0 {
                        return "-".into();
                    }
                    let prev_c = weeks_asc[asc_idx - 1].1;
                    let cur_c = weeks_asc[asc_idx].1;
                    let prev_v = if cost_mode { prev_c.cost.total_usd() } else { prev_c.total_tokens() as f64 };
                    let cur_v = if cost_mode { cur_c.cost.total_usd() } else { cur_c.total_tokens() as f64 };
                    if prev_v > 0.0 {
                        format!("{:+.1}%", ((cur_v - prev_v) / prev_v) * 100.0)
                    } else {
                        "-".into()
                    }
                };
                let start = weeks_asc.len().saturating_sub(16);
                let bars: Vec<BarItem> = weeks_asc[start..]
                    .iter()
                    .map(|(wk, c)| {
                        let lbl = wk.split('-').last().unwrap_or(wk).to_string();
                        self.make_bar(lbl, c, false)
                    })
                    .collect();
                let (wk_slots, inner) = draw_editorial_bars(
                    rt,
                    fonts,
                    theme,
                    plot,
                    &bars,
                    self.fresh_only,
                    self.bar_unit(),
                    self.mouse_dip,
                    "暂无按周数据",
                    true,
                    |rel_idx| {
                        let asc_idx = start + rel_idx;
                        let (wk, c) = weeks_asc[asc_idx];
                        let ad = snapshot.agg.week_active_days.get(wk).copied().unwrap_or(1).max(1) as u64;
                        let w_str = wow_at(asc_idx);
                        if cost_mode {
                            vec![
                                format!("{} ({})", wk, iso_week_range_label(wk)),
                                format!("估算费用: {} (环比 {})", fmt_cost(&c.cost, c.calls, false), w_str),
                                format!("日均费用: {} ({} 活跃天)", fmt_usd_compact(c.cost.total_usd() / ad as f64), ad),
                                format!("新输入  : {}  |  输出: {}", fmt_usd_precise(c.cost.input_plus_write_usd()), fmt_usd_precise(c.cost.output_usd)),
                                format!("缓存读  : {} (省 {})", fmt_usd_precise(c.cost.cache_read_usd), fmt_usd_compact(c.cost.cache_saved_usd)),
                                format!("总Token : {}", fmt_commas(c.total_tokens())),
                            ]
                        } else {
                            vec![
                                format!("{} ({})", wk, iso_week_range_label(wk)),
                                format!("总计   : {} (环比 {})", fmt_commas(c.total_tokens()), w_str),
                                format!("估算费 : {} (省 {})", fmt_cost(&c.cost, c.calls, false), fmt_usd_compact(c.cost.cache_saved_usd)),
                                format!("日均   : {} ({} 活跃天)", fmt_commas(c.total_tokens() / ad), ad),
                                format!("新输入 : {}", fmt_commas(c.input_tokens)),
                                format!("缓存读 : {} ({:.1}%)", fmt_commas(c.cache_read_tokens), c.cache_hit_rate()),
                                format!("输出   : {}", fmt_commas(c.output_tokens)),
                            ]
                        }
                    },
                );
                if let Some(p) = inner {
                    self.discrete_plots.push(DiscretePlot::VerticalBars {
                        plot: p,
                        n: bars.len(),
                    });
                }
                for (rect, (wk, c)) in wk_slots.into_iter().zip(weeks_asc[start..].iter()) {
                    if c.calls > 0 {
                        self.hit_boxes.push(HitBox {
                            rect,
                            action: ClickAction::FilterSessions(SessionFilter::Week((*wk).clone())),
                        });
                    }
                }

                let cols: &[(&str, f32, bool)] = if self.cost_mode {
                    &[
                        ("ISO 周", 0.09, false),
                        ("周一至周日", 0.095, false),
                        ("活跃", 0.05, true),
                        ("调用", 0.05, true),
                        ("估算总费", 0.105, true),
                        ("日均费用", 0.09, true),
                        ("新入费用", 0.085, true),
                        ("输出费用", 0.085, true),
                        ("缓存已省", 0.085, true),
                        ("命中率", 0.08, true),
                        ("周环比", 0.085, true),
                        ("总 Token", 0.10, true),
                    ]
                } else {
                    &[
                        ("ISO 周", 0.095, false),
                        ("周一至周日", 0.11, false),
                        ("活跃", 0.05, true),
                        ("调用", 0.055, true),
                        ("总 Token", 0.11, true),
                        ("日均", 0.095, true),
                        ("新输入", 0.10, true),
                        ("输出", 0.09, true),
                        ("命中率", 0.09, true),
                        ("周环比", 0.095, true),
                        ("估算费用", 0.11, true),
                    ]
                };
                let total_weeks = weeks_asc.len();
                self.draw_table_virtual(rt, fonts, theme, tbl_r, cols, total_weeks, None, None, |abs_idx, cells| {
                    let asc_idx = total_weeks - 1 - abs_idx;
                    let (wk, c) = weeks_asc[asc_idx];
                    let ad = snapshot.agg.week_active_days.get(wk).copied().unwrap_or(0);
                    let w_str = wow_at(asc_idx);
                    if cost_mode {
                        let avg_usd = if ad > 0 { c.cost.total_usd() / ad as f64 } else { 0.0 };
                        cells.extend([
                            wk.clone(),
                            iso_week_range_label(wk),
                            format!("{}天", ad),
                            c.calls.to_string(),
                            fmt_cost(&c.cost, c.calls, human),
                            fmt_usd(avg_usd, human),
                            fmt_usd(c.cost.input_plus_write_usd(), human),
                            fmt_usd(c.cost.output_usd, human),
                            fmt_usd(c.cost.cache_saved_usd, human),
                            format!("{:.1}%", c.cache_hit_rate()),
                            w_str,
                            fmt_num(c.total_tokens(), human),
                        ]);
                    } else {
                        let avg = if ad > 0 { c.total_tokens() / ad as u64 } else { 0 };
                        cells.extend([
                            wk.clone(),
                            iso_week_range_label(wk),
                            format!("{}天", ad),
                            c.calls.to_string(),
                            fmt_num(c.total_tokens(), human),
                            fmt_num(avg, human),
                            fmt_num(c.input_tokens + c.cache_write_tokens, human),
                            fmt_num(c.output_tokens, human),
                            format!("{:.1}%", c.cache_hit_rate()),
                            w_str,
                            fmt_cost(&c.cost, c.calls, human),
                        ]);
                    }
                    Some(ClickAction::FilterSessions(SessionFilter::Week(wk.clone())))
                });
            }
            WeeklyMode::Monthly => {
                let m_asc: Vec<(&String, &TokenCounts)> = snapshot.agg.by_month.iter().collect();
                let cost_mode = self.cost_mode;
                let bars: Vec<BarItem> = m_asc
                    .iter()
                    .map(|(m, c)| self.make_bar((*m).clone(), c, false))
                    .collect();
                let (_, inner) = draw_editorial_bars(
                    rt,
                    fonts,
                    theme,
                    plot,
                    &bars,
                    self.fresh_only,
                    self.bar_unit(),
                    self.mouse_dip,
                    "暂无按月数据",
                    false,
                    |idx| {
                        let (m, c) = m_asc[idx];
                        if cost_mode {
                            vec![
                                format!("{} · {} 次调用", m, c.calls),
                                format!("估算费用: {} (省 {})", fmt_cost(&c.cost, c.calls, false), fmt_usd_compact(c.cost.cache_saved_usd)),
                                format!("新输入  : {}  |  输出: {}", fmt_usd_precise(c.cost.input_plus_write_usd()), fmt_usd_precise(c.cost.output_usd)),
                                format!("缓存读  : {} ({:.1}%)", fmt_usd_precise(c.cost.cache_read_usd), c.cache_hit_rate()),
                                format!("总Token : {}", fmt_commas(c.total_tokens())),
                            ]
                        } else {
                            vec![
                                format!("{} · {} 次调用", m, c.calls),
                                format!("总计   : {}", fmt_commas(c.total_tokens())),
                                format!("估算费 : {}", fmt_cost(&c.cost, c.calls, false)),
                                format!("新输入 : {}", fmt_commas(c.input_tokens)),
                                format!("缓存读 : {} ({:.1}%)", fmt_commas(c.cache_read_tokens), c.cache_hit_rate()),
                                format!("输出   : {}", fmt_commas(c.output_tokens)),
                            ]
                        }
                    },
                );
                if let Some(p) = inner {
                    self.discrete_plots.push(DiscretePlot::VerticalBars {
                        plot: p,
                        n: bars.len(),
                    });
                }

                let cols: &[(&str, f32, bool)] = if self.cost_mode {
                    &[
                        ("月份", 0.10, false),
                        ("调用", 0.07, true),
                        ("估算总费", 0.13, true),
                        ("新入费用", 0.115, true),
                        ("输出费用", 0.105, true),
                        ("缓存费用", 0.11, true),
                        ("缓存已省", 0.115, true),
                        ("命中率", 0.115, true),
                        ("总 Token", 0.14, true),
                    ]
                } else {
                    &[
                        ("月份", 0.10, false),
                        ("调用", 0.07, true),
                        ("总 Token", 0.13, true),
                        ("新输入", 0.125, true),
                        ("输出", 0.11, true),
                        ("缓存读", 0.125, true),
                        ("命中率", 0.10, true),
                        ("缓存已省", 0.115, true),
                        ("估算费用", 0.125, true),
                    ]
                };
                let total_months = m_asc.len();
                self.draw_table_virtual(rt, fonts, theme, tbl_r, cols, total_months, None, None, |abs_idx, cells| {
                    let (m, c) = m_asc[total_months - 1 - abs_idx];
                    if cost_mode {
                        cells.extend([
                            m.clone(),
                            c.calls.to_string(),
                            fmt_cost(&c.cost, c.calls, human),
                            fmt_usd(c.cost.input_plus_write_usd(), human),
                            fmt_usd(c.cost.output_usd, human),
                            fmt_usd(c.cost.cache_read_usd, human),
                            fmt_usd(c.cost.cache_saved_usd, human),
                            format!("{:.1}%", c.cache_hit_rate()),
                            fmt_num(c.total_tokens(), human),
                        ]);
                    } else {
                        cells.extend([
                            m.clone(),
                            c.calls.to_string(),
                            fmt_num(c.total_tokens(), human),
                            fmt_num(c.input_tokens + c.cache_write_tokens, human),
                            fmt_num(c.output_tokens, human),
                            fmt_num(c.cache_read_tokens, human),
                            format!("{:.1}%", c.cache_hit_rate()),
                            fmt_usd(c.cost.cache_saved_usd, human),
                            fmt_cost(&c.cost, c.calls, human),
                        ]);
                    }
                    None
                });
            }
        }
    }

}
