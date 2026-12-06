//! Tab 5: Session Explorer, Live Search, Subagent Grouping, Turn Bar Chart & Resume Controls.

use chrono::{DateTime, Local, Utc};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;

use crate::d2d::{
    draw_editorial_bars, draw_line, draw_text, editorial_bar_label_stride, fill_round_rect,
    hit_rect, rect_f, stroke_round_rect, with_alpha, BarItem, D2DFactories, DashFonts, Theme,
};
use crate::health::ActiveSessionHealth;
use crate::launcher::{
    classify_resume_capability, find_resumable_parent, normalize_workspace_path_str,
    validate_conversation_id, BlockedReason,
};
use crate::pricing::{fmt_cost, fmt_cost_compact, fmt_usd_compact, fmt_usd_precise, PricingCatalog};
use crate::quota::AlertSeverity;
use crate::stats::{
    fmt_commas, fmt_compact, fmt_duration_short, fmt_gap, turn_tool_ids_from_pool, ScanSnapshot,
    SessionInfo, SessionSort, StrId, TurnRecord,
};

use super::super::filter::{slice_session, SessionFilter};
use super::super::format::{
    fmt_cost_buf, fmt_relative_time_cn, format_source_tag, format_turn_thinking, FmtBuf,
};
use super::super::types::{
    ClickAction, DiscretePlot, HitBox, ScrollbarGeom, SessionDetailCache, SessionDetailKey,
};
use super::super::widgets::{
    cache_hit_color, draw_session_metric_cells, draw_session_status_dot, draw_vertical_scrollbar,
    session_metric_columns, SESSION_METRIC_LABELS,
};
use super::super::DashboardView;

impl DashboardView {
    // ---------- Tab 4: Session Explorer + Per-Session Cache Hit Rate & Turn Anatomy ----------

    #[allow(clippy::too_many_arguments)]
    pub(in crate::dashboard) fn draw_sessions_tab(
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
        let bh = body.bottom - body.top;
        let top_h = (bh * 0.48).clamp(160.0, 265.0);
        let top_c = rect_f(body.left, body.top, bw, top_h);
        fill_round_rect(rt, top_c, 10.0, theme.surface);
        stroke_round_rect(rt, top_c, 10.0, theme.border, 1.0);

        let (sorted_len, auto_sel) = self.with_display_sessions_for_tab(Some(snapshot), |sorted| {
            let keep = self
                .selected_session
                .as_deref()
                .is_some_and(|id| sorted.iter().any(|r| self.row_session(r, Some(snapshot)).conversation_id == id));
            let next = if keep {
                None
            } else {
                Some(sorted.first().map(|r| self.row_session(r, Some(snapshot)).conversation_id.clone()))
            };
            (sorted.len(), next)
        });
        if let Some(new_sel) = auto_sel {
            self.selected_session = new_sel;
        }
        let (root_total, sub_total) = self.session_split_counts(Some(snapshot));
        let pinned_total = self.pinned_ids.len();

        draw_text(rt, "会话记录", &fonts.ui_section, rect_f(top_c.left + 16.0, top_c.top + 9.0, 66.0, 20.0), theme.text);
        let mut cnt_buf = FmtBuf::new();
        if self.session_filter.is_some() || self.pinned_only {
            let _ = write!(cnt_buf, "{} 条", sorted_len);
        } else if self.group_subagents && sub_total > 0 {
            let _ = write!(cnt_buf, "{} 主 (+{}子)", root_total, sub_total);
        } else if sub_total > 0 {
            let _ = write!(cnt_buf, "{} 个 ({}子)", sorted_len, sub_total);
        } else {
            let _ = write!(cnt_buf, "{} 个", sorted_len);
        }
        let cnt_w = (factories.measure_text_width_uncached(cnt_buf.as_str(), &fonts.ui_micro) + 6.0).clamp(42.0, 102.0);
        draw_text(
            rt,
            cnt_buf.as_str(),
            &fonts.ui_micro,
            rect_f(top_c.left + 80.0, top_c.top + 11.0, cnt_w, 16.0),
            theme.muted,
        );

        let sorts = [
            (SessionSort::Recent, "最近", 38.0),
            (SessionSort::Cost, "费用", 38.0),
            (SessionSort::TotalTokens, "总Token", 54.0),
            (SessionSort::FreshInput, "新输入", 46.0),
            (SessionSort::Output, "输出", 38.0),
            (SessionSort::HitRateLow, "命中低→高", 64.0),
        ];
        let mut sx = top_c.right - 14.0;
        for (so, lbl, sw) in sorts.iter().rev() {
            sx -= *sw + 4.0;
            let r = rect_f(sx, top_c.top + 8.0, *sw, 22.0);
            let act = self.sort == *so;
            let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&r, mx, my)).unwrap_or(false);
            if act {
                fill_round_rect(rt, r, 5.0, theme.hover);
            } else if hov {
                fill_round_rect(rt, r, 5.0, with_alpha(theme.text, 0.04));
            }
            draw_text(rt, lbl, &fonts.ui_small_center, r, if act { theme.text } else if hov { theme.sub } else { theme.muted });
            self.hit_boxes.push(HitBox { rect: r, action: ClickAction::SelectSort(*so) });
        }

        let mut left_cursor = top_c.left + 84.0 + cnt_w;

        // Pinned-only quick filter chip (shown whenever at least 1 pinned session exists)
        if pinned_total > 0 {
            let mut pin_buf = FmtBuf::new();
            let _ = write!(pin_buf, "★置顶 {}", pinned_total);
            let pin_w = (factories.measure_text_width_uncached(pin_buf.as_str(), &fonts.ui_small_center) + 14.0).clamp(56.0, 78.0);
            if left_cursor + pin_w + 8.0 < sx {
                let pin_r = rect_f(left_cursor, top_c.top + 8.0, pin_w, 22.0);
                self.draw_ghost_btn(
                    rt,
                    fonts,
                    theme,
                    pin_r,
                    pin_buf.as_str(),
                    self.pinned_only,
                    ClickAction::TogglePinnedOnly,
                );
                if self.pinned_only {
                    stroke_round_rect(rt, pin_r, 6.0, with_alpha(theme.accent, 0.65), 0.9);
                }
                left_cursor += pin_w + 6.0;
            }
        }

        // Subagent grouping toggle button (shown when enough space remains for search box)
        if sub_total > 0 || !self.group_subagents {
            let grp_lbl = if self.group_subagents { "子会话:归组" } else { "子会话:独立" };
            let grp_w = 76.0;
            let reserve_for_search = if self.session_filter.is_some() { 184.0 } else { 102.0 };
            if left_cursor + grp_w + reserve_for_search < sx {
                let grp_r = rect_f(left_cursor, top_c.top + 8.0, grp_w, 22.0);
                self.draw_ghost_btn(
                    rt,
                    fonts,
                    theme,
                    grp_r,
                    grp_lbl,
                    !self.group_subagents,
                    ClickAction::ToggleGroupSubagents,
                );
                left_cursor += grp_w + 6.0;
            }
        }

        // Dismissible drill-down filter chip (precisely measured so long model names don't clip!)
        if let Some(f) = self.session_filter.clone() {
            let chip_lbl = if self.privacy_mode {
                self.with_redactor(Some(snapshot), |r| f.label(Some(r)))
            } else {
                f.label(None)
            };
            let max_w = (sx - 8.0 - left_cursor).max(0.0);
            if max_w >= 72.0 {
                let measured = factories.measure_text_width_uncached(&chip_lbl, &fonts.ui_small_center) + 18.0;
                let est_w = measured.clamp(84.0, max_w.min(168.0));
                let chip_r = rect_f(left_cursor, top_c.top + 8.0, est_w, 22.0);
                self.draw_ghost_btn(rt, fonts, theme, chip_r, &chip_lbl, true, ClickAction::ClearSessionFilter);
                left_cursor += est_w + 6.0;
            }
        }

        // Inline search box (shortcut `/`, filters title / ID / workspace / model / tools)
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

        let rr_l = top_c.left + 10.0;
        let rr_w = bw - 24.0;
        let rx = rr_l + rr_w - 8.0;
        let list_y = top_c.top + 55.0;
        let row_h = 28.0;
        let vis = (((top_c.bottom - 8.0 - list_y) / row_h).floor() as usize).max(1);
        self.sessions_vis_rows = vis;
        self.max_scroll = sorted_len.saturating_sub(vis);
        if self.scroll_rows > self.max_scroll {
            self.scroll_rows = self.max_scroll;
        }
        let scroll_rows = self.scroll_rows;
        let max_scroll = self.max_scroll;
        let show_multi = self.has_non_antigravity;
        let sb_dragging = self.scrollbar_drag_grab_y.is_some();

        let (new_row_rects, new_hits, new_sb) = self.with_display_sessions_for_tab(Some(snapshot), |sorted| {
            let mut row_rects_out = Vec::with_capacity(vis);
            let mut hits_out = Vec::with_capacity(vis * 2);
            let mut sb_out: Option<ScrollbarGeom> = None;

            // Dynamically size model column to fit long model names cleanly
            let max_model_px = sorted
                .iter()
                .skip(scroll_rows)
                .take(vis)
                .map(|r| factories.measure_text_width(&r.primary_model, &fonts.mono_small_right))
                .fold(124.0_f32, f32::max);
            let model_cap = (rr_w * 0.24).clamp(138.0, 206.0);
            let model_w = (max_model_px + 8.0).clamp(124.0, model_cap);
            let (sm_x, sm_w, metrics_w) = session_metric_columns(rx);
            let sm_rect = |i: usize, y: f32, h: f32| rect_f(sm_x[i], y, sm_w[i], h);
            let model_x = rx - metrics_w - model_w;
            let time_x = rr_l + 36.0;
            let title_x = rr_l + 96.0;
            let title_w = (model_x - 10.0 - title_x).max(96.0);

            // Column headers
            let hdr_y = top_c.top + 32.0;
            let hdr_h = 19.0;
            draw_text(rt, "时间", &fonts.ui_micro, rect_f(time_x, hdr_y, 56.0, hdr_h), theme.muted);
            draw_text(rt, "会话 / 项目", &fonts.ui_micro, rect_f(title_x, hdr_y, title_w, hdr_h), theme.muted);
            draw_text(rt, "模型", &fonts.ui_small_right, rect_f(model_x, hdr_y, model_w, hdr_h), theme.muted);
            for (i, lbl) in SESSION_METRIC_LABELS.iter().enumerate() {
                draw_text(rt, lbl, &fonts.ui_small_right, sm_rect(i, hdr_y, hdr_h), theme.muted);
            }
            draw_line(rt, top_c.left + 14.0, top_c.top + 52.0, top_c.right - 14.0, top_c.top + 52.0, theme.border, 1.0);

            if sorted.is_empty() {
                let empty_txt = if self.pinned_only {
                    "当前筛选条件下无置顶会话 · 点击上方「★置顶」或清除搜索查看全部"
                } else if self.session_filter.is_some() {
                    "当前筛选条件下无匹配会话 · 点击上方筛选标签或按 Backspace 清除"
                } else {
                    "当前范围暂无会话 · 可在右上角切换 7天 / 30天 / 全部"
                };
                draw_text(
                    rt,
                    empty_txt,
                    &fonts.ui_reg_center,
                    rect_f(top_c.left, list_y, bw, (top_c.bottom - list_y).max(30.0)),
                    theme.muted,
                );
            } else {
                let mut prev_was_pinned = false;
                for (vi, row) in sorted.iter().skip(scroll_rows).take(vis).enumerate() {
                    let s = self.row_session(row, Some(snapshot));
                    let ry = list_y + vi as f32 * row_h;
                    let cell_h = row_h - 2.0;
                    let rr = rect_f(rr_l, ry, rr_w, cell_h);
                    let sel = self.selected_session.as_deref() == Some(s.conversation_id.as_str());
                    let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&rr, mx, my)).unwrap_or(false);

                    // Soft divider separating pinned block from regular rows
                    if vi > 0 && prev_was_pinned && !row.is_pinned {
                        draw_line(
                            rt,
                            top_c.left + 16.0,
                            ry - 1.0,
                            top_c.right - 16.0,
                            ry - 1.0,
                            theme.border,
                            1.0,
                        );
                    }
                    prev_was_pinned = row.is_pinned;

                    if sel {
                        fill_round_rect(rt, rr, 6.0, theme.hover);
                        fill_round_rect(rt, rect_f(rr.left, rr.top + 5.0, 2.5, cell_h - 10.0), 1.25, theme.accent);
                    } else if hov {
                        fill_round_rect(rt, rr, 6.0, with_alpha(theme.text, 0.04));
                    }

                    // 28 DIP left gutter: live/recent status dot + clickable pin star
                    let cy = ry + cell_h * 0.5;
                    draw_session_status_dot(rt, theme, rr_l + 10.5, cy, s, row.last_time, now_local);
                    let star_r = rect_f(rr_l + 16.0, ry + 3.0, 18.0, cell_h - 6.0);
                    let star_hov = self.mouse_dip.map(|(mx, my)| hit_rect(&star_r, mx, my)).unwrap_or(false);
                    if row.is_pinned || hov || sel {
                        if star_hov {
                            fill_round_rect(rt, star_r, 4.5, theme.accent_soft);
                        }
                        let (glyph, col) = if row.is_pinned {
                            ("★", theme.accent)
                        } else if star_hov {
                            ("☆", theme.accent)
                        } else {
                            ("☆", theme.muted)
                        };
                        draw_text(rt, glyph, &fonts.ui_small_center, star_r, col);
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
                    let ws_badge = {
                        let ws = self.format_workspace_short(Some(snapshot), &s.workspace);
                        if ws.is_empty() { None } else { Some(ws) }
                    };

                    draw_text(
                        rt,
                        &t_str,
                        &fonts.mono_small,
                        rect_f(time_x, ry, 56.0, cell_h),
                        if row.out_of_scope { theme.muted } else { theme.sub },
                    );

                    // Compute trailing pill budgets cleanly: Title [workspace] [+N子]
                    let mut reserved = 0.0_f32;
                    let sub_w = if has_sub_badge {
                        Some((factories.measure_text_width(sub_buf.as_str(), &fonts.ui_small_center) + 10.0).ceil())
                    } else {
                        None
                    };
                    if let Some(sw) = sub_w {
                        if title_w > sw + 56.0 {
                            reserved += sw + 5.0;
                        }
                    }
                    let ws_w = ws_badge.as_deref().and_then(|w| {
                        let nat = (factories.measure_text_width(w, &fonts.ui_micro) + 10.0).ceil();
                        let capped = nat.min(104.0);
                        if title_w - reserved > capped + 76.0 {
                            Some(capped)
                        } else {
                            None
                        }
                    });
                    if let Some(ww) = ws_w {
                        reserved += ww + 5.0;
                    }
                    let actual_title_w = (title_w - reserved).max(40.0);
                    draw_text(
                        rt,
                        &title_disp,
                        &fonts.ui_reg,
                        rect_f(title_x, ry, actual_title_w, cell_h),
                        if row.is_child_row { theme.sub } else { theme.text },
                    );

                    if ws_w.is_some() || sub_w.is_some() {
                        let nat_title = factories.measure_text_width(&title_disp, &fonts.ui_reg);
                        let mut pill_x = title_x + nat_title.min(actual_title_w) + 6.0;
                        let pill_y = ry + (cell_h - 16.0) * 0.5;
                        if let (Some(ws), Some(ww)) = (ws_badge.as_deref(), ws_w) {
                            let wr = rect_f(pill_x, pill_y, ww, 16.0);
                            fill_round_rect(rt, wr, 5.0, theme.surface_subtle);
                            stroke_round_rect(rt, wr, 5.0, theme.border, 0.7);
                            draw_text(rt, ws, &fonts.ui_micro, rect_f(wr.left + 5.0, wr.top, ww - 10.0, 16.0), theme.sub);
                            pill_x += ww + 5.0;
                        }
                        if let Some(sw) = sub_w {
                            if pill_x + sw <= title_x + title_w + 2.0 {
                                let br = rect_f(pill_x, pill_y, sw, 16.0);
                                fill_round_rect(rt, br, 8.0, with_alpha(theme.accent, 0.14));
                                draw_text(rt, sub_buf.as_str(), &fonts.ui_small_center, br, theme.accent);
                            }
                        }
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
                        action: ClickAction::SelectSession(cid.clone()),
                    });
                    // Push pin star hitbox AFTER row hitbox so reverse-order hit_test_click hits star first.
                    hits_out.push(HitBox {
                        rect: star_r,
                        action: ClickAction::TogglePinSession(cid),
                    });
                }

                sb_out = draw_vertical_scrollbar(
                    rt,
                    theme,
                    top_c.right,
                    list_y,
                    top_c.bottom - 10.0,
                    vis,
                    sorted.len(),
                    scroll_rows,
                    max_scroll,
                    self.mouse_dip,
                    sb_dragging,
                );
            }
            (row_rects_out, hits_out, sb_out)
        });
        self.session_row_rects.extend(new_row_rects);
        self.hit_boxes.extend(new_hits);
        self.scrollbar = new_sb;

        // Bottom: Session Action Header + Meta/Legend + Turn-by-Turn Context Anatomy
        let bot_c = rect_f(body.left, top_c.bottom + 12.0, bw, (body.bottom - top_c.bottom - 12.0).max(140.0));
        fill_round_rect(rt, bot_c, 10.0, theme.surface);
        stroke_round_rect(rt, bot_c, 10.0, theme.border, 1.0);

        let active_sessions = self.active_sessions(Some(snapshot));
        let found_loc = self.selected_session.as_deref().and_then(|id| {
            if let Some(idx) = active_sessions.iter().position(|s| s.conversation_id == id) {
                Some((false, idx))
            } else {
                self.pinned_out_of_scope
                    .iter()
                    .position(|s| s.conversation_id == id)
                    .map(|idx| (true, idx))
            }
        });

        if let (Some(sel_id), Some((is_oos, sess_idx))) = (self.selected_session.as_deref(), found_loc) {
            let sess_ptr = active_sessions.as_ptr() as usize;
            let sess_len = active_sessions.len();
            let snap_sess_len = snapshot.sessions.len();
            let need_rebuild = self
                .session_detail_cache
                .borrow()
                .as_ref()
                .is_none_or(|c| {
                    c.key.data_gen != self.data_gen
                        || c.key.sess_ptr != sess_ptr
                        || c.key.sess_len != sess_len
                        || c.key.snap_sess_len != snap_sess_len
                        || c.key.selected_cid != sel_id
                        || c.key.session_filter != self.session_filter
                });
            if need_rebuild {
                let detail_key = SessionDetailKey {
                    data_gen: self.data_gen,
                    sess_ptr,
                    sess_len,
                    snap_sess_len,
                    selected_cid: sel_id.to_string(),
                    session_filter: self.session_filter.clone(),
                };
                let raw_s = if is_oos {
                    &self.pinned_out_of_scope[sess_idx]
                } else {
                    &active_sessions[sess_idx]
                };
                let sliced_override = if !is_oos {
                    self.slicing_filter().and_then(|f| slice_session(raw_s, f))
                } else {
                    None
                };
                let eff = sliced_override.as_ref().unwrap_or(raw_s);
                let (sub_cnt, sub_agg) = self.count_subagents_of(&eff.conversation_id, Some(snapshot));
                let cap = classify_resume_capability(eff, &snapshot.sessions);
                let valid_id = validate_conversation_id(&eff.conversation_id);
                let direct_ok = cap.is_direct_resumable() && valid_id;
                let blocked_msg: &'static str = if !valid_id {
                    BlockedReason::InvalidConversationId.message_cn()
                } else {
                    cap.disabled_reason_cn()
                        .or_else(|| cap.blocked_reason().map(BlockedReason::message_cn))
                        .unwrap_or("该会话不支持终端恢复")
                };
                let resumable_parent_id = find_resumable_parent(eff, &snapshot.sessions)
                    .map(|p| p.conversation_id.clone());
                let has_ws = normalize_workspace_path_str(&eff.workspace).is_some();
                let compaction_count = eff.compaction_count as usize;
                let (cache_miss_count, _) = eff.cache_miss_stats();
                let active_duration_secs = eff.active_duration_secs();
                let thinking_turns = eff.thinking_turns as usize;
                let mut tools_vec: Vec<(String, u64)> = eff.tool_counts().into_iter().collect();
                tools_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let top_tools_str = if !tools_vec.is_empty() {
                    let top_t: Vec<String> = tools_vec
                        .into_iter()
                        .take(2)
                        .map(|(n, c)| format!("{n}×{c}"))
                        .collect();
                    top_t.join("/")
                } else {
                    String::new()
                };
                let health_model = snapshot
                    .active_health
                    .as_ref()
                    .filter(|h| h.conversation_id == eff.conversation_id && sliced_override.is_none())
                    .cloned()
                    .or_else(|| {
                        let cat = PricingCatalog::new(None);
                        let mut hm = ActiveSessionHealth::from_session(eff, &cat)?;
                        if let Some(row) = snapshot.pricing_rows.iter().find(|r| {
                            r.source.is_custom() && r.model.eq_ignore_ascii_case(&hm.model)
                        }) {
                            if let Some(custom_rate) = row.rate {
                                hm.cur_rate = Some(custom_rate);
                                hm.compact_rate = Some(custom_rate);
                                hm.fresh_rate = Some(custom_rate);
                            }
                        }
                        Some(hm)
                    });
                *self.session_detail_cache.borrow_mut() = Some(SessionDetailCache {
                    key: detail_key,
                    sliced_override,
                    sub_cnt,
                    sub_agg,
                    direct_ok,
                    blocked_msg,
                    resumable_parent_id,
                    has_ws,
                    compaction_count,
                    cache_miss_count,
                    active_duration_secs,
                    thinking_turns,
                    top_tools_str,
                    health_model,
                });
            }

            let detail_cache = self.session_detail_cache.borrow();
            let det = detail_cache.as_ref().expect("detail cache populated");
            let s: &SessionInfo = det.sliced_override.as_ref().unwrap_or_else(|| {
                if is_oos {
                    &self.pinned_out_of_scope[sess_idx]
                } else {
                    &active_sessions[sess_idx]
                }
            });

            let cid = s.conversation_id.clone();
            let raw_title = s.title.clone();
            let is_pinned = self.pinned_ids.contains(&cid);
            let sub_cnt = det.sub_cnt;
            let sub_agg = det.sub_agg;
            let direct_ok = det.direct_ok;
            let blocked_msg = det.blocked_msg;
            let resumable_parent_id = det.resumable_parent_id.clone();
            let has_ws = det.has_ws;

            let slice_note = match self.slicing_filter() {
                Some(SessionFilter::Model(m)) => format!(" [仅 {m}]"),
                Some(SessionFilter::Date(d)) => format!(" [仅 {d}]"),
                Some(SessionFilter::Week(w)) => format!(" [仅 {w}]"),
                _ => String::new(),
            };
            let mut title_prefix = String::new();
            if let Some(tag) = format_source_tag(s.source, show_multi) {
                title_prefix.push_str(&format!("[{tag}] "));
            }
            if s.is_subagent {
                title_prefix.push_str("[子会话] ");
            }
            let title_str = format!("{}{}{}", title_prefix, self.format_session_title(Some(snapshot), s), slice_note);
            let sid_short = self.format_session_id(Some(snapshot), &cid);
            let ws_short = self.format_workspace_short(Some(snapshot), &s.workspace);
            let id_ws_suffix = if ws_short.is_empty() {
                format!("#{sid_short}")
            } else {
                format!("#{sid_short} · {ws_short}")
            };

            let mut meta = if self.cost_mode {
                format!(
                    "{} · 费用 {} (新入{} / 缓{} / 出{}) · 总 {} · {}轮 · 命中 {:.1}%",
                    s.primary_model(),
                    fmt_cost(&s.counts.cost, s.counts.calls, false),
                    fmt_usd_compact(s.counts.cost.input_plus_write_usd()),
                    fmt_usd_compact(s.counts.cost.cache_read_usd),
                    fmt_usd_compact(s.counts.cost.output_usd),
                    fmt_compact(s.counts.total_tokens()),
                    s.turns.len(),
                    s.counts.cache_hit_rate(),
                )
            } else {
                format!(
                    "{} · {}轮 · 总 {} (新入 {} / 出 {} / 命中 {:.1}%) · 费用 {}",
                    s.primary_model(),
                    s.turns.len(),
                    fmt_compact(s.counts.total_tokens()),
                    fmt_compact(s.counts.input_tokens + s.counts.cache_write_tokens),
                    fmt_compact(s.counts.output_tokens),
                    s.counts.cache_hit_rate(),
                    fmt_cost(&s.counts.cost, s.counts.calls, false),
                )
            };
            if let Some(lt) = s.last_time {
                meta.push_str(&format!(" · {}", lt.format("%m/%d %H:%M")));
            }
            if sub_cnt > 0 {
                meta.push_str(&format!(
                    " · +{}子({})",
                    sub_cnt,
                    fmt_cost_compact(&sub_agg.cost, sub_agg.calls)
                ));
            } else if s.is_subagent && (!s.parent_title.is_empty() || s.parent_id.is_some()) {
                let p_disp: Cow<'_, str> = match s.parent_id.as_deref() {
                    Some(pid) => self.format_parent_title(Some(snapshot), pid, &s.parent_title),
                    None if self.privacy_mode => Cow::Borrowed("父任务"),
                    None => Cow::Borrowed(&s.parent_title),
                };
                if !p_disp.is_empty() {
                    meta.push_str(&format!(" · 所属: {}", p_disp));
                }
            }
            if det.compaction_count > 0 {
                meta.push_str(&format!(" · {}压缩", det.compaction_count));
            }
            if det.cache_miss_count > 0 {
                meta.push_str(&format!(" · {}未命中", det.cache_miss_count));
            }
            if det.active_duration_secs > 0 {
                meta.push_str(&format!(" · 活跃{}", fmt_duration_short(det.active_duration_secs)));
            }
            if det.thinking_turns > 0 {
                meta.push_str(&format!(" · 思考{}/{}", det.thinking_turns, s.turns.len()));
            }
            if !det.top_tools_str.is_empty() {
                meta.push_str(&format!(" · 工具 {}", det.top_tools_str));
            }
            if let Some(tag) = format_source_tag(s.source, show_multi) {
                meta.push_str(&format!(" · [{tag}]"));
            }
            if s.is_archived {
                meta.push_str(" · [归档]");
            }
            let already_in_parent_group = matches!(
                &self.session_filter,
                Some(SessionFilter::Parent(pid, _))
                    if *pid == cid || s.parent_id.as_deref() == Some(pid.as_str())
            );
            let health_banner: Option<(AlertSeverity, &'static str, String)> =
                det.health_model.as_ref().and_then(|hm| {
                    let eval = hm.evaluate_for_inspection(Utc::now());
                    let summary = eval.session_strip_summary()?;
                    Some((eval.severity, eval.primary_reason_label_cn(), summary))
                });
            // Cheap O(1) Arc refcount clones of turns + tool pool so we can drop `detail_cache` borrow before `&mut self` draws!
            let turns_arc: Arc<[TurnRecord]> = Arc::clone(&s.turns);
            let tool_pool_arc: Arc<[StrId]> = Arc::clone(&s.tool_pool);
            drop(detail_cache);

            // ---- Row 1 (bot_c.top + 8, h = 22): Pin + Title + #id · workspace  |  [▶ 继续] [复制命令] [目录] [···] ----
            let r1_y = bot_c.top + 8.0;
            let r1_h = 22.0;

            let mut act_rx = bot_c.right - 14.0;
            let more_w = 28.0;
            let more_r = rect_f(act_rx - more_w, r1_y, more_w, r1_h);
            self.detail_more_btn_rect = Some(more_r);
            self.draw_ghost_btn(
                rt,
                fonts,
                theme,
                more_r,
                "···",
                false,
                ClickAction::SessionMoreMenu(cid.clone()),
            );
            stroke_round_rect(rt, more_r, 6.0, theme.border, 0.8);
            act_rx = more_r.left - 5.0;

            let dir_w = 40.0;
            let dir_r = rect_f(act_rx - dir_w, r1_y, dir_w, r1_h);
            if has_ws {
                self.draw_ghost_btn(
                    rt,
                    fonts,
                    theme,
                    dir_r,
                    "目录",
                    false,
                    ClickAction::OpenWorkspace(cid.clone()),
                );
                stroke_round_rect(rt, dir_r, 6.0, theme.border, 0.8);
            } else {
                fill_round_rect(rt, dir_r, 6.0, theme.surface_subtle);
                draw_text(rt, "目录", &fonts.ui_small_center, dir_r, theme.muted);
                self.hit_boxes.push(HitBox {
                    rect: dir_r,
                    action: ClickAction::ShowBlockedReason("该会话无可用本地工作区路径".to_string()),
                });
            }
            act_rx = dir_r.left - 5.0;

            let cmd_copied = self
                .resume_cmd_copied_until
                .map(|t| Instant::now() < t)
                .unwrap_or(false);
            let cmd_w = 62.0;
            let cmd_r = rect_f(act_rx - cmd_w, r1_y, cmd_w, r1_h);
            if direct_ok {
                self.draw_ghost_btn(
                    rt,
                    fonts,
                    theme,
                    cmd_r,
                    if cmd_copied { "已复制" } else { "复制命令" },
                    cmd_copied,
                    ClickAction::CopyResumeCmd(cid.clone()),
                );
                stroke_round_rect(
                    rt,
                    cmd_r,
                    6.0,
                    if cmd_copied { theme.accent } else { theme.border },
                    0.8,
                );
            } else {
                fill_round_rect(rt, cmd_r, 6.0, theme.surface_subtle);
                draw_text(rt, "复制命令", &fonts.ui_small_center, cmd_r, theme.muted);
                self.hit_boxes.push(HitBox {
                    rect: cmd_r,
                    action: ClickAction::ShowBlockedReason(blocked_msg.to_string()),
                });
            }
            act_rx = cmd_r.left - 5.0;

            if direct_ok {
                let res_w = 64.0;
                let res_r = rect_f(act_rx - res_w, r1_y, res_w, r1_h);
                let hov = self.mouse_dip.map(|(mx, my)| hit_rect(&res_r, mx, my)).unwrap_or(false);
                fill_round_rect(
                    rt,
                    res_r,
                    6.0,
                    if hov { theme.accent } else { theme.accent_soft },
                );
                stroke_round_rect(rt, res_r, 6.0, with_alpha(theme.accent, 0.8), 0.9);
                draw_text(
                    rt,
                    "▶ 继续",
                    &fonts.ui_small_center,
                    res_r,
                    if hov { theme.bg } else { theme.accent },
                );
                self.hit_boxes.push(HitBox {
                    rect: res_r,
                    action: ClickAction::ResumeSession(cid.clone()),
                });
                act_rx = res_r.left - 8.0;
            } else if let Some(pid) = resumable_parent_id {
                let res_w = 78.0;
                let res_r = rect_f(act_rx - res_w, r1_y, res_w, r1_h);
                self.draw_ghost_btn(
                    rt,
                    fonts,
                    theme,
                    res_r,
                    "定位父会话 ›",
                    true,
                    ClickAction::InspectSession(pid),
                );
                stroke_round_rect(rt, res_r, 6.0, with_alpha(theme.accent, 0.65), 0.8);
                act_rx = res_r.left - 8.0;
            } else {
                let res_w = 64.0;
                let res_r = rect_f(act_rx - res_w, r1_y, res_w, r1_h);
                fill_round_rect(rt, res_r, 6.0, theme.surface_subtle);
                stroke_round_rect(rt, res_r, 6.0, theme.border, 0.7);
                draw_text(rt, "▶ 继续", &fonts.ui_small_center, res_r, theme.muted);
                self.hit_boxes.push(HitBox {
                    rect: res_r,
                    action: ClickAction::ShowBlockedReason(blocked_msg.to_string()),
                });
                act_rx = res_r.left - 8.0;
            }

            if sub_cnt > 0 && !already_in_parent_group {
                let lbl = format!("+{}子 ›", sub_cnt);
                let sub_w = (factories.measure_text_width_uncached(&lbl, &fonts.ui_small_center) + 12.0).clamp(48.0, 74.0);
                if act_rx - sub_w > bot_c.left + 200.0 {
                    let sub_r = rect_f(act_rx - sub_w, r1_y + 1.0, sub_w, r1_h - 2.0);
                    self.draw_ghost_btn(
                        rt,
                        fonts,
                        theme,
                        sub_r,
                        &lbl,
                        true,
                        ClickAction::FilterSessions(SessionFilter::Parent(cid.clone(), raw_title)),
                    );
                    act_rx = sub_r.left - 6.0;
                }
            }

            let pin_r = rect_f(bot_c.left + 12.0, r1_y, 22.0, r1_h);
            self.draw_ghost_btn(
                rt,
                fonts,
                theme,
                pin_r,
                if is_pinned { "★" } else { "☆" },
                is_pinned,
                ClickAction::TogglePinSession(cid),
            );

            let id_left = bot_c.left + 38.0;
            let id_avail = (act_rx - id_left).max(100.0);
            let suffix_w = (factories.measure_text_width_uncached(&id_ws_suffix, &fonts.mono_small) + 6.0).min(210.0);
            let show_suffix = id_avail > suffix_w + 110.0;
            let title_max_w = if show_suffix {
                (id_avail - suffix_w - 8.0).max(80.0)
            } else {
                id_avail
            };
            draw_text(
                rt,
                &title_str,
                &fonts.ui_section,
                rect_f(id_left, r1_y, title_max_w, r1_h),
                theme.text,
            );
            if show_suffix {
                let nat_t = factories.measure_text_width_uncached(&title_str, &fonts.ui_section);
                let sx_pos = id_left + nat_t.min(title_max_w) + 8.0;
                let rem_w = (act_rx - sx_pos).max(0.0);
                if rem_w >= 48.0 {
                    draw_text(
                        rt,
                        &id_ws_suffix,
                        &fonts.mono_small,
                        rect_f(sx_pos, r1_y + 1.0, rem_w, r1_h - 2.0),
                        theme.muted,
                    );
                }
            }

            // ---- Row 2 (bot_c.top + 33, h = 22): Meta summary on left | Chart legend + 总计/仅增量 on right ----
            let legend_left = self.draw_chart_legend_and_toggle_at(rt, fonts, theme, bot_c, bot_c.top + 32.0);
            let meta_w = (legend_left - 10.0 - (bot_c.left + 16.0)).max(120.0);
            draw_text(
                rt,
                &meta,
                &fonts.mono_small,
                rect_f(bot_c.left + 16.0, bot_c.top + 35.0, meta_w, 16.0),
                theme.sub,
            );

            let mut plot_top = bot_c.top + 56.0;
            if let Some((hsev, reason_lbl, ref hsummary)) = health_banner {
                let hbar = rect_f(bot_c.left + 14.0, bot_c.top + 54.0, bw - 28.0, 21.0);
                let col = if hsev == AlertSeverity::Critical {
                    theme.danger
                } else {
                    theme.warn
                };
                fill_round_rect(rt, hbar, 5.0, with_alpha(col, 0.11));
                stroke_round_rect(rt, hbar, 5.0, with_alpha(col, 0.42), 0.85);
                let pill_txt = format!("护航 · {reason_lbl}");
                let pw = (factories.measure_text_width_uncached(&pill_txt, &fonts.ui_small_center) + 12.0).clamp(64.0, 128.0);
                let pr = rect_f(hbar.left + 4.0, hbar.top + 2.0, pw, 17.0);
                fill_round_rect(rt, pr, 4.0, with_alpha(col, 0.20));
                draw_text(rt, &pill_txt, &fonts.ui_small_center, pr, col);
                let sx = pr.right + 8.0;
                let sw = (hbar.right - 8.0 - sx).max(40.0);
                draw_text(rt, hsummary, &fonts.ui_small, rect_f(sx, hbar.top + 2.0, sw, 17.0), theme.text);
                plot_top = bot_c.top + 79.0;
            }

            // Lightweight bars: ZERO tooltip allocations unless hovered, and only format X-axis
            // labels on indices actually rendered by `draw_editorial_bars` (500 allocs -> ~15).
            let plot = rect_f(bot_c.left + 12.0, plot_top, bw - 24.0, (bot_c.bottom - plot_top - 8.0).max(52.0));
            let n_turns = turns_arc.len();
            let stride = editorial_bar_label_stride(plot, n_turns);
            let bars: Vec<BarItem> = turns_arc
                .iter()
                .enumerate()
                .map(|(idx, t)| {
                    let need_lbl = idx + 1 == n_turns || idx % stride == 0;
                    let lbl: Cow<'static, str> = if !need_lbl {
                        Cow::Borrowed("")
                    } else if t.step_index() >= 0 {
                        Cow::Owned(format!("#{}", t.step_index()))
                    } else {
                        Cow::Borrowed("-")
                    };
                    self.make_turn_bar(lbl, t)
                })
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
                "无逐轮记录",
                false,
                |idx| {
                    let t = &turns_arc[idx];
                    let lbl = if t.step_index() >= 0 { format!("#{}", t.step_index()) } else { "-".into() };
                    let ts = t.timestamp_utc().map(|u| u.with_timezone(&Local).format("%H:%M:%S").to_string()).unwrap_or_else(|| "-".into());
                    let prev_ms = turns_arc[..idx].iter().rev().find_map(TurnRecord::timestamp_ms);
                    let gap_s = match (prev_ms, t.timestamp_ms()) {
                        (Some(p), Some(cur)) => {
                            let g = fmt_gap((cur - p) / 1000);
                            if g.is_empty() { String::new() } else { format!(" · 隔 {}", g) }
                        }
                        _ => String::new(),
                    };
                    let is_miss = idx > 0
                        && !t.is_checkpoint()
                        && t.total_input() >= 30_000
                        && t.cache_hit_rate() < 50.0;
                    let step_hdr = if t.is_checkpoint() {
                        format!("Step {} · 上下文压缩 ({}{})", lbl, ts, gap_s)
                    } else if is_miss {
                        format!("Step {} · 缓存未命中 ({}{})", lbl, ts, gap_s)
                    } else {
                        format!("Step {} ({}{})", lbl, ts, gap_s)
                    };
                    let cost_b = t.cost_breakdown();
                    let cost_line = if cost_b.is_fully_unpriced(1) {
                        "费用   : - (未定价)".to_string()
                    } else {
                        format!(
                            "费用   : {} (入{} / 缓{} / 出{})",
                            fmt_usd_precise(cost_b.total_usd()),
                            fmt_usd_compact(cost_b.input_plus_write_usd()),
                            fmt_usd_compact(cost_b.cache_read_usd),
                            fmt_usd_compact(cost_b.output_usd),
                        )
                    };
                    let mut tip = vec![
                        step_hdr,
                        format!("模型   : {}", t.model_str()),
                        cost_line,
                        format!("总Token: {}", fmt_commas(t.total_tokens())),
                        format!("新输入 : {}", fmt_commas(t.input_tokens() + t.cache_write_tokens())),
                        format!("输出   : {}", fmt_commas(t.output_tokens())),
                        format!("缓存读 : {} ({:.1}%)", fmt_commas(t.cache_read_tokens()), t.cache_hit_rate()),
                    ];
                    match (t.gen_secs(), t.output_tps()) {
                        (Some(g), Some(v)) => tip.push(format!("总耗时 : {} ({:.0} tok/s)", fmt_duration_short(g as u64), v)),
                        (Some(g), None) => tip.push(format!("总耗时 : {}", fmt_duration_short(g as u64))),
                        (None, _) => {}
                    }
                    let tids = turn_tool_ids_from_pool(&tool_pool_arc, t);
                    if !tids.is_empty() {
                        let shown_t: Vec<&str> = tids.iter().take(4).map(|id| id.as_str()).collect();
                        let more = if tids.len() > 4 {
                            format!(" +{}", tids.len() - 4)
                        } else {
                            String::new()
                        };
                        tip.push(format!("工具   : {}{}", shown_t.join(", "), more));
                    }
                    if let Some(th) = format_turn_thinking(t) {
                        tip.push(format!("思考   : {th}"));
                    }
                    tip
                },
            );
            if let Some(p) = inner {
                self.discrete_plots.push(DiscretePlot::VerticalBars {
                    plot: p,
                    n: bars.len(),
                });
            }
        } else {
            draw_text(rt, "点击上方会话查看逐轮上下文增长趋势", &fonts.ui_reg_center, bot_c, theme.muted);
        }
    }

}
