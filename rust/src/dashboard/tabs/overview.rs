//! Tab 1: Editorial Overview (timeline chart, official quota / weekly compare, 4-way rankings, recent sessions).

use chrono::{DateTime, Local, NaiveDate, Timelike, Utc};
use std::borrow::Cow;
use std::fmt::Write as _;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;

use crate::d2d::{
    draw_editorial_bars, draw_line, draw_pace_bar, draw_text, fill_round_rect, hit_rect, rect_f,
    stroke_round_rect, with_alpha, BarItem, D2DFactories, DashFonts, Theme,
};
use crate::pricing::{fmt_cost, fmt_cost_compact, fmt_usd_compact, fmt_usd_precise};
use crate::quota::{
    fmt_countdown, select_primary_provider_bucket, AlertSeverity, CliStatuslineStatus,
    ProviderQuotaSnapshot, QuotaProvenance, QuotaProviderKind,
};
use crate::stats::{
    fmt_commas, fmt_compact, fmt_duration_short, fmt_num, iso_week_key, iso_week_range_label,
    weekday_cn, AgentFamily, DateScope, ScanSnapshot, TokenCounts,
};

use super::super::filter::SessionFilter;
use super::super::format::{
    fmt_cost_buf, fmt_num_buf, fmt_relative_time_cn, format_source_tag, FmtBuf,
};
use super::super::types::{
    BreakdownMode, ClickAction, DiscretePlot, HitBox, ModelCardMetric, ModelSort, OverviewTopMode,
    Tab,
};
use super::super::widgets::{
    cache_hit_color, draw_session_metric_cells, draw_session_status_dot, session_metric_columns,
    SESSION_METRIC_LABELS,
};
use super::super::DashboardView;

impl DashboardView {
    // ---------- Tab 1: Redesigned 3-Panel Editorial Overview ----------

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_overview_tab(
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
        enum OverviewBarMeta {
            Hour(usize, TokenCounts),
            Day(NaiveDate, String, TokenCounts),
        }

        let gap = 14.0;
        let bw = body.right - body.left;
        let bh = body.bottom - body.top;
        let left_w = ((bw - gap) * 0.59).round();
        let right_w = bw - gap - left_w;
        let top_h = ((bh - gap) * 0.50).round();
        let bot_h = bh - gap - top_h;
        let today = now_local.date_naive();
        let active_agg = self.active_agg(Some(snapshot));

        // 1) Top-Left: Smart Trend Chart (Hourly on Today scope, smart 7..14 day window otherwise)
        let tl = rect_f(body.left, body.top, left_w, top_h);
        fill_round_rect(rt, tl, 10.0, theme.surface);
        stroke_round_rect(rt, tl, 10.0, theme.border, 1.0);

        let (chart_title, bars, bar_meta, bar_days, empty_msg) = if self.scope == DateScope::Today {
            let active_hours: Vec<usize> = active_agg
                .by_hour
                .iter()
                .enumerate()
                .filter_map(|(h, c)| if c.calls > 0 { Some(h) } else { None })
                .collect();
            let mut meta = Vec::new();
            let items: Vec<BarItem> = if let (Some(&first_h), Some(&last_h)) =
                (active_hours.first(), active_hours.last())
            {
                let now_h = (now_local.hour() as usize).min(23);
                let end_h = last_h.max(now_h).min(23);
                let mut start_h = first_h.min(end_h.saturating_sub(7));
                if end_h.saturating_sub(start_h) < 7 {
                    start_h = end_h.saturating_sub(7);
                }
                const HOUR_LABELS: [&str; 24] = [
                    "00h", "01h", "02h", "03h", "04h", "05h", "06h", "07h",
                    "08h", "09h", "10h", "11h", "12h", "13h", "14h", "15h",
                    "16h", "17h", "18h", "19h", "20h", "21h", "22h", "23h",
                ];
                (start_h..=end_h)
                    .map(|h| {
                        let c = active_agg.by_hour[h];
                        meta.push(OverviewBarMeta::Hour(h, c));
                        self.make_bar(HOUR_LABELS[h], &c, false)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let title = if self.cost_mode { "今日分时费用 ($)" } else { "今日分时趋势" };
            (title, items, meta, Vec::new(), "今日暂无用量 · 右上角可切换 7天 / 全部")
        } else {
            let (end_day, n_days): (NaiveDate, u64) = match self.scope {
                DateScope::Days7 => (today, 7),
                DateScope::Custom => {
                    let end = self
                        .custom_until
                        .or_else(|| {
                            active_agg
                                .by_day
                                .keys()
                                .next_back()
                                .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
                        })
                        .unwrap_or(today);
                    let start = self
                        .custom_since
                        .or_else(|| {
                            active_agg
                                .by_day
                                .keys()
                                .next()
                                .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
                        })
                        .unwrap_or(end);
                    let span = ((end - start).num_days() + 1).clamp(1, 14) as u64;
                    (end, span)
                }
                _ => {
                    let earliest = active_agg
                        .by_day
                        .keys()
                        .next()
                        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok());
                    let span = match earliest {
                        Some(d) => ((today - d).num_days() + 1).clamp(7, 14) as u64,
                        None => 7,
                    };
                    (today, span)
                }
            };
            let mut days_keys: Vec<Option<String>> = Vec::with_capacity(n_days as usize);
            let mut meta: Vec<OverviewBarMeta> = Vec::with_capacity(n_days as usize);
            let items: Vec<BarItem> = (0..n_days)
                .rev()
                .filter_map(|off| end_day.checked_sub_days(chrono::Days::new(off)))
                .map(|d| {
                    let k = d.format("%Y-%m-%d").to_string();
                    let c = active_agg.by_day.get(&k).copied().unwrap_or_default();
                    days_keys.push(if c.calls > 0 { Some(k.clone()) } else { None });
                    meta.push(OverviewBarMeta::Day(d, k, c));
                    self.make_bar(d.format("%m/%d").to_string(), &c, false)
                })
                .collect();
            let title = if self.cost_mode {
                if self.scope == DateScope::Days7 { "近 7 天费用趋势 ($)" } else { "每日费用趋势 ($)" }
            } else if self.scope == DateScope::Days7 {
                "近 7 天用量趋势"
            } else {
                "每日用量趋势"
            };
            (title, items, meta, days_keys, "暂无用量数据")
        };

        draw_text(rt, chart_title, &fonts.ui_section, rect_f(tl.left + 16.0, tl.top + 11.0, 146.0, 20.0), theme.text);
        self.draw_chart_legend_and_toggle(rt, fonts, theme, tl);
        let tl_plot = rect_f(tl.left + 10.0, tl.top + 38.0, left_w - 20.0, top_h - 46.0);
        let cost_mode = self.cost_mode;
        let collect_tl_slots = !bar_days.is_empty();
        let (tl_slots, tl_inner) = draw_editorial_bars(
            rt,
            fonts,
            theme,
            tl_plot,
            &bars,
            self.fresh_only,
            self.bar_unit(),
            self.mouse_dip,
            empty_msg,
            collect_tl_slots,
            |idx| match &bar_meta[idx] {
                OverviewBarMeta::Hour(h, c) => {
                    if cost_mode {
                        vec![
                            format!("今日 {:02}:00 - {:02}:59 · {} 次", h, h, c.calls),
                            format!("估算费用: {} (省 {})", fmt_cost(&c.cost, c.calls, false), fmt_usd_compact(c.cost.cache_saved_usd)),
                            format!("新输入  : {} ({})", fmt_usd_precise(c.cost.input_plus_write_usd()), fmt_compact(c.input_tokens)),
                            format!("缓存读  : {} ({:.1}%)", fmt_usd_precise(c.cost.cache_read_usd), c.cache_hit_rate()),
                            format!("输出    : {} ({})", fmt_usd_precise(c.cost.output_usd), fmt_compact(c.output_tokens)),
                            format!("总Token : {}", fmt_commas(c.total_tokens())),
                        ]
                    } else {
                        vec![
                            format!("今日 {:02}:00 - {:02}:59 · {} 次", h, h, c.calls),
                            format!("总计   : {}", fmt_commas(c.total_tokens())),
                            format!("估算费 : {}", fmt_cost(&c.cost, c.calls, false)),
                            format!("新输入 : {}", fmt_commas(c.input_tokens)),
                            format!("缓存读 : {} ({:.1}%)", fmt_commas(c.cache_read_tokens), c.cache_hit_rate()),
                            format!("输出   : {}", fmt_commas(c.output_tokens)),
                        ]
                    }
                }
                OverviewBarMeta::Day(d, k, c) => {
                    if cost_mode {
                        vec![
                            format!("{} ({}) · {} 次", k, weekday_cn(*d), c.calls),
                            format!("估算费用: {} (省 {})", fmt_cost(&c.cost, c.calls, false), fmt_usd_compact(c.cost.cache_saved_usd)),
                            format!("新输入  : {} ({})", fmt_usd_precise(c.cost.input_plus_write_usd()), fmt_compact(c.input_tokens)),
                            format!("缓存读  : {} ({:.1}%)", fmt_usd_precise(c.cost.cache_read_usd), c.cache_hit_rate()),
                            format!("输出    : {} ({})", fmt_usd_precise(c.cost.output_usd), fmt_compact(c.output_tokens)),
                            format!("总Token : {}", fmt_commas(c.total_tokens())),
                        ]
                    } else {
                        vec![
                            format!("{} ({}) · {} 次", k, weekday_cn(*d), c.calls),
                            format!("总计   : {}", fmt_commas(c.total_tokens())),
                            format!("估算费 : {}", fmt_cost(&c.cost, c.calls, false)),
                            format!("新输入 : {}", fmt_commas(c.input_tokens)),
                            format!("缓存读 : {} ({:.1}%)", fmt_commas(c.cache_read_tokens), c.cache_hit_rate()),
                            format!("输出   : {}", fmt_commas(c.output_tokens)),
                        ]
                    }
                }
            },
        );
        if let Some(inner) = tl_inner {
            self.discrete_plots.push(DiscretePlot::VerticalBars {
                plot: inner,
                n: bars.len(),
            });
        }
        for (rect, maybe_day) in tl_slots.into_iter().zip(bar_days.into_iter()) {
            if let Some(day) = maybe_day {
                self.hit_boxes.push(HitBox {
                    rect,
                    action: ClickAction::FilterSessions(SessionFilter::Date(day)),
                });
            }
        }

        // 2) Top-Right: Official Quota / Daily-Weekly Budget (or ISO Week Compare) + Breakdown
        let tr = rect_f(tl.right + gap, body.top, right_w, top_h);
        fill_round_rect(rt, tr, 10.0, theme.surface);
        stroke_round_rect(rt, tr, 10.0, theme.border, 1.0);

        let split_y = tr.top + (top_h * 0.44).clamp(100.0, 114.0);
        let mut ox = tr.left + 14.0;
        for (mode, lbl, ow) in [
            (OverviewTopMode::QuotaPace, "官方额度", 60.0),
            (OverviewTopMode::WeeklyCompare, "本周同比", 60.0),
        ] {
            let r = rect_f(ox, tr.top + 8.0, ow, 20.0);
            let act = self.overview_top == mode;
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r, mx, my)).unwrap_or(false);
            if act {
                fill_round_rect(rt, r, 5.0, theme.hover);
            } else if hov {
                fill_round_rect(rt, r, 5.0, with_alpha(theme.text, 0.04));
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
                action: ClickAction::SelectOverviewTop(mode),
            });
            ox += ow + 4.0;
        }

        match self.overview_top {
            OverviewTopMode::QuotaPace => {
                let now_utc = Utc::now();
                let model_hint = snapshot.active_antigravity_model_hint();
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
                let primary_pick = select_primary_provider_bucket(
                    providers,
                    snapshot.preferred_quota_provider(),
                    model_hint,
                    now_utc,
                );
                let prov = primary_pick
                    .map(|(ps, _)| ps.provenance(now_utc))
                    .unwrap_or(QuotaProvenance::LocalEstimate);
                let prov_col = match prov {
                    QuotaProvenance::OfficialLive => theme.sage,
                    QuotaProvenance::OfficialProjected => theme.accent,
                    QuotaProvenance::OfficialStale => theme.warn,
                    QuotaProvenance::LocalEstimate => theme.muted,
                };
                let b_btn = rect_f(tr.right - 56.0, tr.top + 8.0, 44.0, 20.0);
                self.draw_ghost_btn(rt, fonts, theme, b_btn, "预算 ›", false, ClickAction::OpenBudgetView);
                let prov_lbl = if prov == QuotaProvenance::LocalEstimate {
                    "未接入"
                } else {
                    prov.label_cn()
                };
                draw_text(
                    rt,
                    prov_lbl,
                    &fonts.ui_small_right,
                    rect_f(ox + 2.0, tr.top + 10.0, (b_btn.left - ox - 8.0).max(40.0), 16.0),
                    prov_col,
                );

                let inner_l = tr.left + 16.0;
                let inner_w = right_w - 32.0;
                let mut cy = tr.top + 32.0;

                let today_key = today.format("%Y-%m-%d").to_string();
                let cur_wk = iso_week_key(today);
                let today_usd = snapshot
                    .agg
                    .by_day
                    .get(&today_key)
                    .map(|c| c.cost.total_usd())
                    .unwrap_or(0.0);
                let week_usd = snapshot
                    .agg
                    .by_week
                    .get(&cur_wk)
                    .map(|c| c.cost.total_usd())
                    .unwrap_or(0.0);

                if let Some((primary_ps, _)) = primary_pick {
                    let mut show_buckets: Vec<(&ProviderQuotaSnapshot, &crate::quota::QuotaBucket)> =
                        Vec::with_capacity(2);
                    let prim_hint = if primary_ps.provider == QuotaProviderKind::Antigravity {
                        model_hint
                    } else {
                        None
                    };
                    for b in primary_ps
                        .prioritized_active_buckets(prim_hint, now_utc)
                        .into_iter()
                        .take(2)
                    {
                        show_buckets.push((primary_ps, b));
                    }
                    if show_buckets.len() < 2 {
                        for other in providers {
                            if other.provider == primary_ps.provider
                                || other.provenance(now_utc) == QuotaProvenance::LocalEstimate
                            {
                                continue;
                            }
                            let ohint = if other.provider == QuotaProviderKind::Antigravity {
                                model_hint
                            } else {
                                None
                            };
                            if let Some(b) = other.primary_bucket(ohint, now_utc) {
                                show_buckets.push((other, b));
                                if show_buckets.len() >= 2 {
                                    break;
                                }
                            }
                        }
                    }

                    for (ps, b) in &show_buckets {
                        let rem_pct = b.effective_remaining_pct().unwrap_or(0.0);
                        let used_pct = b.effective_used_pct().unwrap_or(0.0);
                        let time_pct = b.time_elapsed_pct(ps.captured_at_utc, now_utc).map(|v| v as f32);
                        let rem_str = b
                            .live_remaining_secs(ps.captured_at_utc, now_utc)
                            .map(fmt_countdown)
                            .unwrap_or_else(|| "-".into());
                        let sev = snapshot.budget.classify_quota_remaining(rem_pct);
                        let bar_col = match sev {
                            AlertSeverity::Critical => theme.danger,
                            AlertSeverity::Warn => theme.warn,
                            AlertSeverity::Normal => theme.sage,
                        };
                        let rem_lbl = if b.is_projected() {
                            let off_pct = b.remaining_pct().unwrap_or(rem_pct);
                            format!("剩 ~{:.0}% (官{:.0}%) · {}后重置", rem_pct, off_pct, rem_str)
                        } else {
                            format!("剩 {:.0}% · {}后重置", rem_pct, rem_str)
                        };
                        draw_text(rt, &b.label, &fonts.mono_small, rect_f(inner_l, cy, inner_w * 0.40, 14.0), theme.text);
                        draw_text(
                            rt,
                            &rem_lbl,
                            &fonts.mono_small_right,
                            rect_f(inner_l + inner_w * 0.36, cy, inner_w * 0.64, 14.0),
                            bar_col,
                        );
                        draw_pace_bar(rt, theme, rect_f(inner_l, cy + 16.0, inner_w, 5.0), used_pct as f32, time_pct, bar_col);
                        cy += 27.0;
                    }
                    let foot = if snapshot.budget.daily_usd > 0.0 || snapshot.budget.weekly_usd > 0.0 {
                        let mut parts = Vec::new();
                        if snapshot.budget.daily_usd > 0.0 {
                            parts.push(format!(
                                "今日 {}/${:.0}",
                                fmt_usd_compact(today_usd),
                                snapshot.budget.daily_usd
                            ));
                        }
                        if snapshot.budget.weekly_usd > 0.0 {
                            parts.push(format!(
                                "本周 {}/${:.0}",
                                fmt_usd_compact(week_usd),
                                snapshot.budget.weekly_usd
                            ));
                        }
                        format!("全源预算 · {}", parts.join(" · "))
                    } else if primary_ps.provider == QuotaProviderKind::Antigravity {
                        let obs_age = fmt_duration_short(
                            primary_ps
                                .effective_observed_age_secs(model_hint, now_utc)
                                .max(0) as u64,
                        );
                        let proj_delta = primary_ps
                            .primary_bucket(model_hint, now_utc)
                            .filter(|b| b.is_projected() && b.delta_units_since_anchor > 0.0)
                            .map(|b| b.delta_units_since_anchor);
                        if let Some(du) = proj_delta {
                            format!("官方锚点 {}前 · 本机新增 ${:.1} 实时推演", obs_age, du)
                        } else {
                            format!("Antigravity CLI /statusline 已同步 · 锚点 {}前", obs_age)
                        }
                    } else {
                        let obs_age = fmt_duration_short(
                            primary_ps
                                .effective_observed_age_secs(None, now_utc)
                                .max(0) as u64,
                        );
                        let mut extra = Vec::new();
                        if !primary_ps.plan_tier.is_empty() {
                            extra.push(primary_ps.plan_tier.as_str());
                        }
                        if let Some(cred) = primary_ps.credits_summary.as_deref() {
                            extra.push(cred);
                        }
                        if extra.is_empty() {
                            format!("{} 已同步 · 锚点 {}前", primary_ps.source_note, obs_age)
                        } else {
                            format!(
                                "{} ({}) · 锚点 {}前",
                                primary_ps.provider.label_full(),
                                extra.join(" · "),
                                obs_age
                            )
                        }
                    };
                    draw_text(rt, &foot, &fonts.ui_micro, rect_f(inner_l, (split_y - 17.0).max(cy), inner_w, 14.0), theme.sub);
                } else if snapshot.budget.daily_usd > 0.0 || snapshot.budget.weekly_usd > 0.0 {
                    let (lbl, spent, cap) = if snapshot.budget.daily_usd > 0.0 {
                        ("今日预算 (全源)", today_usd, snapshot.budget.daily_usd)
                    } else {
                        ("本周预算 (全源)", week_usd, snapshot.budget.weekly_usd)
                    };
                    let used_p = (spent / cap) * 100.0;
                    let sev = snapshot.budget.classify_usage_pct(used_p);
                    let bar_col = match sev {
                        AlertSeverity::Critical => theme.danger,
                        AlertSeverity::Warn => theme.warn,
                        AlertSeverity::Normal => theme.accent,
                    };
                    draw_text(rt, lbl, &fonts.mono_small, rect_f(inner_l, cy, inner_w * 0.44, 15.0), theme.text);
                    draw_text(
                        rt,
                        &format!("{} / ${:.0} ({:.0}%)", fmt_usd_compact(spent), cap, used_p),
                        &fonts.mono_small_right,
                        rect_f(inner_l + inner_w * 0.42, cy, inner_w * 0.58, 15.0),
                        bar_col,
                    );
                    draw_pace_bar(rt, theme, rect_f(inner_l, cy + 19.0, inner_w, 6.0), used_p as f32, None, bar_col);
                    let sl_btn = rect_f(inner_l, (split_y - 21.0).max(cy + 34.0), inner_w, 18.0);
                    let sl_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&sl_btn, mx, my)).unwrap_or(false);
                    let (hint_txt, hint_act) = match &self.cli_statusline_status {
                        CliStatuslineStatus::ManagedCurrent { .. } => (
                            "已接入 /statusline，在 agy 对话刷新后自动显示官方配额 · 管理 ›",
                            ClickAction::OpenBudgetView,
                        ),
                        CliStatuslineStatus::ThirdParty { .. } => (
                            "检测到其他 /statusline 配置（已保护）· 前往桥接管理 ›",
                            ClickAction::OpenBudgetView,
                        ),
                        CliStatuslineStatus::CliDirMissing => (
                            "复制 /statusline 指令，接入 Antigravity CLI 官方配额 ›",
                            ClickAction::CopyStatuslineCommand,
                        ),
                        _ => (
                            "一键接入 /statusline，同步 Antigravity CLI 官方配额 ›",
                            ClickAction::InstallStatuslineBridge,
                        ),
                    };
                    draw_text(
                        rt,
                        hint_txt,
                        &fonts.ui_micro,
                        sl_btn,
                        if sl_hov { theme.accent } else { theme.muted },
                    );
                    self.hit_boxes.push(HitBox {
                        rect: sl_btn,
                        action: hint_act,
                    });
                } else {
                    let (title_txt, title_col, sub_txt, primary_lbl, primary_act, secondary_lbl, secondary_act) =
                        match &self.cli_statusline_status {
                            CliStatuslineStatus::ManagedCurrent { .. } => (
                                "已接入 Antigravity CLI /statusline",
                                theme.sage,
                                "在 agy CLI 发起一次对话或刷新状态栏后，自动同步官方余量",
                                "风格与桥接设置",
                                ClickAction::OpenBudgetView,
                                Some(("复制命令", ClickAction::CopyStatuslineCommand)),
                                None::<()>,
                            ),
                            CliStatuslineStatus::ManagedOtherPath { .. } => (
                                "Antigravity CLI /statusline 路径已变更",
                                theme.warn,
                                "检测到配置指向旧目录的 agy-statusline，点下方一键更新",
                                "一键更新桥接路径",
                                ClickAction::InstallStatuslineBridge,
                                Some(("桥接设置", ClickAction::OpenBudgetView)),
                                None,
                            ),
                            CliStatuslineStatus::ThirdParty { .. } => (
                                "检测到其他 /statusline 配置（已保护）",
                                theme.warn,
                                "Gauge 不会覆盖你现有的第三方状态栏，可到桥接页查看或备份替换",
                                "前往桥接管理",
                                ClickAction::OpenBudgetView,
                                Some(("复制命令", ClickAction::CopyStatuslineCommand)),
                                None,
                            ),
                            CliStatuslineStatus::CliDirMissing => (
                                "未检测到 Antigravity CLI 配置目录",
                                theme.text,
                                "先运行一次 agy CLI，或在 agy 内粘贴 /statusline 指令手动接入",
                                "复制 /statusline 指令",
                                ClickAction::CopyStatuslineCommand,
                                Some(("预算设置", ClickAction::OpenBudgetView)),
                                None,
                            ),
                            _ => (
                                "Antigravity CLI /statusline 未接入",
                                theme.text,
                                "点下方一键接入（写入前自动备份，仅改 statusLine 项，绝不碰凭证）",
                                "一键接入 /statusline",
                                ClickAction::InstallStatuslineBridge,
                                Some(("复制命令", ClickAction::CopyStatuslineCommand)),
                                None,
                            ),
                        };
                    let _ = secondary_act;
                    draw_text(
                        rt,
                        title_txt,
                        &fonts.ui_small,
                        rect_f(inner_l, cy + 2.0, inner_w, 16.0),
                        title_col,
                    );
                    draw_text(
                        rt,
                        sub_txt,
                        &fonts.ui_micro,
                        rect_f(inner_l, cy + 21.0, inner_w, 14.0),
                        theme.muted,
                    );
                    let btn_y = (split_y - 25.0).max(cy + 40.0);
                    let btn_w = 136.0_f32.min(inner_w);
                    let sl_btn = rect_f(inner_l, btn_y, btn_w, 21.0);
                    self.draw_ghost_btn(rt, fonts, theme, sl_btn, primary_lbl, true, primary_act);
                    stroke_round_rect(rt, sl_btn, 6.0, with_alpha(theme.accent, 0.55), 0.8);
                    if let Some((sec_lbl, sec_act)) = secondary_lbl {
                        let sec_x = sl_btn.right + 8.0;
                        let sec_w = (inner_l + inner_w - sec_x).min(78.0);
                        if sec_w >= 54.0 {
                            let sec_r = rect_f(sec_x, btn_y, sec_w, 21.0);
                            self.draw_ghost_btn(rt, fonts, theme, sec_r, sec_lbl, false, sec_act);
                        }
                    }
                }
            }
            OverviewTopMode::WeeklyCompare => {
                let wk_hit = rect_f(tr.left + 8.0, tr.top + 30.0, right_w - 16.0, (split_y - tr.top - 34.0).max(52.0));
                let wk_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&wk_hit, mx, my)).unwrap_or(false);
                if wk_hov {
                    fill_round_rect(rt, wk_hit, 7.0, with_alpha(theme.text, 0.035));
                }
                self.hit_boxes.push(HitBox {
                    rect: wk_hit,
                    action: ClickAction::SelectTab(Tab::Weekly),
                });

                let cur_wk = iso_week_key(today);
                let prev_wk = today
                    .checked_sub_days(chrono::Days::new(7))
                    .map(iso_week_key)
                    .unwrap_or_default();
                let wk_c = snapshot.agg.by_week.get(&cur_wk).copied().unwrap_or_default();
                let prev_c = snapshot.agg.by_week.get(&prev_wk).copied().unwrap_or_default();
                let wk_days = snapshot.agg.week_active_days.get(&cur_wk).copied().unwrap_or(0);

                draw_text(
                    rt,
                    &format!("{} ({}) ›", cur_wk, iso_week_range_label(&cur_wk)),
                    &fonts.mono_small_right,
                    rect_f(ox + 4.0, tr.top + 10.0, (tr.right - 16.0 - ox).max(80.0), 16.0),
                    if wk_hov { theme.accent } else { theme.muted },
                );

                if self.cost_mode {
                    draw_text(
                        rt,
                        &fmt_cost(&wk_c.cost, wk_c.calls, human),
                        &fonts.mono_kpi,
                        rect_f(tr.left + 16.0, tr.top + 33.0, (right_w - 150.0).max(90.0), 24.0),
                        theme.text,
                    );
                    let (wow_str, wow_col) = if prev_c.cost.total_usd() > 0.0 {
                        let pct = ((wk_c.cost.total_usd() - prev_c.cost.total_usd()) / prev_c.cost.total_usd()) * 100.0;
                        (format!("较上周 {:+.1}%", pct), if pct >= 0.0 { theme.accent } else { theme.sage })
                    } else {
                        ("上周无记录".to_string(), theme.muted)
                    };
                    draw_text(rt, &wow_str, &fonts.mono_small_right, rect_f(tr.right - 134.0, tr.top + 37.0, 118.0, 18.0), wow_col);
                    let wk_avg_usd = if wk_days > 0 { wk_c.cost.total_usd() / wk_days as f64 } else { 0.0 };
                    draw_text(
                        rt,
                        &format!(
                            "日均 {}  ·  活跃 {} 天  ·  非缓存 {}",
                            fmt_usd_compact(wk_avg_usd),
                            wk_days,
                            fmt_usd_compact(wk_c.cost.non_cached_usd())
                        ),
                        &fonts.ui_micro,
                        rect_f(tr.left + 16.0, tr.top + 61.0, right_w - 32.0, 15.0),
                        theme.sub,
                    );
                    let prev_lbl = if prev_c.calls > 0 {
                        fmt_cost(&prev_c.cost, prev_c.calls, true)
                    } else {
                        "-".to_string()
                    };
                    draw_text(
                        rt,
                        &format!(
                            "本周缓存已省 {}  ·  上周 {}",
                            fmt_usd_compact(wk_c.cost.cache_saved_usd),
                            prev_lbl
                        ),
                        &fonts.ui_micro,
                        rect_f(tr.left + 16.0, tr.top + 79.0, right_w - 32.0, 15.0),
                        theme.muted,
                    );
                } else {
                    let wk_avg = if wk_days > 0 { wk_c.total_tokens() / wk_days as u64 } else { 0 };
                    draw_text(rt, &fmt_num(wk_c.total_tokens(), human), &fonts.mono_kpi, rect_f(tr.left + 16.0, tr.top + 33.0, (right_w - 150.0).max(90.0), 24.0), theme.text);

                    let (wow_str, wow_col) = if prev_c.total_tokens() > 0 {
                        let pct = ((wk_c.total_tokens() as f64 - prev_c.total_tokens() as f64)
                            / prev_c.total_tokens() as f64)
                            * 100.0;
                        (format!("较上周 {:+.1}%", pct), if pct >= 0.0 { theme.accent } else { theme.sage })
                    } else {
                        ("上周无记录".to_string(), theme.muted)
                    };
                    draw_text(rt, &wow_str, &fonts.mono_small_right, rect_f(tr.right - 134.0, tr.top + 37.0, 118.0, 18.0), wow_col);

                    draw_text(
                        rt,
                        &format!("日均 {}  ·  活跃 {} 天  ·  非缓存 {}", fmt_compact(wk_avg), wk_days, fmt_compact(wk_c.non_cached_tokens())),
                        &fonts.ui_micro,
                        rect_f(tr.left + 16.0, tr.top + 61.0, right_w - 32.0, 15.0),
                        theme.sub,
                    );
                    let prev_lbl = if prev_c.total_tokens() > 0 {
                        fmt_compact(prev_c.total_tokens())
                    } else {
                        "-".to_string()
                    };
                    draw_text(
                        rt,
                        &format!(
                            "命中 {:.1}%  ·  本周约 {}  ·  上周 {}",
                            wk_c.cache_hit_rate(),
                            fmt_cost_compact(&wk_c.cost, wk_c.calls),
                            prev_lbl
                        ),
                        &fonts.ui_micro,
                        rect_f(tr.left + 16.0, tr.top + 79.0, right_w - 32.0, 15.0),
                        theme.muted,
                    );
                }
            }
        }

        draw_line(rt, tr.left + 16.0, split_y, tr.right - 16.0, split_y, theme.border, 1.0);

        // Quiet "模型 | 项目 | 工具 | 来源" breakdown toggle inside lower right section
        let mut bx = tr.left + 14.0;
        for (mode, lbl, bw_btn) in [
            (BreakdownMode::Model, "模型", 36.0),
            (BreakdownMode::Workspace, "项目", 36.0),
            (BreakdownMode::Tools, "工具", 36.0),
            (BreakdownMode::Source, "来源", 36.0),
        ] {
            let r = rect_f(bx, split_y + 7.0, bw_btn, 20.0);
            let act = self.breakdown_mode == mode;
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r, mx, my)).unwrap_or(false);
            if act {
                fill_round_rect(rt, r, 5.0, theme.hover);
            } else if hov {
                fill_round_rect(rt, r, 5.0, with_alpha(theme.text, 0.04));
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
                action: ClickAction::SelectBreakdown(mode),
            });
            bx += bw_btn + 2.0;
        }
        if self.breakdown_mode == BreakdownMode::Model {
            let mut mx = tr.right - 98.0;
            for (metric, lbl, mw) in [
                (ModelCardMetric::Volume, if self.cost_mode { "费用" } else { "用量" }, 36.0),
                (ModelCardMetric::CacheHit, "缓存率", 44.0),
            ] {
                let r = rect_f(mx, split_y + 7.0, mw, 20.0);
                let act = self.model_card_metric == metric;
                let hov = self.mouse_dip.map(|(px, py)| hit_rect(&r, px, py)).unwrap_or(false);
                if act {
                    fill_round_rect(rt, r, 5.0, theme.hover);
                } else if hov {
                    fill_round_rect(rt, r, 5.0, with_alpha(theme.text, 0.04));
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
                    action: ClickAction::SelectModelCardMetric(metric),
                });
                mx += mw + 3.0;
            }
        } else if matches!(self.breakdown_mode, BreakdownMode::Workspace | BreakdownMode::Source) {
            draw_text(
                rt,
                "占比 · 会话数",
                &fonts.ui_small_right,
                rect_f(tr.right - 130.0, split_y + 9.0, 114.0, 16.0),
                theme.muted,
            );
        } else {
            draw_text(
                rt,
                "调用频次",
                &fonts.ui_small_right,
                rect_f(tr.right - 100.0, split_y + 9.0, 84.0, 16.0),
                theme.muted,
            );
        }
        let bd_bounds = rect_f(tr.left + 16.0, split_y + 31.0, right_w - 32.0, (tr.bottom - split_y - 37.0).max(24.0));
        match self.breakdown_mode {
            BreakdownMode::Model => self.draw_compact_models(factories, rt, fonts, theme, bd_bounds, snapshot, human),
            BreakdownMode::Workspace => self.draw_compact_workspaces(rt, fonts, theme, bd_bounds, snapshot, human),
            BreakdownMode::Tools => self.draw_compact_tools(rt, fonts, theme, bd_bounds, snapshot),
            BreakdownMode::Source => self.draw_compact_sources(rt, fonts, theme, bd_bounds, snapshot, human),
        }

        // 3) Bottom Full-Width: Recent Active Sessions (grouped by parent session when enabled)
        let bot = rect_f(body.left, tl.bottom + gap, bw, bot_h);
        fill_round_rect(rt, bot, 10.0, theme.surface);
        stroke_round_rect(rt, bot, 10.0, theme.border, 1.0);

        let (_, sub_total) = self.session_split_counts(Some(snapshot));
        let show_multi = self.has_non_antigravity;
        let now_utc = Utc::now();
        let active_radar: Option<(AlertSeverity, String, String, String)> = snapshot
            .active_health
            .as_ref()
            .and_then(|h| {
                let eval = h.evaluate_live(now_utc);
                if !eval.is_live_active {
                    return None;
                }
                let disp_title = if self.privacy_mode {
                    "当前活跃会话".to_string()
                } else if h.title.trim().is_empty() {
                    "活跃会话".to_string()
                } else {
                    h.title.trim().to_string()
                };
                if eval.severity == AlertSeverity::Normal {
                    let ctx_pct = ((h.latest_context as f64 / h.limits.window.max(1) as f64) * 100.0).min(100.0);
                    Some((
                        AlertSeverity::Normal,
                        h.conversation_id.clone(),
                        String::new(),
                        format!("· 护航正常 ({} / {:.0}%)", fmt_compact(h.latest_context), ctx_pct),
                    ))
                } else {
                    let tag = format!("防雪崩护航 · {}", eval.primary_reason_label_cn());
                    let summary = eval.dashboard_banner_summary(h, &disp_title);
                    Some((eval.severity, h.conversation_id.clone(), tag, summary))
                }
            });
        let show_radar_banner = active_radar
            .as_ref()
            .is_some_and(|(sev, _, _, _)| *sev != AlertSeverity::Normal);
        let radar_y_off = if show_radar_banner { 28.0_f32 } else { 0.0_f32 };

        let (new_row_rects, new_hits) = self.with_overview_recent_sessions(Some(snapshot), |recent_rows| {
            let mut row_rects_out = Vec::with_capacity(6);
            let mut hits_out = Vec::with_capacity(8);

            draw_text(rt, "最近活跃会话", &fonts.ui_section, rect_f(bot.left + 16.0, bot.top + 9.0, 96.0, 20.0), theme.text);
            let mut cnt_buf = FmtBuf::new();
            if self.group_subagents && sub_total > 0 {
                let _ = write!(cnt_buf, "{} 个主会话 · 含 {} 子会话", recent_rows.len(), sub_total);
            } else {
                let _ = write!(cnt_buf, "共 {} 个", recent_rows.len());
            }
            let cnt_w = (factories.measure_text_width_uncached(cnt_buf.as_str(), &fonts.ui_micro) + 8.0).clamp(52.0, 190.0);
            draw_text(
                rt,
                cnt_buf.as_str(),
                &fonts.ui_micro,
                rect_f(bot.left + 108.0, bot.top + 11.0, cnt_w, 16.0),
                theme.muted,
            );
            if let Some((AlertSeverity::Normal, _, _, ref ok_note)) = active_radar {
                let ok_x = bot.left + 112.0 + cnt_w;
                let ok_w = (bot.right - 178.0 - ok_x).max(0.0);
                if ok_w >= 88.0 {
                    draw_text(
                        rt,
                        ok_note,
                        &fonts.ui_micro,
                        rect_f(ok_x, bot.top + 11.0, ok_w, 16.0),
                        theme.sage,
                    );
                }
            }
            draw_text(
                rt,
                "左键剖析 · 右键管理 →",
                &fonts.ui_small_right,
                rect_f(bot.right - 170.0, bot.top + 10.0, 154.0, 18.0),
                theme.muted,
            );

            if let Some((sev, ref radar_cid, ref radar_tag, ref radar_summary)) = active_radar {
                if sev != AlertSeverity::Normal {
                    let br = rect_f(bot.left + 14.0, bot.top + 31.0, bw - 28.0, 24.0);
                    let col = if sev == AlertSeverity::Critical {
                        theme.danger
                    } else {
                        theme.warn
                    };
                    fill_round_rect(rt, br, 6.0, with_alpha(col, 0.11));
                    stroke_round_rect(rt, br, 6.0, with_alpha(col, 0.45), 0.9);
                    let tag_w = (factories.measure_text_width_uncached(radar_tag, &fonts.ui_small_center) + 14.0).clamp(96.0, 168.0);
                    let tag_r = rect_f(br.left + 5.0, br.top + 3.0, tag_w, 18.0);
                    fill_round_rect(rt, tag_r, 4.0, with_alpha(col, 0.20));
                    draw_text(rt, radar_tag, &fonts.ui_small_center, tag_r, col);

                    let btn_w = 68.0_f32;
                    let btn_r = rect_f(br.right - btn_w - 5.0, br.top + 3.0, btn_w, 18.0);
                    let btn_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&btn_r, mx, my)).unwrap_or(false);
                    fill_round_rect(
                        rt,
                        btn_r,
                        4.0,
                        if btn_hov { col } else { with_alpha(col, 0.18) },
                    );
                    draw_text(
                        rt,
                        "剖析会话 ›",
                        &fonts.ui_small_center,
                        btn_r,
                        if btn_hov { theme.bg } else { col },
                    );
                    hits_out.push(HitBox {
                        rect: btn_r,
                        action: ClickAction::InspectSession(radar_cid.clone()),
                    });

                    let sum_x = tag_r.right + 8.0;
                    let sum_w = (btn_r.left - 8.0 - sum_x).max(40.0);
                    draw_text(
                        rt,
                        radar_summary,
                        &fonts.ui_small,
                        rect_f(sum_x, br.top + 3.0, sum_w, 18.0),
                        theme.text,
                    );
                }
            }

            let rr_l = bot.left + 10.0;
            let rr_w = bw - 20.0;
            let rx = rr_l + rr_w - 10.0;
            let list_y = bot.top + 54.0 + radar_y_off;
            let avail_h = (bot.bottom - 8.0 - list_y).max(28.0);
            let max_vis = ((avail_h / 28.0).floor() as usize).clamp(1, 6);
            let show_n = recent_rows.len().min(max_vis);

            // Measure actual model names in visible rows so long names (e.g. 30-char models) fit without ellipsis.
            let max_model_px = recent_rows
                .iter()
                .take(show_n)
                .map(|r| factories.measure_text_width(&r.primary_model, &fonts.mono_small_right))
                .fold(132.0_f32, f32::max);
            let model_cap = (rr_w * 0.28).clamp(156.0, 228.0);
            let model_w = (max_model_px + 8.0).clamp(132.0, model_cap);
            let (sm_x, sm_w, metrics_w) = session_metric_columns(rx);
            let sm_rect = |i: usize, y: f32, h: f32| rect_f(sm_x[i], y, sm_w[i], h);
            let model_x = rx - metrics_w - model_w;
            let time_x = rr_l + 34.0;
            let title_x = rr_l + 94.0;
            let title_w = (model_x - 10.0 - title_x).max(80.0);

            // Subtle column header row
            let hdr_y = bot.top + 31.0 + radar_y_off;
            let hdr_h = 20.0;
            draw_text(rt, "时间", &fonts.ui_micro, rect_f(time_x, hdr_y, 56.0, hdr_h), theme.muted);
            draw_text(rt, "会话", &fonts.ui_micro, rect_f(title_x, hdr_y, title_w, hdr_h), theme.muted);
            draw_text(rt, "模型", &fonts.ui_small_right, rect_f(model_x, hdr_y, model_w, hdr_h), theme.muted);
            for (i, lbl) in SESSION_METRIC_LABELS.iter().enumerate() {
                draw_text(rt, lbl, &fonts.ui_small_right, sm_rect(i, hdr_y, hdr_h), theme.muted);
            }
            draw_line(rt, bot.left + 14.0, bot.top + 51.0 + radar_y_off, bot.right - 14.0, bot.top + 51.0 + radar_y_off, theme.border, 1.0);

            if recent_rows.is_empty() {
                draw_text(
                    rt,
                    "当前范围暂无会话 · 点击右上角可切换 7天 / 30天 / 全部",
                    &fonts.ui_reg_center,
                    rect_f(bot.left, list_y, bw, avail_h),
                    theme.muted,
                );
            } else {
                let row_h = (avail_h / max_vis as f32).clamp(26.0, 32.0);
                for (i, row) in recent_rows.iter().take(show_n).enumerate() {
                    let s = self.row_session(row, Some(snapshot));
                    let ry = list_y + i as f32 * row_h;
                    let cell_h = row_h - 2.0;
                    let rr = rect_f(rr_l, ry, rr_w, cell_h);
                    let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&rr, mx, my)).unwrap_or(false);
                    if hov {
                        fill_round_rect(rt, rr, 6.0, theme.hover);
                    }
                    if i > 0 {
                        draw_line(rt, bot.left + 16.0, ry - 1.0, bot.right - 16.0, ry - 1.0, theme.grid, 0.8);
                    }
                    let cy = ry + cell_h * 0.5;
                    draw_session_status_dot(rt, theme, rr_l + 10.5, cy, s, row.last_time, now_local);
                    if row.is_pinned {
                        draw_text(
                            rt,
                            "★",
                            &fonts.ui_small_center,
                            rect_f(rr_l + 16.0, ry, 16.0, cell_h),
                            theme.accent,
                        );
                    }

                    let t_str = fmt_relative_time_cn(row.last_time, now_local);
                    let mut hit_buf = FmtBuf::new();
                    let _ = write!(hit_buf, "{:.1}%", row.counts.cache_hit_rate());
                    let hit_col = cache_hit_color(theme, &row.counts);
                    let mut cost_buf = FmtBuf::new();
                    fmt_cost_buf(&mut cost_buf, &row.counts.cost, row.counts.calls, human);
                    let base_title = self.format_session_title(Some(snapshot), s);
                    let src_tag = format_source_tag(s.source, show_multi);
                    let title_disp: Cow<'_, str> = if !row.is_child_row && src_tag.is_none() && !s.is_archived {
                        base_title
                    } else {
                        let mut full = String::with_capacity(base_title.len() + 20);
                        if row.is_child_row {
                            full.push_str("↳ ");
                        }
                        if let Some(tag) = src_tag {
                            let _ = write!(full, "[{tag}] ");
                        }
                        if s.is_archived {
                            full.push_str("[归档] ");
                        }
                        full.push_str(&base_title);
                        Cow::Owned(full)
                    };
                    let mut sub_buf = FmtBuf::new();
                    let has_sub_badge = !row.is_child_row && row.subagent_count > 0;
                    if has_sub_badge {
                        let _ = write!(sub_buf, "+{}子", row.subagent_count);
                    }

                    draw_text(rt, &t_str, &fonts.mono_small, rect_f(time_x, ry, 56.0, cell_h), theme.muted);
                    let (actual_title_w, badge_rect) = if has_sub_badge {
                        let bw = (factories.measure_text_width(sub_buf.as_str(), &fonts.ui_small_center) + 10.0).ceil();
                        if title_w > bw + 40.0 {
                            let tw = (title_w - bw - 6.0).max(32.0);
                            let nat = factories.measure_text_width(&title_disp, &fonts.ui_reg);
                            let bx = title_x + nat.min(tw) + 6.0;
                            (tw, Some(rect_f(bx, ry + (cell_h - 16.0) * 0.5, bw, 16.0)))
                        } else {
                            (title_w, None)
                        }
                    } else {
                        (title_w, None)
                    };
                    draw_text(
                        rt,
                        &title_disp,
                        &fonts.ui_reg,
                        rect_f(title_x, ry, actual_title_w, cell_h),
                        if row.is_child_row { theme.sub } else { theme.text },
                    );
                    if let Some(br) = badge_rect {
                        fill_round_rect(rt, br, 8.0, with_alpha(theme.accent, 0.14));
                        draw_text(rt, sub_buf.as_str(), &fonts.ui_small_center, br, theme.accent);
                    }
                    draw_text(rt, &row.primary_model, &fonts.mono_small_right, rect_f(model_x, ry, model_w, cell_h), theme.muted);
                    draw_session_metric_cells(
                        rt,
                        fonts,
                        theme,
                        &sm_x,
                        &sm_w,
                        ry,
                        cell_h,
                        &row.counts,
                        hit_buf.as_str(),
                        hit_col,
                        cost_buf.as_str(),
                        self.cost_mode,
                        human,
                    );

                    let cid = s.conversation_id.clone();
                    row_rects_out.push((rr, cid.clone()));
                    hits_out.push(HitBox {
                        rect: rr,
                        action: ClickAction::InspectSession(cid),
                    });
                }
            }
            (row_rects_out, hits_out)
        });
        self.session_row_rects.extend(new_row_rects);
        self.hit_boxes.extend(new_hits);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_compact_models(
        &mut self,
        factories: &D2DFactories,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        bounds: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        human: bool,
    ) {
        let sort = match self.model_card_metric {
            ModelCardMetric::Volume => {
                if self.cost_mode { ModelSort::CostDesc } else { ModelSort::TotalDesc }
            }
            ModelCardMetric::CacheHit => ModelSort::HitRateDesc,
        };
        let active_agg = if self.borrowing_all_scope {
            &snapshot.agg
        } else {
            &self.cached_agg
        };
        let (primary, secondary) = Self::ordered_models_of(&active_agg.by_model, sort);
        if primary.is_empty() && secondary.is_empty() {
            draw_text(rt, "当前范围暂无模型数据", &fonts.ui_small, bounds, theme.muted);
            return;
        }
        let avail_h = (bounds.bottom - bounds.top).max(24.0);
        let max_show: usize = if avail_h >= 94.0 { 4 } else if avail_h >= 66.0 { 3 } else { 2 };
        let show_secondary = !secondary.is_empty()
            && (primary.is_empty() || primary.len() < max_show || max_show >= 3);
        let max_primary = if show_secondary { max_show.saturating_sub(1) } else { max_show };

        let mut rows: Vec<(&str, TokenCounts, bool)> = primary
            .into_iter()
            .take(max_primary)
            .map(|(n, c)| (n, c, false))
            .collect();
        if show_secondary {
            if let Some((n, c)) = secondary.into_iter().next() {
                rows.push((n, c, true));
            }
        }

        let show_n = rows.len().max(1);
        let total_all_tok = active_agg.total.total_tokens().max(1);
        let total_all_usd = active_agg.total.cost.total_usd();
        let row_h = (avail_h / show_n as f32).clamp(21.5, 34.0);
        let w = bounds.right - bounds.left;
        let palette = [theme.accent, theme.output, theme.ram];

        let formatted: Vec<(&str, TokenCounts, bool, f32, FmtBuf, FmtBuf)> = rows
            .into_iter()
            .map(|(name, c, is_sec)| {
                let mut stat = FmtBuf::new();
                let share = if self.cost_mode {
                    let sh = if total_all_usd > 0.0 {
                        (c.cost.total_usd() / total_all_usd) as f32
                    } else {
                        0.0
                    };
                    fmt_cost_buf(&mut stat, &c.cost, c.calls, human);
                    let _ = write!(stat, " ({:.0}%)", sh * 100.0);
                    sh
                } else {
                    let sh = (c.total_tokens() as f64 / total_all_tok as f64) as f32;
                    fmt_num_buf(&mut stat, c.total_tokens(), human);
                    let _ = write!(stat, " ({:.0}%)", sh * 100.0);
                    sh
                };
                let mut hit_s = FmtBuf::new();
                let _ = write!(hit_s, "{:.1}%", c.cache_hit_rate());
                (name, c, is_sec, share, stat, hit_s)
            })
            .collect();

        // Ephemeral dynamic numeric labels use uncached width measurement so recurring model/workspace
        // strings never get evicted from the 512-entry MeasureCache.
        let hit_w = formatted
            .iter()
            .map(|(_, _, _, _, _, h)| factories.measure_text_width_uncached(h.as_str(), &fonts.mono_med_right))
            .fold(40.0_f32, f32::max)
            .min(w * 0.22)
            + 4.0;
        let stat_w = formatted
            .iter()
            .map(|(_, _, _, _, s, _)| factories.measure_text_width_uncached(s.as_str(), &fonts.mono_small_right))
            .fold(74.0_f32, f32::max)
            .min(w * 0.36)
            + 6.0;
        let name_w = (w - hit_w - stat_w - 8.0).max(96.0);
        let stat_l = bounds.left + name_w + 4.0;

        let mut hover_tip: Option<(f32, &str, String)> = None;
        let mut row_rects = Vec::with_capacity(formatted.len());

        for (i, (name, c, is_sec, share, stat, hit_s)) in formatted.into_iter().enumerate() {
            let y = bounds.top + i as f32 * row_h;
            if is_sec && i > 0 {
                draw_line(rt, bounds.left, y - 2.0, bounds.right, y - 2.0, theme.border, 0.8);
            }
            let row_r = rect_f(bounds.left - 4.0, y - 1.5, w + 8.0, row_h.min(24.0));
            row_rects.push(row_r);
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&row_r, mx, my)).unwrap_or(false);
            if hov {
                fill_round_rect(rt, row_r, 5.0, with_alpha(theme.text, 0.04));
                let detail = format!(
                    "{} 次 · {} · {} · 命中 {}",
                    c.calls,
                    fmt_compact(c.total_tokens()),
                    fmt_cost_compact(&c.cost, c.calls),
                    hit_s.as_str()
                );
                hover_tip = Some((y, name, detail));
            }
            let hit = c.cache_hit_rate();
            let hit_col = if is_sec { theme.muted } else { cache_hit_color(theme, &c) };
            let name_col = if hov {
                theme.accent
            } else if is_sec {
                theme.muted
            } else {
                theme.text
            };
            let stat_col = if is_sec { theme.muted } else { theme.sub };

            draw_text(rt, name, &fonts.mono_small, rect_f(bounds.left, y, name_w, 15.0), name_col);
            draw_text(rt, stat.as_str(), &fonts.mono_small_right, rect_f(stat_l, y, stat_w, 15.0), stat_col);
            draw_text(
                rt,
                hit_s.as_str(),
                if is_sec { &fonts.mono_small_right } else { &fonts.mono_med_right },
                rect_f(bounds.right - hit_w, y, hit_w, 15.0),
                hit_col,
            );

            let (bar_frac, bar_col) = match self.model_card_metric {
                ModelCardMetric::Volume => (
                    share,
                    if is_sec { theme.cache } else { palette[i % palette.len()] },
                ),
                ModelCardMetric::CacheHit => (
                    (hit as f32 / 100.0).clamp(0.0, 1.0),
                    if is_sec { theme.cache } else { hit_col },
                ),
            };
            fill_round_rect(rt, rect_f(bounds.left, y + 16.5, w, 3.0), 1.5, theme.grid);
            if bar_frac > 0.0 {
                fill_round_rect(rt, rect_f(bounds.left, y + 16.5, (w * bar_frac).max(3.0), 3.0), 1.5, bar_col);
            }
            self.hit_boxes.push(HitBox {
                rect: row_r,
                action: ClickAction::FilterSessions(SessionFilter::Model(name.to_string())),
            });
        }
        self.discrete_plots.push(DiscretePlot::RowRects {
            bounds: rect_f(bounds.left - 4.0, bounds.top - 2.0, w + 8.0, avail_h + 4.0),
            rows: row_rects,
        });

        // Compact floating tooltip when hovering a row whose model name is truncated (narrow window)
        if let Some((ry, full_name, detail)) = hover_tip {
            let full_w = factories.measure_text_width(full_name, &fonts.mono_small);
            if full_w > name_w - 2.0 {
                let tw = full_w.max(factories.measure_text_width_uncached(&detail, &fonts.mono_small)) + 20.0;
                let tw = tw.clamp(180.0, (w + 16.0).max(180.0));
                let th = 40.0;
                let tx = (bounds.right - tw).max(bounds.left - 4.0);
                let ty = if ry - th - 4.0 >= bounds.top - 26.0 {
                    ry - th - 4.0
                } else {
                    (ry + 22.0).min(bounds.bottom - th)
                };
                let tr = rect_f(tx, ty, tw, th);
                fill_round_rect(rt, tr, 6.0, theme.tooltip_bg);
                stroke_round_rect(rt, tr, 6.0, theme.border, 1.0);
                draw_text(rt, full_name, &fonts.mono_small, rect_f(tx + 9.0, ty + 5.0, tw - 18.0, 15.0), theme.text);
                draw_text(rt, &detail, &fonts.mono_small, rect_f(tx + 9.0, ty + 20.0, tw - 18.0, 15.0), theme.sub);
            }
        }
    }

    fn draw_compact_workspaces(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        bounds: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        human: bool,
    ) {
        let active_agg = self.active_agg(Some(snapshot));
        let mut refs: Vec<(&str, usize, TokenCounts)> = active_agg
            .by_workspace
            .iter()
            .map(|(ws, &(cnt, c))| (ws.as_str(), cnt, c))
            .collect();
        if self.cost_mode {
            refs.sort_by(|a, b| {
                b.2.cost
                    .total_usd()
                    .partial_cmp(&a.2.cost.total_usd())
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.2.total_tokens().cmp(&a.2.total_tokens()))
            });
        } else {
            refs.sort_by(|a, b| b.2.total_tokens().cmp(&a.2.total_tokens()));
        }
        if refs.is_empty() {
            draw_text(rt, "当前范围暂无项目数据", &fonts.ui_small, bounds, theme.muted);
            return;
        }
        let avail_h = (bounds.bottom - bounds.top).max(24.0);
        let max_show = if avail_h >= 82.0 { 3 } else { 2 };
        let show_n = refs.len().min(max_show);
        let total_all_tok = active_agg.total.total_tokens().max(1);
        let total_all_usd = active_agg.total.cost.total_usd();
        let items: Vec<(String, String, usize, TokenCounts)> = refs
            .into_iter()
            .take(show_n)
            .map(|(ws, cnt, c)| (ws.to_string(), self.format_workspace_label(Some(snapshot), ws).into_owned(), cnt, c))
            .collect();
        let row_h = (avail_h / show_n as f32).clamp(24.0, 34.0);
        let w = bounds.right - bounds.left;
        let palette = [theme.accent, theme.output, theme.ram];
        let mut stat = FmtBuf::new();

        for (i, (full_ws, name, sess_cnt, c)) in items.into_iter().enumerate() {
            let y = bounds.top + i as f32 * row_h;
            let row_r = rect_f(bounds.left - 4.0, y - 2.0, w + 8.0, row_h.min(27.0));
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&row_r, mx, my)).unwrap_or(false);
            if hov {
                fill_round_rect(rt, row_r, 5.0, with_alpha(theme.text, 0.04));
            }
            stat.clear();
            let share = if self.cost_mode {
                let sh = if total_all_usd > 0.0 {
                    (c.cost.total_usd() / total_all_usd) as f32
                } else {
                    0.0
                };
                fmt_cost_buf(&mut stat, &c.cost, c.calls, human);
                let _ = write!(stat, " ({:.0}%) · {}会话", sh * 100.0, sess_cnt);
                sh
            } else {
                let sh = (c.total_tokens() as f64 / total_all_tok as f64) as f32;
                fmt_num_buf(&mut stat, c.total_tokens(), human);
                let _ = write!(stat, " ({:.0}%) · {}会话", sh * 100.0, sess_cnt);
                sh
            };
            draw_text(rt, &name, &fonts.mono_small, rect_f(bounds.left, y, w * 0.48, 16.0), if hov { theme.accent } else { theme.text });
            draw_text(rt, stat.as_str(), &fonts.mono_small_right, rect_f(bounds.left + w * 0.46, y, w * 0.54, 16.0), theme.sub);
            fill_round_rect(rt, rect_f(bounds.left, y + 18.0, w, 3.5), 1.75, theme.grid);
            if share > 0.0 {
                fill_round_rect(rt, rect_f(bounds.left, y + 18.0, (w * share).max(3.0), 3.5), 1.75, palette[i % palette.len()]);
            }
            self.hit_boxes.push(HitBox {
                rect: row_r,
                action: ClickAction::FilterSessions(SessionFilter::Workspace(full_ws)),
            });
        }
    }

    fn draw_compact_tools(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        bounds: D2D_RECT_F,
        snapshot: &ScanSnapshot,
    ) {
        let active_agg = self.active_agg(Some(snapshot));
        let mut items: Vec<(&str, u64)> = active_agg
            .by_tool
            .iter()
            .map(|(k, &v)| (k.as_str(), v))
            .collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        if items.is_empty() {
            draw_text(rt, "当前范围暂无工具调用记录", &fonts.ui_small, bounds, theme.muted);
            return;
        }
        let total: u64 = items.iter().map(|(_, v)| *v).sum::<u64>().max(1);
        let avail_h = (bounds.bottom - bounds.top).max(24.0);
        let max_show = if avail_h >= 94.0 { 4 } else if avail_h >= 66.0 { 3 } else { 2 };
        let show_n = items.len().min(max_show);
        let row_h = (avail_h / show_n as f32).clamp(21.5, 32.0);
        let w = bounds.right - bounds.left;
        let palette = [theme.accent, theme.output, theme.ram, theme.sage];
        let mut fbuf = FmtBuf::new();

        for (i, (name, cnt)) in items.into_iter().take(show_n).enumerate() {
            let y = bounds.top + i as f32 * row_h;
            let share = (cnt as f64 / total as f64) as f32;
            draw_text(rt, name, &fonts.mono_small, rect_f(bounds.left, y, w * 0.60, 15.0), theme.text);
            fbuf.clear();
            let _ = write!(fbuf, "{} 次 ({:.0}%)", cnt, share * 100.0);
            draw_text(
                rt,
                fbuf.as_str(),
                &fonts.mono_small_right,
                rect_f(bounds.left + w * 0.56, y, w * 0.44, 15.0),
                theme.sub,
            );
            fill_round_rect(rt, rect_f(bounds.left, y + 16.5, w, 3.0), 1.5, theme.grid);
            if share > 0.0 {
                fill_round_rect(rt, rect_f(bounds.left, y + 16.5, (w * share).max(3.0), 3.0), 1.5, palette[i % palette.len()]);
            }
        }
    }

    fn draw_compact_sources(
        &mut self,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        bounds: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        human: bool,
    ) {
        let active_agg = self.active_agg(Some(snapshot));
        let mut items: Vec<(AgentFamily, usize, TokenCounts)> = active_agg
            .by_agent
            .iter()
            .map(|(&fam, &(cnt, c))| (fam, cnt, c))
            .collect();
        if self.cost_mode {
            items.sort_by(|a, b| {
                b.2.cost
                    .total_usd()
                    .partial_cmp(&a.2.cost.total_usd())
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.2.total_tokens().cmp(&a.2.total_tokens()))
                    .then_with(|| a.0.cmp(&b.0))
            });
        } else {
            items.sort_by(|a, b| {
                b.2.total_tokens()
                    .cmp(&a.2.total_tokens())
                    .then_with(|| a.0.cmp(&b.0))
            });
        }
        if items.is_empty() {
            draw_text(rt, "当前范围暂无来源数据", &fonts.ui_small, bounds, theme.muted);
            return;
        }
        let avail_h = (bounds.bottom - bounds.top).max(24.0);
        let max_show = if avail_h >= 94.0 { 4 } else if avail_h >= 66.0 { 3 } else { 2 };
        let show_n = items.len().min(max_show);
        let total_all_tok = active_agg.total.total_tokens().max(1);
        let total_all_usd = active_agg.total.cost.total_usd();
        let row_h = (avail_h / show_n as f32).clamp(21.5, 34.0);
        let w = bounds.right - bounds.left;
        let palette = [theme.accent, theme.output, theme.ram, theme.sage];
        let mut stat = FmtBuf::new();

        for (i, (fam, sess_cnt, c)) in items.into_iter().take(show_n).enumerate() {
            let y = bounds.top + i as f32 * row_h;
            let row_r = rect_f(bounds.left - 4.0, y - 1.5, w + 8.0, row_h.min(25.0));
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&row_r, mx, my)).unwrap_or(false);
            if hov {
                fill_round_rect(rt, row_r, 5.0, with_alpha(theme.text, 0.04));
            }
            stat.clear();
            let share = if self.cost_mode {
                let sh = if total_all_usd > 0.0 {
                    (c.cost.total_usd() / total_all_usd) as f32
                } else {
                    0.0
                };
                fmt_cost_buf(&mut stat, &c.cost, c.calls, human);
                let _ = write!(stat, " ({:.0}%) · {}会话", sh * 100.0, sess_cnt);
                sh
            } else {
                let sh = (c.total_tokens() as f64 / total_all_tok as f64) as f32;
                fmt_num_buf(&mut stat, c.total_tokens(), human);
                let _ = write!(stat, " ({:.0}%) · {}会话", sh * 100.0, sess_cnt);
                sh
            };
            draw_text(
                rt,
                fam.label_full(),
                &fonts.mono_small,
                rect_f(bounds.left, y, w * 0.44, 15.0),
                if hov { theme.accent } else { theme.text },
            );
            draw_text(
                rt,
                stat.as_str(),
                &fonts.mono_small_right,
                rect_f(bounds.left + w * 0.42, y, w * 0.58, 15.0),
                theme.sub,
            );
            fill_round_rect(rt, rect_f(bounds.left, y + 16.5, w, 3.0), 1.5, theme.grid);
            if share > 0.0 {
                fill_round_rect(
                    rt,
                    rect_f(bounds.left, y + 16.5, (w * share).max(3.0), 3.0),
                    1.5,
                    palette[i % palette.len()],
                );
            }
            self.hit_boxes.push(HitBox {
                rect: row_r,
                action: ClickAction::FilterSessions(SessionFilter::Agent(fam)),
            });
        }
    }
}
