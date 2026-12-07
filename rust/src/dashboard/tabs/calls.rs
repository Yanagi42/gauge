//! Tab 6 (L): Flat Reverse-Chronological Per-Call Ledger & Speed / Gap Diagnostics.

use chrono::{Datelike, Local, Timelike};
use std::fmt::Write as _;
use std::time::Instant;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;

use crate::d2d::{
    draw_line, draw_text, fill_round_rect, hit_rect, rect_f, stroke_round_rect, with_alpha,
    D2DFactories, DashFonts, Theme,
};
use crate::pricing::{fmt_usd_compact, fmt_usd_precise};
use crate::stats::{fmt_commas, fmt_gap, fmt_gen_ds_short, ScanSnapshot};

use super::super::format::{
    fmt_compact_buf, fmt_cost_buf, fmt_num_buf, format_source_tag, format_turn_thinking,
    str_prefix_chars, FmtBuf,
};
use super::super::types::{CallSort, ClickAction, HitBox};
use super::super::widgets::draw_vertical_scrollbar;
use super::super::DashboardView;

impl DashboardView {
    // ---------- Call Log Tab (one row per model call, newest first) ----------

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_calls_tab(
        &mut self,
        factories: &D2DFactories,
        rt: &ID2D1RenderTarget,
        fonts: &DashFonts,
        theme: &Theme,
        body: D2D_RECT_F,
        snapshot: &ScanSnapshot,
        human: bool,
    ) {
        struct CallDisp {
            key: (String, i64),
            time: FmtBuf,
            title: String,
            is_child: bool,
            model: &'static str,
            tools: String,
            tools_col: D2D1_COLOR_F,
            gen: FmtBuf,
            tps: FmtBuf,
            total_tok: u64,
            fresh_in: u64,
            out: u64,
            hit: FmtBuf,
            hit_col: D2D1_COLOR_F,
            cost: FmtBuf,
        }

        let bw = body.right - body.left;
        let bh = body.bottom - body.top;
        let detail_h = (bh * 0.30).clamp(88.0, 104.0);
        let top_c = rect_f(body.left, body.top, bw, (bh - detail_h - 12.0).max(140.0));
        fill_round_rect(rt, top_c, 10.0, theme.surface);
        stroke_round_rect(rt, top_c, 10.0, theme.border, 1.0);

        let (total_rows, init_sel_idx, first_key, sum, speed_out, speed_ds) =
            self.with_call_rows(Some(snapshot), |rows, sum, speed_out, speed_ds| {
                let sel_idx = self.selected_call_index(rows, Some(snapshot));
                let first_k = if sel_idx.is_none() && !rows.is_empty() {
                    Some(self.call_key(&rows[0], Some(snapshot)))
                } else {
                    None
                };
                (rows.len(), sel_idx, first_k, sum, speed_out, speed_ds)
            });
        let sel_idx = match init_sel_idx {
            Some(i) => Some(i),
            None => {
                if let Some(fk) = first_key {
                    self.selected_call = Some(fk);
                    Some(0)
                } else {
                    None
                }
            }
        };

        // ---- Header: title, count/cost summary, session chip, search, sort toggles ----
        draw_text(rt, "调用记录", &fonts.ui_section, rect_f(top_c.left + 16.0, top_c.top + 9.0, 66.0, 20.0), theme.text);
        let mut cnt_buf = FmtBuf::new();
        if total_rows == 0 {
            let _ = cnt_buf.write_str("0 次");
        } else {
            let _ = write!(cnt_buf, "{} 次 · 总 ", total_rows);
            fmt_compact_buf(&mut cnt_buf, sum.total_tokens());
            let _ = cnt_buf.write_str(" · ");
            fmt_cost_buf(&mut cnt_buf, &sum.cost, sum.calls, true);
            if speed_ds > 0 {
                let _ = write!(
                    cnt_buf,
                    " · 均速 {:.0} tok/s",
                    speed_out as f64 / (speed_ds as f64 / 10.0)
                );
            }
        }
        let cnt_w = (factories.measure_text_width_uncached(cnt_buf.as_str(), &fonts.ui_micro) + 6.0).clamp(44.0, 290.0);
        draw_text(rt, cnt_buf.as_str(), &fonts.ui_micro, rect_f(top_c.left + 80.0, top_c.top + 11.0, cnt_w, 16.0), theme.muted);

        let sorts = [
            (CallSort::Recent, "最新", 38.0),
            (CallSort::Cost, "费用", 38.0),
            (CallSort::Total, "总Token", 54.0),
            (CallSort::Input, "新输入", 46.0),
            (CallSort::Output, "输出", 38.0),
            (CallSort::Duration, "总耗时", 46.0),
        ];
        let mut sx = top_c.right - 14.0;
        for (so, lbl, sw) in sorts.iter().rev() {
            sx -= *sw + 4.0;
            let r = rect_f(sx, top_c.top + 8.0, *sw, 22.0);
            let act = self.call_sort == *so;
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r, mx, my)).unwrap_or(false);
            if act {
                fill_round_rect(rt, r, 5.0, theme.hover);
            } else if hov {
                fill_round_rect(rt, r, 5.0, with_alpha(theme.text, 0.04));
            }
            draw_text(rt, lbl, &fonts.ui_small_center, r, if act { theme.text } else if hov { theme.sub } else { theme.muted });
            self.hit_boxes.push(HitBox { rect: r, action: ClickAction::SelectCallSort(*so) });
        }

        let mut left_cursor = top_c.left + 84.0 + cnt_w;
        if let Some(cid) = self.call_session_filter.clone() {
            let disp = self
                .active_sessions(Some(snapshot))
                .iter()
                .chain(self.pinned_out_of_scope.iter())
                .find(|s| s.conversation_id == cid)
                .map(|s| self.format_session_title(Some(snapshot), s))
                .unwrap_or_else(|| self.format_session_id(Some(snapshot), &cid));
            let short = str_prefix_chars(&disp, 16);
            let ell = if short.len() < disp.len() { "…" } else { "" };
            let chip_lbl = format!("会话: {short}{ell}  ×");
            let max_w = (sx - 8.0 - left_cursor).max(0.0);
            if max_w >= 72.0 {
                let measured = factories.measure_text_width_uncached(&chip_lbl, &fonts.ui_small_center) + 18.0;
                let chip_w = measured.clamp(84.0, max_w.min(190.0));
                let chip_r = rect_f(left_cursor, top_c.top + 8.0, chip_w, 22.0);
                self.draw_ghost_btn(rt, fonts, theme, chip_r, &chip_lbl, true, ClickAction::ClearCallSessionFilter);
                left_cursor += chip_w + 6.0;
            }
        }

        let avail_search = sx - 8.0 - left_cursor;
        if avail_search >= 92.0 {
            let sw = avail_search.clamp(92.0, 210.0);
            let sr = rect_f(left_cursor, top_c.top + 8.0, sw, 22.0);
            let input_bg = if theme.is_dark {
                crate::d2d::rgb(20, 20, 22)
            } else {
                crate::d2d::rgb(246, 244, 241)
            };
            fill_round_rect(rt, sr, 5.5, input_bg);
            stroke_round_rect(
                rt,
                sr,
                5.5,
                if self.search_focused { theme.accent } else { theme.border },
                if self.search_focused { 1.2 } else { 0.9 },
            );
            let clear_w = if self.search_query.is_empty() { 0.0 } else { 18.0 };
            self.search_field_rect = Some(rect_f(sr.left + 6.0, sr.top + 3.0, (sw - 12.0 - clear_w).max(30.0), 16.0));
            if !self.search_query.is_empty() {
                let clr = rect_f(sr.right - 18.0, sr.top + 2.0, 16.0, 18.0);
                self.draw_ghost_btn(rt, fonts, theme, clr, "×", false, ClickAction::ClearSearch);
            }
        }

        // ---- Column geometry ----
        let rr_l = top_c.left + 10.0;
        let rr_w = bw - 24.0;
        let rx = rr_l + rr_w - 8.0;
        let list_y = top_c.top + 55.0;
        let row_h = 25.0;
        let vis = (((top_c.bottom - 8.0 - list_y) / row_h).floor() as usize).max(1);
        self.sessions_vis_rows = vis;
        self.max_scroll = total_rows.saturating_sub(vis);
        if self.scroll_rows > self.max_scroll {
            self.scroll_rows = self.max_scroll;
        }
        let scroll_rows = self.scroll_rows;

        const MCOLS: [(&str, f32, f32); 7] = [
            ("总耗时", 48.0, 4.0),
            ("tok/s", 42.0, 10.0),
            ("总Token", 62.0, 4.0),
            ("新输入", 56.0, 4.0),
            ("输出", 50.0, 10.0),
            ("命中率", 50.0, 4.0),
            ("费用", 60.0, 0.0),
        ];
        let mut mx = [0.0_f32; 7];
        let mut cx = rx;
        for i in (0..MCOLS.len()).rev() {
            cx -= MCOLS[i].1;
            mx[i] = cx;
            if i > 0 {
                cx -= MCOLS[i - 1].2;
            }
        }
        let mrect = |i: usize, y: f32, h: f32| rect_f(mx[i], y, MCOLS[i].1, h);
        let metrics_w = rx - mx[0] + 6.0;
        let time_x = rr_l + 8.0;
        let title_x = rr_l + 112.0;
        let avail = (rx - metrics_w - title_x - 12.0).max(160.0);
        let show_multi = self.has_non_antigravity;

        let (max_model_px, disp, sel_detail) = self.with_call_rows(Some(snapshot), |rows, _, _, _| {
            let max_model_px = rows
                .iter()
                .skip(scroll_rows)
                .take(vis)
                .map(|r| {
                    factories.measure_text_width(
                        self.call_session(r, Some(snapshot)).turns[r.turn_idx()].model_str(),
                        &fonts.mono_small,
                    )
                })
                .fold(96.0_f32, f32::max);

            let disp: Vec<CallDisp> = rows
                .iter()
                .skip(scroll_rows)
                .take(vis)
                .map(|r| {
                    let s = self.call_session(r, Some(snapshot));
                    let ti = r.turn_idx();
                    let t = &s.turns[ti];
                    let base_title = self.format_session_title(Some(snapshot), s);
                    let src_tag = format_source_tag(s.source, show_multi);
                    let title = if !s.is_subagent && src_tag.is_none() {
                        base_title.into_owned()
                    } else {
                        let mut full = String::with_capacity(base_title.len() + 16);
                        if s.is_subagent {
                            full.push_str("↳ ");
                        }
                        if let Some(tag) = src_tag {
                            let _ = write!(full, "[{tag}] ");
                        }
                        full.push_str(&base_title);
                        full
                    };
                    let ctx = t.total_input();
                    let rate = t.cache_hit_rate();
                    let is_miss = ti > 0 && !t.is_checkpoint() && ctx >= 30_000 && rate < 50.0;
                    let hit_col = if t.is_checkpoint() || ti == 0 {
                        theme.muted
                    } else if is_miss {
                        theme.danger
                    } else if rate >= 85.0 {
                        theme.sage
                    } else {
                        theme.sub
                    };
                    let tools_col = if t.is_checkpoint() {
                        theme.warn
                    } else if !t.has_tools() {
                        theme.muted
                    } else {
                        theme.sub
                    };
                    let mut time_buf = FmtBuf::new();
                    if let Some(u) = t.timestamp_utc() {
                        let lt = u.with_timezone(&Local);
                        let _ = write!(
                            time_buf,
                            "{:02}/{:02} {:02}:{:02}:{:02}",
                            lt.month(),
                            lt.day(),
                            lt.hour(),
                            lt.minute(),
                            lt.second()
                        );
                    } else {
                        let _ = time_buf.write_str("-");
                    }
                    let mut gen_buf = FmtBuf::new();
                    match t.gen_ds() {
                        Some(ds) => {
                            let secs = ds as u64 / 10;
                            let frac = ds as u64 % 10;
                            if secs < 60 {
                                if frac == 0 {
                                    let _ = write!(gen_buf, "{secs}s");
                                } else {
                                    let _ = write!(gen_buf, "{secs}.{frac}s");
                                }
                            } else {
                                let whole = ((ds as u64) + 5) / 10;
                                if whole < 3600 {
                                    let m = whole / 60;
                                    let rem = whole % 60;
                                    if rem == 0 {
                                        let _ = write!(gen_buf, "{m}m");
                                    } else {
                                        let _ = write!(gen_buf, "{m}m{rem}s");
                                    }
                                } else {
                                    let h = whole / 3600;
                                    let m = (whole % 3600) / 60;
                                    if m == 0 {
                                        let _ = write!(gen_buf, "{h}h");
                                    } else {
                                        let _ = write!(gen_buf, "{h}h{m}m");
                                    }
                                }
                            }
                        }
                        None => {
                            let _ = gen_buf.write_str("-");
                        }
                    }
                    let mut tps_buf = FmtBuf::new();
                    match t.output_tps() {
                        Some(v) => {
                            let _ = write!(tps_buf, "{v:.0}");
                        }
                        None => {
                            let _ = tps_buf.write_str("-");
                        }
                    }
                    let mut hit_buf = FmtBuf::new();
                    if t.is_checkpoint() {
                        let _ = hit_buf.write_str("-");
                    } else {
                        let _ = write!(hit_buf, "{rate:.1}%");
                    }
                    let mut cost_buf = FmtBuf::new();
                    let cost_b = t.cost_breakdown();
                    fmt_cost_buf(&mut cost_buf, &cost_b, 1, human);
                    CallDisp {
                        key: (s.conversation_id.clone(), t.step_index()),
                        time: time_buf,
                        title,
                        is_child: s.is_subagent,
                        model: t.model_str(),
                        tools: Self::call_tools_label(&s.tool_pool, t, 3),
                        tools_col,
                        gen: gen_buf,
                        tps: tps_buf,
                        total_tok: t.total_tokens(),
                        fresh_in: t.input_tokens() + t.cache_write_tokens(),
                        out: t.output_tokens(),
                        hit: hit_buf,
                        hit_col,
                        cost: cost_buf,
                    }
                })
                .collect();

            let sel_detail = sel_idx.and_then(|i| rows.get(i)).map(|r| {
                let s = self.call_session(r, Some(snapshot));
                let t = &s.turns[r.turn_idx()];
                let time = t
                    .timestamp_utc()
                    .map(|u| u.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|| "-".into());
                let kind = if t.is_checkpoint() { " · 上下文压缩" } else { "" };
                let src_prefix = format_source_tag(s.source, show_multi)
                    .map(|tag| format!("[{tag}] "))
                    .unwrap_or_default();
                let hdr = format!("调用详情 · {src_prefix}{} · Step #{}{}", self.format_session_title(Some(snapshot), s), t.step_index(), kind);
                let cost_b = t.cost_breakdown();
                let cost = if cost_b.is_fully_unpriced(1) {
                    "费用 - (未定价)".to_string()
                } else {
                    format!(
                        "费用 {} (入{} / 缓{} / 出{})",
                        fmt_usd_precise(cost_b.total_usd()),
                        fmt_usd_compact(cost_b.input_plus_write_usd()),
                        fmt_usd_compact(cost_b.cache_read_usd),
                        fmt_usd_compact(cost_b.output_usd),
                    )
                };
                let mut line_cost = format!("{} · {} · {}", time, t.model_str(), cost);
                match (t.gen_ds(), t.output_tps()) {
                    (Some(ds), Some(v)) if t.is_stream_decode_tps() => {
                        line_cost.push_str(&format!(
                            " · 流式解码 {} · {:.0} tok/s(扣首字)",
                            fmt_gen_ds_short(ds),
                            v
                        ))
                    }
                    (Some(ds), Some(v)) => {
                        line_cost.push_str(&format!(
                            " · 端到端 {} · {:.0} tok/s(含等待/思考)",
                            fmt_gen_ds_short(ds),
                            v
                        ))
                    }
                    (Some(ds), None) => {
                        line_cost.push_str(&format!(" · 总耗时 {}", fmt_gen_ds_short(ds)))
                    }
                    (None, _) => {}
                }
                if let Some(g) = r.gap_secs().map(fmt_gap).filter(|g| !g.is_empty()) {
                    line_cost.push_str(&format!(" · 距上一步 {g}"));
                }
                if let Some(th) = format_turn_thinking(t) {
                    line_cost.push_str(&format!(" · 思考 {th}"));
                }
                let mut line_tok = format!(
                    "总 Token {} · 新输入 {} · 输出 {} · 缓存读 {} ({:.1}%)",
                    fmt_commas(t.total_tokens()),
                    fmt_commas(t.input_tokens()),
                    fmt_commas(t.output_tokens()),
                    fmt_commas(t.cache_read_tokens()),
                    t.cache_hit_rate(),
                );
                if t.cache_write_tokens() > 0 {
                    line_tok.push_str(&format!(" · 缓存写 {}", fmt_commas(t.cache_write_tokens())));
                }
                let ws = self.format_workspace_short(Some(snapshot), &s.workspace);
                if !ws.is_empty() {
                    line_tok.push_str(&format!(" · {ws}"));
                }
                let line_tools = if !t.has_tools() {
                    if t.is_checkpoint() { "工具   : 无（上下文压缩步骤）".to_string() } else { "工具   : 无（纯回复 / 思考）".to_string() }
                } else {
                    format!("工具({}): {}", t.tool_count(), Self::call_tools_label(&s.tool_pool, t, usize::MAX))
                };
                (s.conversation_id.clone(), hdr, line_cost, line_tok, line_tools)
            });

            (max_model_px, disp, sel_detail)
        });

        let model_w = (max_model_px + 8.0).clamp(96.0, (avail * 0.34).max(96.0).min(176.0));
        let flex = (avail - model_w - 12.0).max(80.0);
        let title_w = flex * 0.52;
        let model_x = title_x + title_w + 6.0;
        let tools_x = model_x + model_w + 6.0;
        let tools_w = (rx - metrics_w - 6.0 - tools_x).max(40.0);

        let hdr_y = top_c.top + 32.0;
        let hdr_h = 19.0;
        draw_text(rt, "时间", &fonts.ui_micro, rect_f(time_x, hdr_y, 100.0, hdr_h), theme.muted);
        draw_text(rt, "会话", &fonts.ui_micro, rect_f(title_x, hdr_y, title_w, hdr_h), theme.muted);
        draw_text(rt, "模型", &fonts.ui_micro, rect_f(model_x, hdr_y, model_w, hdr_h), theme.muted);
        draw_text(rt, "工具", &fonts.ui_micro, rect_f(tools_x, hdr_y, tools_w, hdr_h), theme.muted);
        for (i, (lbl, _, _)) in MCOLS.iter().enumerate() {
            draw_text(rt, lbl, &fonts.ui_small_right, mrect(i, hdr_y, hdr_h), theme.muted);
        }
        draw_line(rt, top_c.left + 14.0, top_c.top + 52.0, top_c.right - 14.0, top_c.top + 52.0, theme.border, 1.0);

        if disp.is_empty() {
            let empty_txt = if !self.search_query.trim().is_empty() || self.call_session_filter.is_some() {
                "无匹配调用 · 清空搜索或点击会话标签取消筛选"
            } else {
                "当前范围暂无调用记录 · 可在右上角切换 7天 / 30天 / 全部"
            };
            draw_text(
                rt,
                empty_txt,
                &fonts.ui_reg_center,
                rect_f(top_c.left, list_y, bw, (top_c.bottom - list_y).max(30.0)),
                theme.muted,
            );
        } else {
            let mut num_buf = FmtBuf::new();
            for (vi, d) in disp.into_iter().enumerate() {
                let ry = list_y + vi as f32 * row_h;
                let rr = rect_f(rr_l, ry, rr_w, row_h - 2.0);
                let cell_h = row_h - 2.0;
                let sel = sel_idx == Some(scroll_rows + vi);
                let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&rr, mx, my)).unwrap_or(false);
                if sel {
                    fill_round_rect(rt, rr, 6.0, theme.hover);
                    fill_round_rect(rt, rect_f(rr.left, rr.top + 5.0, 2.5, rr.bottom - rr.top - 10.0), 1.25, theme.accent);
                } else if hov {
                    fill_round_rect(rt, rr, 6.0, with_alpha(theme.text, 0.04));
                }
                draw_text(rt, d.time.as_str(), &fonts.mono_small, rect_f(time_x, ry, 100.0, cell_h), theme.sub);
                draw_text(
                    rt,
                    &d.title,
                    &fonts.ui_reg,
                    rect_f(title_x, ry, title_w, cell_h),
                    if d.is_child { theme.sub } else { theme.text },
                );
                draw_text(rt, &d.model, &fonts.mono_small, rect_f(model_x, ry, model_w, cell_h), theme.muted);
                draw_text(rt, &d.tools, &fonts.mono_small, rect_f(tools_x, ry, tools_w, cell_h), d.tools_col);
                draw_text(rt, d.gen.as_str(), &fonts.mono_small_right, mrect(0, ry, cell_h), theme.muted);
                draw_text(rt, d.tps.as_str(), &fonts.mono_small_right, mrect(1, ry, cell_h), theme.sub);
                num_buf.clear();
                fmt_num_buf(&mut num_buf, d.total_tok, human);
                draw_text(
                    rt,
                    num_buf.as_str(),
                    if self.cost_mode { &fonts.mono_small_right } else { &fonts.mono_med_right },
                    mrect(2, ry, cell_h),
                    if self.cost_mode { theme.sub } else { theme.text },
                );
                let driver_col = if self.cost_mode { theme.sub } else { theme.text };
                num_buf.clear();
                fmt_num_buf(&mut num_buf, d.fresh_in, human);
                draw_text(rt, num_buf.as_str(), &fonts.mono_small_right, mrect(3, ry, cell_h), driver_col);
                num_buf.clear();
                fmt_num_buf(&mut num_buf, d.out, human);
                draw_text(rt, num_buf.as_str(), &fonts.mono_small_right, mrect(4, ry, cell_h), driver_col);
                draw_text(rt, d.hit.as_str(), &fonts.mono_small_right, mrect(5, ry, cell_h), d.hit_col);
                draw_text(
                    rt,
                    d.cost.as_str(),
                    if self.cost_mode { &fonts.mono_med_right } else { &fonts.mono_small_right },
                    mrect(6, ry, cell_h),
                    if self.cost_mode { theme.text } else { theme.output },
                );
                self.hit_boxes.push(HitBox {
                    rect: rr,
                    action: ClickAction::SelectCall(d.key.0, d.key.1),
                });
            }

            self.scrollbar = draw_vertical_scrollbar(
                rt,
                theme,
                top_c.right,
                list_y,
                top_c.bottom - 10.0,
                vis,
                total_rows,
                scroll_rows,
                self.max_scroll,
                self.mouse_dip,
                self.scrollbar_drag_grab_y.is_some(),
            );
        }

        // ---- Bottom: selected call detail ----
        let bot_c = rect_f(body.left, top_c.bottom + 12.0, bw, (body.bottom - top_c.bottom - 12.0).max(80.0));
        fill_round_rect(rt, bot_c, 10.0, theme.surface);
        stroke_round_rect(rt, bot_c, 10.0, theme.border, 1.0);

        let Some((cid, hdr, line_cost, line_tok, line_tools)) = sel_detail else {
            draw_text(rt, "点击上方任意一次调用查看 Token、费用与工具明细", &fonts.ui_reg_center, bot_c, theme.muted);
            return;
        };

        let copied = self.call_copied_until.map(|t| Instant::now() < t).unwrap_or(false);
        let copy_r = rect_f(bot_c.right - 72.0, bot_c.top + 9.0, 58.0, 18.0);
        self.draw_ghost_btn(rt, fonts, theme, copy_r, if copied { "已复制" } else { "复制明细" }, copied, ClickAction::CopyCallDetail);
        let sess_r = rect_f(copy_r.left - 78.0, bot_c.top + 9.0, 72.0, 18.0);
        self.draw_ghost_btn(rt, fonts, theme, sess_r, "所属会话 ›", true, ClickAction::InspectSession(cid));

        let text_w = (sess_r.left - 8.0 - bot_c.left - 16.0).max(120.0);
        draw_text(rt, &hdr, &fonts.ui_section, rect_f(bot_c.left + 16.0, bot_c.top + 8.0, text_w, 20.0), theme.text);
        let full_w = (bw - 32.0).max(120.0);
        draw_text(rt, &line_cost, &fonts.mono_small, rect_f(bot_c.left + 16.0, bot_c.top + 32.0, full_w, 16.0), theme.sub);
        draw_text(rt, &line_tok, &fonts.mono_small, rect_f(bot_c.left + 16.0, bot_c.top + 50.0, full_w, 16.0), theme.sub);
        draw_text(rt, &line_tools, &fonts.mono_small, rect_f(bot_c.left + 16.0, bot_c.top + 68.0, full_w, 16.0), theme.muted);
    }

}
