use super::*;
use super::filter::{CallRow, CompiledTurnFilter, SessionFilter};
use super::format::{
    alpha_label, fmt_commas_buf, fmt_compact_buf, fmt_cost_buf, fmt_num_buf, fmt_usd_buf,
    fmt_usd_compact_buf, fmt_usd_precise_buf, format_active_sources_line, format_turn_thinking,
    redact_data_dir, redact_pricing_path, str_prefix_chars, workspace_short_slice, FmtBuf,
    Redactor,
};
use std::sync::Arc;
use super::types::DiscretePlot;
use super::widgets::compute_vertical_scrollbar;
use crate::d2d::{hit_rect, rect_f, HeatmapGridGeom};
use crate::pricing::{
    fmt_cost, fmt_cost_compact, fmt_usd_compact, fmt_usd_precise, CostBreakdown,
};
use crate::quota::BudgetConfig;
use crate::stats::{
    compute_active_duration_secs, compute_primary_model, fmt_commas, fmt_compact, fmt_num,
    intern_str_id, iso_week_bounds, iso_week_key, push_tools_into_pool, AgentFamily, SourceKind,
    StrId, TokenCounts, TurnRecord,
};
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::collections::BTreeSet;

fn make_session(id: &str, ws: &str, model: &str, ts_ymd: (i32, u32, u32), calls: u64) -> SessionInfo {
    let ts = Utc.with_ymd_and_hms(ts_ymd.0, ts_ymd.1, ts_ymd.2, 10, 0, 0).single();
    let mut counts = TokenCounts::default();
    let mut turns = Vec::new();
    let model_id = intern_str_id(model);
    for i in 0..calls {
        counts.add_call(1000, 9000, 0, 500);
        turns.push(TurnRecord::new(
            i as i64,
            ts,
            model_id,
            false,
            1000,
            9000,
            0,
            0,
            500,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        ));
    }
    let mut models = BTreeSet::new();
    models.insert(model.to_string());
    let primary_model = compute_primary_model(&turns);
    let active_duration_secs = compute_active_duration_secs(&turns);
    SessionInfo {
        conversation_id: id.to_string(),
        title: id.to_string(),
        workspace: ws.to_string(),
        source: crate::stats::SourceKind::Cli,
        is_archived: false,
        is_subagent: false,
        parent_id: None,
        parent_title: String::new(),
        turns: Arc::from(turns),
        tool_pool: Arc::from([]),
        counts,
        models,
        first_time: ts.map(|u| u.with_timezone(&Local)),
        last_time: ts.map(|u| u.with_timezone(&Local)),
        last_file_mtime_utc: ts,
        is_running_hint: false,
        primary_model,
        active_duration_secs,
        compaction_count: 0,
        thinking_turns: 0,
    }
}

fn mutate_turns(s: &mut SessionInfo, f: impl FnOnce(&mut Vec<TurnRecord>)) {
    let mut turns = s.turns.to_vec();
    f(&mut turns);
    s.turns = Arc::from(turns);
    s.recompute_summary();
}

fn set_turn_tools(s: &mut SessionInfo, turn_idx: usize, names: &[&str]) {
    let mut pool = s.tool_pool.to_vec();
    let ids: Vec<StrId> = names.iter().map(|n| intern_str_id(n)).collect();
    let (start, len) = push_tools_into_pool(&mut pool, &ids);
    s.tool_pool = Arc::from(pool);
    mutate_turns(s, |turns| {
        turns[turn_idx].set_tool_span(start, len);
    });
}

#[test]
fn test_session_filter_and_keyboard_step() {
    let s1 = make_session("s1", "C:/Users/a/agent-home", "gemini-4-neon-xhigh", (2026, 11, 21), 5);
    let s2 = make_session("s2", "C:/Users/a/subvault", "gemini-4-neon-high", (2026, 11, 20), 2);

    assert!(SessionFilter::Workspace("C:/Users/a/agent-home".into()).matches(&s1));
    assert!(!SessionFilter::Workspace("C:/Users/a/agent-home".into()).matches(&s2));
    assert!(SessionFilter::Model("gemini-4-neon-high".into()).matches(&s2));
    assert!(SessionFilter::Week("2026-W47".into()).matches(&s1));

    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.active_tab = Tab::Sessions;
    view.cached_sessions = vec![s1, s2];
    view.selected_session = Some("s1".into());
    assert!(view.step_session(1, None));
    assert_eq!(view.selected_session.as_deref(), Some("s2"));
    assert!(!view.step_session(1, None)); // clamped at end
    assert!(view.step_session(-1, None));
    assert_eq!(view.selected_session.as_deref(), Some("s1"));
}

#[test]
fn test_subagent_grouping_and_model_drilldown() {
    let parent = make_session("p1", "C:/Users/a/agent-home", "gemini-4-neon-xhigh", (2026, 11, 22), 3);
    let mut child = make_session("c1", "C:/Users/a/agent-home", "gemini-4-hydrogen-tiered-xhigh", (2026, 11, 22), 2);
    child.is_subagent = true;
    child.parent_id = Some("p1".into());
    child.parent_title = "p1".into();

    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.cached_sessions = vec![parent, child];

    // Grouped mode rolls child into parent (1 row, 5 calls total, subagent_count=1)
    let grouped = view.display_sessions(None, true);
    assert_eq!(grouped.len(), 1);
    assert_eq!(view.row_session(&grouped[0], None).conversation_id, "p1");
    assert_eq!(grouped[0].subagent_count, 1);
    assert_eq!(grouped[0].counts.calls, 5);

    // Filtering by subagent-only model reveals the matching subagent directly
    view.session_filter = Some(SessionFilter::Model("gemini-4-hydrogen-tiered-xhigh".into()));
    let by_model = view.display_sessions(None, true);
    assert_eq!(by_model.len(), 1);
    assert_eq!(view.row_session(&by_model[0], None).conversation_id, "c1");
    assert!(by_model[0].is_child_row);

    // Parent drill-down expands parent first, then its subagent
    view.session_filter = Some(SessionFilter::Parent("p1".into(), "p1".into()));
    let expanded = view.display_sessions(None, true);
    assert_eq!(expanded.len(), 2);
    assert_eq!(view.row_session(&expanded[0], None).conversation_id, "p1");
    assert!(!expanded[0].is_child_row);
    assert_eq!(view.row_session(&expanded[1], None).conversation_id, "c1");
    assert!(expanded[1].is_child_row);
}

#[test]
fn test_model_and_date_filters_count_only_matching_turns() {
    // One session: 3 turns on neon (11/22) + 2 turns on opus (11/21)
    let mut s = make_session("mix", "C:/Users/a/agent-home", "gemini-4-neon-xhigh", (2026, 11, 22), 5);
    mutate_turns(&mut s, |turns| {
        for t in turns.iter_mut().skip(3) {
            t.set_model(intern_str_id("claude-opus-5-5"));
            t.set_output_tokens(2_000);
            t.set_timestamp_utc(Utc.with_ymd_and_hms(2026, 11, 21, 10, 0, 0).single());
        }
    });
    s.models.insert("claude-opus-5-5".into());
    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.cached_sessions = vec![s];
    view.selected_session = Some("mix".into());

    view.session_filter = Some(SessionFilter::Model("claude-opus-5-5".into()));
    let rows = view.display_sessions(None, true);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].counts.calls, 2);
    assert_eq!(rows[0].counts.output_tokens, 4_000);
    assert_eq!(rows[0].primary_model.as_ref(), "claude-opus-5-5");
    let detail = view.session_for_detail("mix", None).unwrap();
    assert_eq!(detail.turns.len(), 2);
    assert!(view.export_sessions_csv(None).contains(",2,"));

    view.session_filter = Some(SessionFilter::Date("2026-11-22".into()));
    let rows = view.display_sessions(None, true);
    assert_eq!(rows[0].counts.calls, 3);
    assert_eq!(rows[0].primary_model.as_ref(), "gemini-4-neon-xhigh");

    // Whole-session filters keep every turn
    view.session_filter = Some(SessionFilter::Workspace("C:/Users/a/agent-home".into()));
    assert_eq!(view.display_sessions(None, true)[0].counts.calls, 5);
    assert_eq!(view.session_for_detail("mix", None).unwrap().turns.len(), 5);
}

#[test]
fn test_date_scope_roundtrip() {
    for sc in [
        DateScope::Today,
        DateScope::Days7,
        DateScope::Days30,
        DateScope::All,
        DateScope::Custom,
    ] {
        assert_eq!(DateScope::from_u8(sc.to_u8()), sc);
    }
    assert_eq!(DateScope::from_u8(99), DateScope::Today);
}

#[test]
fn test_session_search_and_exports_respect_privacy_mode() {
    let mut s1 = make_session(
        "secret-uuid-1111",
        "C:/Users/alice/secret-client",
        "gemini-4-neon-xhigh",
        (2026, 11, 22),
        2,
    );
    s1.title = "机密支付网关排查".into();
    set_turn_tools(&mut s1, 0, &["read_file", "run_command"]);
    mutate_turns(&mut s1, |turns| {
        turns[0].set_thinking_chars(420);
    });

    let mut s2 = make_session(
        "public-uuid-2222",
        "C:/Users/alice/notes",
        "claude-opus-5-5",
        (2026, 11, 21),
        1,
    );
    s2.title = "普通周报整理".into();

    let sessions = vec![s1.clone(), s2.clone()];
    let agg = crate::stats::aggregate_sessions(&sessions);
    let redactor = Redactor::build(&sessions, &agg);

    let mut view = DashboardView::new(false, DateScope::All, false, true, true);
    view.cached_sessions = sessions;
    view.cached_agg = agg.clone();
    view.set_redactor_for_test(redactor);

    // Under privacy_mode, raw secret title/workspace cannot be queried (no oracle leak)
    view.search_query = "机密支付".into();
    assert_eq!(view.display_sessions(None, true).len(), 0);
    view.search_query = "secret-client".into();
    assert_eq!(view.display_sessions(None, true).len(), 0);
    // Redacted label, model name, and tool name still match cleanly
    view.search_query = "run_command".into();
    assert_eq!(view.display_sessions(None, true).len(), 1);
    view.search_query = "项目 A".into();
    assert_eq!(view.display_sessions(None, true).len(), 1);
    view.search_query.clear();

    // CSV & JSON exports under privacy_mode must never leak raw title, UUID, or username
    let csv = view.export_sessions_csv(None);
    assert!(csv.starts_with('\u{FEFF}'));
    assert!(csv.contains("S-001"));
    assert!(csv.contains("项目 A"));
    assert!(!csv.contains("机密支付"));
    assert!(!csv.contains("secret-uuid"));
    assert!(!csv.contains("alice"));

    let snap = ScanSnapshot {
        data_dir: std::path::PathBuf::from(r"C:\Users\alice\.gemini\antigravity-cli"),
        data_dirs: Vec::new(),
        sessions: view.cached_sessions.clone(),
        agg,
        active_health: None,
        statusline: None,
        statusline_changed: false,
        quota_providers: Vec::new(),
        budget: BudgetConfig::default(),
        budget_changed: false,
        budget_path: None,
        session_meta: HashMap::new(),
        session_meta_changed: false,
        session_meta_path: None,
        archived_sessions_count: 1,
        archive_enabled: true,
        archive_path: None,
        model_rate_labels: HashMap::new(),
        pricing_rows: Vec::new(),
        pricing_path: None,
        custom_pricing_count: 0,
        pricing_changed: false,
        skipped_empty: 0,
        skipped_lines: 0,
        files_cached: 0,
        files_reparsed: 0,
        scan_ms: 1.0,
        warning: None,
    };
    let daily_csv = view.export_daily_csv(&snap);
    assert!(daily_csv.starts_with("\u{FEFF}date,calls"));
    assert!(daily_csv.contains("2026-11-22"));
    let js = view.export_snapshot_json(&snap);
    let parsed: serde_json::Value = serde_json::from_str(&js).expect("valid export json");
    assert_eq!(parsed["redacted"], serde_json::Value::Bool(true));
    assert_eq!(parsed["archived_sessions_count"], serde_json::json!(1));
    assert!(!js.contains("机密支付"));
    assert!(!js.contains("secret-client"));
    assert!(!js.contains("alice"));

    // Turning off privacy_mode allows searching raw titles again
    view.privacy_mode = false;
    view.search_query = "机密支付".into();
    assert_eq!(view.display_sessions(None, true).len(), 1);
}

#[test]
fn test_call_log_order_gap_search_and_privacy_export() {
    let mut s1 = make_session("secret-uuid-1111", "C:/Users/alice/secret-client", "gemini-4-neon-xhigh", (2026, 11, 22), 3);
    s1.title = "机密支付网关排查".into();
    mutate_turns(&mut s1, |turns| {
        for (i, t) in turns.iter_mut().enumerate() {
            t.set_timestamp_utc(Utc.with_ymd_and_hms(2026, 11, 22, 10, 0, (i as u32) * 20).single());
        }
        turns[2].set_output_tokens(9_000);
    });
    set_turn_tools(&mut s1, 1, &["run_command", "read_file"]);
    let mut s2 = make_session("public-uuid-2222", "C:/Users/alice/notes", "claude-opus-5-5", (2026, 11, 21), 1);
    s2.title = "普通周报整理".into();

    let sessions = vec![s1, s2];
    let agg = crate::stats::aggregate_sessions(&sessions);
    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.set_redactor_for_test(Redactor::build(&sessions, &agg));
    view.cached_sessions = sessions;
    view.cached_agg = agg;
    view.active_tab = Tab::Calls;

    // Newest first across sessions; gap measured within the same session only
    let rows = view.call_rows(None);
    assert_eq!(rows.len(), 4);
    assert_eq!(view.call_key(&rows[0], None), ("secret-uuid-1111".to_string(), 2));
    assert_eq!(rows[0].gap_secs(), Some(20));
    assert_eq!(view.call_key(&rows[3], None).0, "public-uuid-2222");
    assert_eq!(rows[3].gap_secs(), None);

    // Total & Output sorts surface the heavy step; search matches per-call tool names
    view.call_sort = CallSort::Total;
    assert_eq!(view.call_key(&view.call_rows(None)[0], None), ("secret-uuid-1111".to_string(), 2));
    view.call_sort = CallSort::Output;
    assert_eq!(view.call_key(&view.call_rows(None)[0], None), ("secret-uuid-1111".to_string(), 2));
    view.call_sort = CallSort::Recent;
    view.search_query = "run_command".into();
    let hits = view.call_rows(None);
    assert_eq!(hits.len(), 1);
    assert_eq!(view.call_key(&hits[0], None), ("secret-uuid-1111".to_string(), 1));
    view.search_query.clear();

    // Keyboard stepping and single-session drill-down
    view.selected_call = None;
    assert!(view.step_call(1, None));
    assert_eq!(view.selected_call, Some(("secret-uuid-1111".to_string(), 1)));
    view.call_session_filter = Some("public-uuid-2222".into());
    assert_eq!(view.call_rows(None).len(), 1);
    view.call_session_filter = None;

    // Privacy mode: raw titles are not searchable and never exported
    view.privacy_mode = true;
    view.search_query = "机密支付".into();
    assert!(view.call_rows(None).is_empty());
    view.search_query.clear();
    let csv = view.export_calls_csv(None);
    assert!(csv.starts_with("\u{FEFF}time,session_id"));
    assert!(csv.lines().next().unwrap().contains(",total_tokens,context_tokens,"));
    assert_eq!(csv.lines().count(), 5);
    assert!(csv.contains("run_command;read_file"));
    assert!(csv.contains("S-00"));
    assert!(!csv.contains("机密支付"));
    assert!(!csv.contains("secret-uuid"));
    assert!(!csv.contains("alice"));

    let s = &view.cached_sessions[0];
    let clip = view.format_call_detail_clipboard(None, s, &s.turns[1], Some(20));
    assert!(clip.contains("Step #1"));
    assert!(clip.contains("总 Token: 10,500"));
    assert!(clip.contains("run_command, read_file"));
    assert!(!clip.contains("机密支付"));

    let mut t = view.cached_sessions[0].turns[1];
    let mut pool = Vec::new();
    let ids: Vec<StrId> = ["edit_file", "edit_file", "read_file", "edit_file"]
        .iter()
        .map(|n| intern_str_id(n))
        .collect();
    let (st, ln) = push_tools_into_pool(&mut pool, &ids);
    t.set_tool_span(st, ln);
    assert_eq!(DashboardView::call_tools_label(&pool, &t, 3), "edit_file×3, read_file");
    assert_eq!(DashboardView::call_tools_label(&pool, &t, 1), "edit_file×3 +1");
}

#[test]
fn test_smart_hover_repaint_gating() {
    let mut view = DashboardView::new(false, DateScope::Today, false, true, false);
    view.hit_boxes.push(HitBox {
        rect: rect_f(10.0, 10.0, 50.0, 20.0),
        action: ClickAction::Refresh,
    });
    view.plot_rects.push(rect_f(100.0, 100.0, 200.0, 100.0));

    // Moving over blank space does not repaint
    assert!(!view.on_mouse_move(2.0, 2.0));
    assert!(!view.on_mouse_move(5.0, 5.0));
    // Entering hitbox repaints once; sliding inside same hitbox does NOT repaint
    assert!(view.on_mouse_move(20.0, 15.0));
    assert!(!view.on_mouse_move(30.0, 15.0));
    // Leaving hitbox repaints once
    assert!(view.on_mouse_move(2.0, 2.0));
    assert!(!view.on_mouse_move(3.0, 3.0));
    // Moving inside chart plot always repaints for smooth tooltips/crosshair
    assert!(view.on_mouse_move(150.0, 150.0));
    assert!(view.on_mouse_move(160.0, 150.0));
    // Leaving chart plot repaints once to clear tooltip
    assert!(view.on_mouse_move(5.0, 5.0));
    assert!(!view.on_mouse_leave());
}

#[test]
fn test_ordered_models_pins_compaction_to_secondary() {
    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    let mut hi = TokenCounts::default();
    hi.add_call_with_cost(
        1_000,
        9_000,
        0,
        200,
        CostBreakdown {
            input_usd: 0.01,
            output_usd: 0.02,
            ..Default::default()
        },
    ); // 90% hit, 10.2K total, $0.03
    let mut lo = TokenCounts::default();
    lo.add_call_with_cost(
        4_000,
        1_000,
        0,
        200,
        CostBreakdown {
            input_usd: 0.20,
            output_usd: 0.10,
            ..Default::default()
        },
    ); // 20% hit, 5.2K total, $0.30
    let mut cp = TokenCounts::default();
    cp.add_call_with_cost(
        1_000,
        99_000,
        0,
        500,
        CostBreakdown {
            input_usd: 0.50,
            output_usd: 0.50,
            ..Default::default()
        },
    ); // 99% hit, 100.5K total, $1.00 (compaction!)

    view.cached_agg.by_model.insert("model-hi".into(), hi);
    view.cached_agg.by_model.insert("model-lo".into(), lo);
    view.cached_agg.by_model.insert("(上下文压缩)".into(), cp);

    for sort in [ModelSort::TotalDesc, ModelSort::CostDesc, ModelSort::HitRateAsc, ModelSort::HitRateDesc] {
        let (pri, sec) = view.ordered_models(None, sort);
        assert_eq!(pri.len(), 2);
        assert_eq!(sec.len(), 1);
        assert_eq!(sec[0].0, "(上下文压缩)");
        if matches!(sort, ModelSort::HitRateAsc | ModelSort::CostDesc) {
            assert_eq!(pri[0].0, "model-lo");
            assert_eq!(pri[1].0, "model-hi");
        } else {
            assert_eq!(pri[0].0, "model-hi");
            assert_eq!(pri[1].0, "model-lo");
        }
    }
}

#[test]
fn test_privacy_redactor_filters_paths_and_clipboard() {
    let mut parent = make_session(
        "a1b2c3d4-0000-0000-0000-000000000001",
        "C:/Users/alice/secret-client",
        "gemini-4-neon-xhigh",
        (2026, 11, 22),
        5,
    );
    parent.title = "修复 SecretProject 登录秘钥".into();

    let mut child = make_session(
        "e5f60708-0000-0000-0000-000000000002",
        "C:/Users/alice/secret-client",
        "gemini-4-hydrogen-tiered-xhigh",
        (2026, 11, 22),
        2,
    );
    child.title = "子任务分析 alice 内部文档".into();
    child.is_subagent = true;
    child.parent_id = Some(parent.conversation_id.clone());
    child.parent_title = parent.title.clone();

    let mut other = make_session(
        "99998888-0000-0000-0000-000000000003",
        "C:/Users/alice/hobby-blog",
        "claude-opus-5-5",
        (2026, 11, 21),
        1,
    );
    other.title = "个人博客草稿".into();

    let mut orphan = make_session(
        "77776666-0000-0000-0000-000000000004",
        "(未知工作区)",
        "gemini-4-carbon-high",
        (2026, 11, 20),
        1,
    );
    orphan.title = "孤立子代理提示词".into();
    orphan.is_subagent = true;
    orphan.parent_id = Some("deadbeef-0000-0000-0000-000000000099".into());
    orphan.parent_title = "未加载的涉密父会话".into();

    let sessions = vec![parent.clone(), child.clone(), other.clone(), orphan.clone()];
    let agg = crate::stats::aggregate_sessions(&sessions);
    let redactor = Redactor::build(&sessions, &agg);

    // Workspaces ranked by token volume desc: secret-client (7 calls) -> 项目 A, hobby-blog (1 call) -> 项目 B
    assert_eq!(redactor.workspace_label("C:/Users/alice/secret-client"), "项目 A");
    assert_eq!(redactor.workspace_label("C:/Users/alice/hobby-blog"), "项目 B");
    assert_eq!(redactor.workspace_label("(未知工作区)"), "(未知工作区)");
    assert_eq!(redactor.workspace_short("(未知工作区)"), "");

    // Session IDs and titles preserve parent-child linkage without leaking raw values
    assert_eq!(redactor.session_id(&parent.conversation_id), "S-001");
    assert_eq!(redactor.session_title(&parent), "会话 #1");
    assert_eq!(redactor.session_id(&child.conversation_id), "S-001.1");
    assert_eq!(redactor.session_title(&child), "子任务 #1.1");
    assert_eq!(redactor.parent_title(&parent.conversation_id), "会话 #1");
    assert_eq!(redactor.session_id(&other.conversation_id), "S-002");
    assert_eq!(redactor.session_title(&other), "会话 #2");
    assert_eq!(redactor.session_id(&orphan.conversation_id), "S-003");
    assert_eq!(redactor.session_title(&orphan), "子会话 #3");
    assert_eq!(
        redactor.parent_title("deadbeef-0000-0000-0000-000000000099"),
        "父任务 #1"
    );

    // Alpha label rollover past Z -> AA, AB
    assert_eq!(alpha_label(0), "A");
    assert_eq!(alpha_label(25), "Z");
    assert_eq!(alpha_label(26), "AA");
    assert_eq!(alpha_label(27), "AB");

    // Filter chip labels sanitize workspace & parent title while keeping model names intact
    let f_ws = SessionFilter::Workspace("C:/Users/alice/secret-client".into());
    assert_eq!(f_ws.label(Some(&redactor)), "项目: 项目 A  ×");
    assert_eq!(f_ws.label(None), "项目: secret-client  ×");
    let f_parent = SessionFilter::Parent(parent.conversation_id.clone(), parent.title.clone());
    assert_eq!(f_parent.label(Some(&redactor)), "任务组: 会话 #1  ×");
    let f_model = SessionFilter::Model("gemini-4-neon-xhigh".into());
    assert_eq!(f_model.label(Some(&redactor)), "模型: gemini-4-neon-xhigh  ×");

    // Clipboard output under privacy mode strips title, UUID, workspace, username while preserving model/tokens/cost
    let mut view = DashboardView::new(false, DateScope::All, false, true, true);
    view.set_redactor_for_test(redactor);
    let clip_redacted = view.format_session_detail_clipboard(None, &parent);
    assert!(clip_redacted.contains("会话 #1"));
    assert!(clip_redacted.contains("S-001"));
    assert!(clip_redacted.contains("项目: 项目 A"));
    assert!(clip_redacted.contains("gemini-4-neon-xhigh"));
    assert!(!clip_redacted.contains("SecretProject"));
    assert!(!clip_redacted.contains("a1b2c3d4"));
    assert!(!clip_redacted.contains("secret-client"));
    assert!(!clip_redacted.contains("alice"));

    // Toggling privacy mode off restores real details and marks prefs dirty
    let mut human = true;
    let mut light = false;
    let (_, prefs_changed) = view.apply_action(HWND::default(), ClickAction::TogglePrivacyMode, None, &mut human, &mut light);
    assert!(prefs_changed);
    assert!(!view.privacy_mode);
    let clip_raw = view.format_session_detail_clipboard(None, &parent);
    assert!(clip_raw.contains("SecretProject"));
    assert!(clip_raw.contains("a1b2c3d4"));
    assert!(clip_raw.contains("secret-client"));

    // Path redaction strips Windows usernames & custom directories
    assert_eq!(
        redact_data_dir(Path::new(r"C:\Users\alice\.gemini\antigravity-cli")),
        "~/.gemini/antigravity-cli"
    );
    assert_eq!(
        redact_data_dir(Path::new("/home/alice/.gemini/antigravity-cli/")),
        "~/.gemini/antigravity-cli"
    );
    assert_eq!(
        redact_data_dir(Path::new(r"D:\Work\PrivateClient\agy-data")),
        "<已脱敏目录>"
    );
    assert_eq!(
        redact_pricing_path(Some(Path::new(r"C:\Users\alice\gauge\pricing.json"))),
        "./pricing.json"
    );
    assert_eq!(redact_pricing_path(None), "./pricing.json");
}

#[test]
fn test_cross_scope_pinned_session_isolation_and_couplings() {
    use crate::session_meta::SessionUserMeta;
    use crate::stats::aggregate_sessions;
    use std::path::PathBuf;

    let today = Local::now().date_naive();
    let old_day = today.checked_sub_days(chrono::Days::new(10)).unwrap();

    let s_today = make_session(
        "today-sess-0001",
        "C:/Users/alice/repo-today",
        "gemini-4-neon-xhigh",
        (today.year(), today.month(), today.day()),
        2,
    );
    let s_old_pinned = make_session(
        "old-pinned-0002",
        "C:/Users/alice/repo-pinned-old",
        "claude-opus-4-6",
        (old_day.year(), old_day.month(), old_day.day()),
        4,
    );
    let s_old_unpinned = make_session(
        "old-plain-0003",
        "C:/Users/alice/repo-other",
        "claude-sonnet-4-5",
        (old_day.year(), old_day.month(), old_day.day()),
        3,
    );

    let all_sessions = vec![s_today.clone(), s_old_pinned.clone(), s_old_unpinned.clone()];
    let all_agg = aggregate_sessions(&all_sessions);
    let mut session_meta = HashMap::new();
    session_meta.insert(
        s_old_pinned.conversation_id.clone(),
        SessionUserMeta { pinned: true, updated_at: None },
    );

    let snap = ScanSnapshot {
        data_dir: PathBuf::from("."),
        data_dirs: Vec::new(),
        sessions: all_sessions,
        agg: all_agg,
        active_health: None,
        statusline: None,
        statusline_changed: false,
        quota_providers: Vec::new(),
        budget: BudgetConfig::default(),
        budget_changed: false,
        budget_path: None,
        session_meta,
        session_meta_changed: false,
        session_meta_path: None,
        archived_sessions_count: 0,
        archive_enabled: false,
        archive_path: None,
        model_rate_labels: HashMap::new(),
        pricing_rows: Vec::new(),
        pricing_path: None,
        custom_pricing_count: 0,
        pricing_changed: false,
        skipped_empty: 0,
        skipped_lines: 0,
        files_cached: 0,
        files_reparsed: 0,
        scan_ms: 0.0,
        warning: None,
    };

    let mut view = DashboardView::new(false, DateScope::Today, false, true, false);
    view.active_tab = Tab::Sessions;
    view.ensure_filtered(&snap);

    // 1) Hero aggregates and in-scope session count MUST NOT be polluted by out-of-scope pin
    assert_eq!(view.cached_sessions.len(), 1);
    assert_eq!(view.cached_agg.total.calls, 2);
    assert_eq!(view.pinned_out_of_scope.len(), 1);

    // 2) Sessions tab list shows pinned session FIRST, followed by in-scope session; unpinned old stays excluded
    let tab_rows = view.display_sessions_for_tab(Some(&snap));
    assert_eq!(tab_rows.len(), 2);
    assert_eq!(view.row_session(&tab_rows[0], Some(&snap)).conversation_id, "old-pinned-0002");
    assert!(tab_rows[0].is_pinned);
    assert!(tab_rows[0].out_of_scope);
    assert_eq!(view.row_session(&tab_rows[1], Some(&snap)).conversation_id, "today-sess-0001");
    assert!(!tab_rows[1].is_pinned);
    assert!(!tab_rows[1].out_of_scope);

    // 3) Exports exclude out-of-scope pinned rows so totals match overview exactly
    let csv = view.export_sessions_csv(Some(&snap));
    assert!(csv.contains("today-se"));
    assert!(!csv.contains("old-pinn"));
    let json_out = view.export_snapshot_json(&snap);
    assert!(json_out.contains("today-se"));
    assert!(!json_out.contains("old-pinn"));

    // 4) Redactor covers out-of-scope pinned session (never `S-???` / `项目 ?`)
    view.privacy_mode = true;
    let red_id = view.format_session_id(Some(&snap), "old-pinned-0002");
    let red_title = view.format_session_title(Some(&snap), &s_old_pinned);
    let red_ws = view.format_workspace_label(Some(&snap), &s_old_pinned.workspace);
    assert_ne!(red_id.as_ref(), "S-???");
    assert!(red_id.starts_with("S-"));
    assert!(red_title.starts_with("会话 #"));
    assert!(!red_ws.contains('?'));
    assert!(red_ws.starts_with("项目 "));
    view.privacy_mode = false;

    // 5) session_for_detail, step_session, and ShowSessionCalls / call_rows all work on out-of-scope pin
    assert!(view.session_for_detail("old-pinned-0002", Some(&snap)).is_some());
    view.selected_session = Some("old-pinned-0002".into());
    assert!(view.step_session(1, Some(&snap)));
    assert_eq!(view.selected_session.as_deref(), Some("today-sess-0001"));
    assert!(view.step_session(-1, Some(&snap)));
    assert_eq!(view.selected_session.as_deref(), Some("old-pinned-0002"));

    // Default unfiltered call_rows only includes in-scope calls (2)
    assert_eq!(view.call_rows(Some(&snap)).len(), 2);
    // Drilling into the out-of-scope pinned session's calls reveals its 4 turns
    view.call_session_filter = Some("old-pinned-0002".into());
    assert_eq!(view.call_rows(Some(&snap)).len(), 4);

    // 6) Dangling/pruned pinned ID in session_meta must NOT inflate pinned_ids count
    let mut snap_dangling = snap.clone();
    snap_dangling.session_meta.insert(
        "pruned-ghost-9999".into(),
        SessionUserMeta { pinned: true, updated_at: None },
    );
    view.mark_data_dirty();
    view.ensure_filtered(&snap_dangling);
    assert_eq!(view.pinned_ids.len(), 1);
    assert!(!view.pinned_ids.contains("pruned-ghost-9999"));

    // 7) InspectSession / FilterSessions clear `pinned_only` so unpinned targets stay visible;
    //    ClearSessionFilter clears `pinned_only` when no drill-down filter is active.
    let mut human = true;
    let mut light = false;
    view.pinned_only = true;
    let _ = view.apply_action(
        HWND::default(),
        ClickAction::InspectSession("today-sess-0001".into()),
        Some(&snap_dangling),
        &mut human,
        &mut light,
    );
    assert!(!view.pinned_only);
    assert_eq!(view.selected_session.as_deref(), Some("today-sess-0001"));

    view.pinned_only = true;
    let _ = view.apply_action(
        HWND::default(),
        ClickAction::FilterSessions(SessionFilter::Model("gemini-4-neon-xhigh".into())),
        Some(&snap_dangling),
        &mut human,
        &mut light,
    );
    assert!(!view.pinned_only);
    assert_eq!(view.selected_session.as_deref(), Some("today-sess-0001"));

    // First ClearSessionFilter clears session_filter; second clears pinned_only
    view.pinned_only = true;
    let _ = view.apply_action(HWND::default(), ClickAction::ClearSessionFilter, Some(&snap_dangling), &mut human, &mut light);
    assert!(view.session_filter.is_none());
    assert!(view.pinned_only);
    let _ = view.apply_action(HWND::default(), ClickAction::ClearSessionFilter, Some(&snap_dangling), &mut human, &mut light);
    assert!(!view.pinned_only);
}

#[test]
fn test_fmt_relative_time_cn() {
    let now = Local.with_ymd_and_hms(2026, 11, 24, 14, 30, 0).single().unwrap();
    assert_eq!(fmt_relative_time_cn(None, now), "-");
    assert_eq!(
        fmt_relative_time_cn(Some(now - chrono::Duration::seconds(20)), now),
        "刚刚"
    );
    assert_eq!(
        fmt_relative_time_cn(Some(now - chrono::Duration::minutes(12)), now),
        "12m前"
    );
    assert_eq!(
        fmt_relative_time_cn(Some(now - chrono::Duration::hours(3)), now),
        "3h前"
    );
    assert_eq!(
        fmt_relative_time_cn(Some(Local.with_ymd_and_hms(2026, 11, 23, 21, 0, 0).single().unwrap()), now),
        "昨天"
    );
    assert_eq!(
        fmt_relative_time_cn(Some(Local.with_ymd_and_hms(2026, 4, 12, 9, 0, 0).single().unwrap()), now),
        "04/12"
    );
}

#[test]
fn test_daily_weekly_decoupled_from_scope_and_drilldown_expands() {
    use crate::stats::aggregate_sessions;
    use std::path::PathBuf;

    let today = Local::now().date_naive();
    let old_day = today.checked_sub_days(chrono::Days::new(14)).unwrap();
    let today_str = today.format("%Y-%m-%d").to_string();
    let old_day_str = old_day.format("%Y-%m-%d").to_string();
    let old_week_str = iso_week_key(old_day);

    let mut s_today = make_session(
        "today-uuid-0001",
        "C:/Users/alice/today-app",
        "gemini-4-neon-xhigh",
        (today.year(), today.month(), today.day()),
        2,
    );
    s_today.title = "今天任务".into();

    let mut s_old = make_session(
        "secret-hist-0002",
        "C:/Users/alice/secret-client",
        "claude-opus-5-5",
        (old_day.year(), old_day.month(), old_day.day()),
        3,
    );
    s_old.title = "历史机密排查".into();

    let all_sessions = vec![s_today, s_old];
    let all_agg = aggregate_sessions(&all_sessions);
    let snap = ScanSnapshot {
        data_dir: PathBuf::from("."),
        data_dirs: Vec::new(),
        sessions: all_sessions,
        agg: all_agg,
        active_health: None,
        statusline: None,
        statusline_changed: false,
        quota_providers: Vec::new(),
        budget: BudgetConfig::default(),
        budget_changed: false,
        budget_path: None,
        session_meta: HashMap::new(),
        session_meta_changed: false,
        session_meta_path: None,
        archived_sessions_count: 0,
        archive_enabled: false,
        archive_path: None,
        model_rate_labels: HashMap::new(),
        pricing_rows: Vec::new(),
        pricing_path: None,
        custom_pricing_count: 0,
        pricing_changed: false,
        skipped_empty: 0,
        skipped_lines: 0,
        files_cached: 0,
        files_reparsed: 0,
        scan_ms: 0.0,
        warning: None,
    };

    let mut view = DashboardView::new(false, DateScope::Today, false, true, false);
    view.ensure_filtered(&snap);
    assert_eq!(view.all_sessions_count, 2);
    assert_eq!(view.all_total.calls, 5);
    assert_eq!(view.cached_agg.total.calls, 2);

    // 1) Overview/Models/Sessions/Calls/System respect DateScope; Daily/Weekly are decoupled
    for tab in [Tab::Overview, Tab::Models, Tab::Sessions, Tab::Calls, Tab::System] {
        view.active_tab = tab;
        assert!(view.tab_uses_scope());
    }
    for tab in [Tab::Daily, Tab::Weekly] {
        view.active_tab = tab;
        assert!(!view.tab_uses_scope());
        assert_eq!(view.scope, DateScope::Today);
    }

    // 2) Custom date bar hides on Daily/Weekly and returns on scoped tabs without losing scope
    view.scope = DateScope::Custom;
    view.active_tab = Tab::Daily;
    assert!(!view.is_custom_date_active());
    view.active_tab = Tab::Weekly;
    assert!(!view.is_custom_date_active());
    view.active_tab = Tab::Overview;
    assert!(view.is_custom_date_active());
    view.scope = DateScope::Today;

    // 3) Daily CSV & JSON exports follow full history on Daily/Weekly and stay scoped on Overview
    view.active_tab = Tab::Overview;
    let scoped_csv = view.export_daily_csv(&snap);
    assert!(scoped_csv.contains(&today_str));
    assert!(!scoped_csv.contains(&old_day_str));

    view.active_tab = Tab::Daily;
    let full_csv = view.export_daily_csv(&snap);
    assert!(full_csv.contains(&today_str));
    assert!(full_csv.contains(&old_day_str));

    view.privacy_mode = true;
    let full_json = view.export_snapshot_json(&snap);
    let parsed: serde_json::Value = serde_json::from_str(&full_json).expect("valid json");
    assert_eq!(parsed["scope"], serde_json::json!("All"));
    assert_eq!(parsed["overview"]["calls"], serde_json::json!(5));
    assert_eq!(parsed["sessions"].as_array().map(|a| a.len()), Some(2));
    assert!(!full_json.contains("历史机密排查"));
    assert!(!full_json.contains("secret-hist"));
    assert!(!full_json.contains("secret-client"));
    assert!(!full_json.contains("alice"));
    assert!(!full_json.contains("S-???"));
    assert!(!full_json.contains("项目 ?"));
    view.privacy_mode = false;

    // 4) scope_covers_filter accurately detects truncated weeks and out-of-scope dates
    let wed = NaiveDate::from_ymd_opt(2026, 11, 25).unwrap(); // Wednesday of 2026-W48
    let cur_wk = iso_week_key(wed);
    let prev_wk = iso_week_key(wed.checked_sub_days(chrono::Days::new(7)).unwrap());
    assert!(DashboardView::scope_covers_filter(
        DateScope::Today,
        None,
        None,
        &SessionFilter::Date("2026-11-25".into()),
        wed,
    ));
    assert!(!DashboardView::scope_covers_filter(
        DateScope::Today,
        None,
        None,
        &SessionFilter::Date("2026-11-24".into()),
        wed,
    ));
    // On Wednesday, Today does NOT cover Monday-Tuesday of the current ISO week, while Days7 does
    assert!(!DashboardView::scope_covers_filter(
        DateScope::Today,
        None,
        None,
        &SessionFilter::Week(cur_wk.clone()),
        wed,
    ));
    assert!(DashboardView::scope_covers_filter(
        DateScope::Days7,
        None,
        None,
        &SessionFilter::Week(cur_wk),
        wed,
    ));
    // Days7 does NOT cover all of the previous ISO week
    assert!(!DashboardView::scope_covers_filter(
        DateScope::Days7,
        None,
        None,
        &SessionFilter::Week(prev_wk),
        wed,
    ));

    // 5) Drilling into today keeps DateScope::Today; drilling into an older day/week auto-expands to All
    let mut human = true;
    let mut light = false;
    view.active_tab = Tab::Daily;
    view.scope = DateScope::Today;
    let (_, prefs_changed_today) = view.apply_action(
        HWND::default(),
        ClickAction::FilterSessions(SessionFilter::Date(today_str.clone())),
        Some(&snap),
        &mut human,
        &mut light,
    );
    assert!(!prefs_changed_today);
    assert_eq!(view.scope, DateScope::Today);
    assert_eq!(view.active_tab, Tab::Sessions);

    view.active_tab = Tab::Daily;
    let (_, prefs_changed_old) = view.apply_action(
        HWND::default(),
        ClickAction::FilterSessions(SessionFilter::Date(old_day_str.clone())),
        Some(&snap),
        &mut human,
        &mut light,
    );
    assert!(!prefs_changed_old);
    assert_eq!(view.scope, DateScope::All);
    assert!(view.dirty_filter);
    view.ensure_filtered(&snap);
    assert!(view.borrowing_all_scope);
    assert!(view.cached_sessions.is_empty());
    let rows = view.display_sessions_for_tab(Some(&snap));
    assert_eq!(rows.len(), 1);
    assert_eq!(view.row_session(&rows[0], Some(&snap)).conversation_id, "secret-hist-0002");
    assert_eq!(view.selected_session.as_deref(), Some("secret-hist-0002"));

    // Drilling into an older ISO week from Today also expands to All and returns full week sessions
    view.scope = DateScope::Today;
    view.dirty_filter = true;
    view.ensure_filtered(&snap);
    view.active_tab = Tab::Weekly;
    let (_, prefs_changed_wk) = view.apply_action(
        HWND::default(),
        ClickAction::FilterSessions(SessionFilter::Week(old_week_str)),
        Some(&snap),
        &mut human,
        &mut light,
    );
    assert!(!prefs_changed_wk);
    assert_eq!(view.scope, DateScope::All);
    view.ensure_filtered(&snap);
    let wk_rows = view.display_sessions_for_tab(Some(&snap));
    assert_eq!(wk_rows.len(), 1);
    assert_eq!(view.row_session(&wk_rows[0], Some(&snap)).conversation_id, "secret-hist-0002");
}

#[test]
fn test_agent_filter_search_aliases_and_privacy_mode() {
    let mut s_agy = make_session("agy-uuid-0001", "C:/Users/alice/secret-agy", "gemini-4-neon-xhigh", (2026, 11, 24), 2);
    s_agy.title = "机密 AGY 任务".into();
    s_agy.source = SourceKind::Cli;

    let mut s_claude = make_session("claude-uuid-0002", "C:/Users/alice/secret-cc", "claude-sonnet-4-6", (2026, 11, 24), 2);
    s_claude.title = "机密 Claude 任务".into();
    s_claude.source = SourceKind::ClaudeCode;

    let mut s_codex = make_session("codex-uuid-0003", "C:/Users/alice/secret-cx", "gpt-5.3-codex", (2026, 11, 24), 1);
    s_codex.title = "机密 Codex 任务".into();
    s_codex.source = SourceKind::Codex;

    let mut s_gemini = make_session("gem-uuid-0004", "C:/Users/alice/secret-gm", "gemini-2.5-pro", (2026, 11, 24), 1);
    s_gemini.title = "机密 Gemini 任务".into();
    s_gemini.source = SourceKind::GeminiCli;

    let sessions = vec![s_agy.clone(), s_claude.clone(), s_codex.clone(), s_gemini.clone()];
    let agg = crate::stats::aggregate_sessions(&sessions);
    let redactor = Redactor::build(&sessions, &agg);

    // 1) SessionFilter::Agent matches family & chip label is privacy-safe
    let f_claude = SessionFilter::Agent(AgentFamily::ClaudeCode);
    assert_eq!(f_claude.label(None), "来源: Claude  ×");
    assert_eq!(f_claude.label(Some(&redactor)), "来源: Claude  ×");
    assert!(!f_claude.slices_turns());
    assert!(f_claude.matches(&s_claude));
    assert!(!f_claude.matches(&s_agy));
    assert!(!f_claude.matches(&s_codex));
    assert_eq!(SessionFilter::Agent(AgentFamily::Antigravity).label(Some(&redactor)), "来源: AGY  ×");
    assert_eq!(SessionFilter::Agent(AgentFamily::Codex).label(Some(&redactor)), "来源: Codex  ×");
    assert_eq!(SessionFilter::Agent(AgentFamily::GeminiCli).label(Some(&redactor)), "来源: Gemini  ×");

    let mut view = DashboardView::new(false, DateScope::All, false, true, true);
    view.cached_sessions = sessions;
    view.cached_agg = agg;
    view.set_redactor_for_test(redactor);

    // SessionFilter::Agent filters display_sessions cleanly
    view.session_filter = Some(SessionFilter::Agent(AgentFamily::Codex));
    let codex_rows = view.display_sessions(None, true);
    assert_eq!(codex_rows.len(), 1);
    assert_eq!(view.row_session(&codex_rows[0], None).conversation_id, "codex-uuid-0003");
    view.session_filter = None;

    // 2) Under privacy_mode, agent aliases & SourceKind::label_short() still match in Sessions & Calls
    for (q, expected_cid, expected_calls) in [
        ("claudecode", "claude-uuid-0002", 2usize),
        ("claude-code", "claude-uuid-0002", 2usize),
        ("openai-codex", "codex-uuid-0003", 1usize),
        ("gemini-cli", "gem-uuid-0004", 1usize),
        ("antigravity", "agy-uuid-0001", 2usize),
    ] {
        view.search_query = q.into();
        let s_hits = view.display_sessions(None, true);
        assert_eq!(s_hits.len(), 1, "sessions query={q}");
        assert_eq!(view.row_session(&s_hits[0], None).conversation_id, expected_cid);
        let c_hits = view.call_rows(None);
        assert_eq!(c_hits.len(), expected_calls, "calls query={q}");
        assert!(c_hits.iter().all(|r| view.call_session(r, None).conversation_id == expected_cid));
    }

    // Private raw title/workspace remains completely unsearchable under privacy_mode
    view.search_query = "secret-cc".into();
    assert!(view.display_sessions(None, true).is_empty());
    assert!(view.call_rows(None).is_empty());
    view.search_query = "机密".into();
    assert!(view.display_sessions(None, true).is_empty());
    assert!(view.call_rows(None).is_empty());

    // 3) Multi-agent prefix tags preserve legacy AGY-only mode vs multi-agent mode
    assert_eq!(format_source_tag(SourceKind::Cli, false), None);
    assert_eq!(format_source_tag(SourceKind::App, false), Some("App"));
    assert_eq!(format_source_tag(SourceKind::Ide, false), Some("IDE"));
    assert_eq!(format_source_tag(SourceKind::Cli, true), Some("AGY"));
    assert_eq!(format_source_tag(SourceKind::App, true), Some("App"));
    assert_eq!(format_source_tag(SourceKind::Ide, true), Some("IDE"));
    assert_eq!(format_source_tag(SourceKind::ClaudeCode, true), Some("Claude"));
    assert_eq!(format_source_tag(SourceKind::Codex, true), Some("Codex"));
    assert_eq!(format_source_tag(SourceKind::GrokBuild, true), Some("Grok"));
    assert_eq!(format_source_tag(SourceKind::GeminiCli, true), Some("Gemini"));
}

#[test]
fn test_redact_data_dir_and_active_sources_all_agents() {
    assert_eq!(redact_data_dir(Path::new(r"C:\Users\alice\.claude")), "~/.claude");
    assert_eq!(redact_data_dir(Path::new("/home/alice/.claude/")), "~/.claude");
    assert_eq!(redact_data_dir(Path::new(r"C:\Users\alice\.config\claude")), "~/.config/claude");
    assert_eq!(redact_data_dir(Path::new("/home/alice/.config/claude/")), "~/.config/claude");
    assert_eq!(redact_data_dir(Path::new(r"C:\Users\alice\.codex")), "~/.codex");
    assert_eq!(redact_data_dir(Path::new("/Users/alice/.codex/")), "~/.codex");
    assert_eq!(redact_data_dir(Path::new(r"C:\Users\alice\.grok")), "~/.grok");
    assert_eq!(redact_data_dir(Path::new("/home/alice/.grok/")), "~/.grok");
    assert_eq!(redact_data_dir(Path::new(r"C:\Users\alice\.gemini\tmp")), "~/.gemini/tmp");
    assert_eq!(redact_data_dir(Path::new("/home/alice/.gemini/tmp/")), "~/.gemini/tmp");
    assert_eq!(
        redact_data_dir(Path::new(r"C:\Users\alice\.gemini\antigravity")),
        "~/.gemini/antigravity"
    );
    assert_eq!(
        redact_data_dir(Path::new(r"C:\Users\alice\.gemini\antigravity-ide")),
        "~/.gemini/antigravity-ide"
    );
    // Custom paths stay redacted
    assert_eq!(redact_data_dir(Path::new(r"D:\Private\my-codex-home")), "<已脱敏目录>");
    assert_eq!(redact_data_dir(Path::new(r"C:\Users\alice\.gemini")), "<已脱敏目录>");

    let dirs = vec![
        (SourceKind::Cli, std::path::PathBuf::from(r"C:\Users\alice\.gemini\antigravity-cli")),
        (SourceKind::ClaudeCode, std::path::PathBuf::from(r"C:\Users\alice\.claude")),
        (SourceKind::Codex, std::path::PathBuf::from(r"C:\Users\alice\.codex")),
        (SourceKind::GeminiCli, std::path::PathBuf::from(r"C:\Users\alice\.gemini")),
    ];
    let red_line = format_active_sources_line(&dirs, Path::new("."), true);
    assert!(red_line.contains("~/.gemini/antigravity-cli"));
    assert!(red_line.contains("~/.claude"));
    assert!(red_line.contains("~/.codex"));
    assert!(red_line.contains("~/.gemini/tmp"));
    assert!(!red_line.contains("alice"));
}

#[test]
fn test_reasoning_tokens_thinking_and_non_agy_gen_secs_formatting() {
    let mut s_codex = make_session("codex-1", "C:/Users/alice/app", "gpt-5.3-codex", (2026, 11, 24), 1);
    s_codex.source = SourceKind::Codex;
    mutate_turns(&mut s_codex, |turns| {
        turns[0].set_reasoning_tokens(1_250);
        turns[0].set_thinking_chars(0);
        turns[0].set_gen_secs(None);
    });
    assert!(s_codex.turns[0].has_thinking());
    assert_eq!(format_turn_thinking(&s_codex.turns[0]).as_deref(), Some("1,250 tok"));

    // Even when both reasoning_tokens and thinking_chars are set (e.g. Gemini CLI), prefer `X tok`
    let mut t_gem = s_codex.turns[0];
    t_gem.set_thinking_chars(88);
    assert!(t_gem.has_thinking());
    assert_eq!(format_turn_thinking(&t_gem).as_deref(), Some("1,250 tok"));

    // Antigravity / Claude plaintext thinking shows `X 字`
    let mut s_agy = make_session("agy-1", "C:/Users/alice/app", "gemini-4-neon-xhigh", (2026, 11, 24), 1);
    s_agy.source = SourceKind::Cli;
    mutate_turns(&mut s_agy, |turns| {
        turns[0].set_reasoning_tokens(0);
        turns[0].set_thinking_chars(420);
        turns[0].set_gen_secs(None);
    });
    assert!(s_agy.turns[0].has_thinking());
    assert_eq!(format_turn_thinking(&s_agy.turns[0]).as_deref(), Some("420 字"));

    // No thinking -> None
    let mut t_plain = s_agy.turns[0];
    t_plain.set_thinking_chars(0);
    assert!(!t_plain.has_thinking());
    assert_eq!(format_turn_thinking(&t_plain), None);

    // Clipboard notes: non-AGY turn with gen_secs=None uses "当前日志无总耗时记录" & reasoning tokens
    let view = DashboardView::new(false, DateScope::All, false, true, false);
    let codex_clip = view.format_call_detail_clipboard(None, &s_codex, &s_codex.turns[0], None);
    assert!(codex_clip.contains("- 总耗时: - (当前日志无总耗时记录)"));
    assert!(codex_clip.contains("思考: 1,250 tok"));
    assert!(!codex_clip.contains("1,250 字"));

    let agy_clip = view.format_call_detail_clipboard(None, &s_agy, &s_agy.turns[0], None);
    assert!(agy_clip.contains("- 总耗时: - (纯回复 / 压缩步骤无结束时间)"));
    assert!(agy_clip.contains("思考: 420 字"));
}

#[test]
fn test_on_hide_releases_caches_and_preserves_prefs() {
    let s1 = make_session("s1", "C:/Users/a/repo", "gemini-4-neon-xhigh", (2026, 11, 24), 3);
    let agg = crate::stats::aggregate_sessions(std::slice::from_ref(&s1));
    let mut view = DashboardView::new(true, DateScope::Days7, true, true, true);
    view.active_tab = Tab::Sessions;
    view.cached_sessions = vec![s1];
    view.cached_agg = agg;
    view.hit_boxes.push(HitBox {
        rect: rect_f(0.0, 0.0, 50.0, 20.0),
        action: ClickAction::Refresh,
    });
    view.plot_rects.push(rect_f(10.0, 10.0, 100.0, 50.0));
    view.discrete_plots.push(DiscretePlot::VerticalBars {
        plot: rect_f(0.0, 0.0, 100.0, 50.0),
        n: 5,
    });
    let _ = view.display_sessions(None, true);
    let _ = view.format_session_id(None, "s1"); // lazily builds redactor
    assert!(view.redactor_built.get());

    // Populate transient banners, toast timers, and an empty-but-overallocated search_query
    view.set_banner_status("导出成功", false);
    view.set_pricing_status("已保存", false);
    let future = Instant::now() + std::time::Duration::from_secs(5);
    view.copied_until = Some(future);
    view.session_copied_until = Some(future);
    view.resume_cmd_copied_until = Some(future);
    view.call_copied_until = Some(future);
    view.search_query = "temporary query that allocates heap".into();
    view.search_query.clear();
    assert!(view.search_query.capacity() > 0);

    view.on_hide();

    // Heavy caches, transient banners/timers, and empty search buffer are released and marked dirty
    assert!(view.cached_sessions.is_empty());
    assert_eq!(view.cached_sessions.capacity(), 0);
    assert!(view.pinned_out_of_scope.is_empty());
    assert!(view.hit_boxes.is_empty());
    assert!(view.plot_rects.is_empty());
    assert!(view.discrete_plots.is_empty());
    assert!(!view.redactor_built.get());
    assert!(view.surface.is_none());
    assert!(view.dirty_filter);
    assert!(view.banner_status.is_none());
    assert!(view.pricing_status.is_none());
    assert!(view.copied_until.is_none());
    assert!(view.session_copied_until.is_none());
    assert!(view.resume_cmd_copied_until.is_none());
    assert!(view.call_copied_until.is_none());
    assert_eq!(view.search_query.capacity(), 0);

    // User preferences and navigation state stay intact
    assert!(view.fresh_only);
    assert_eq!(view.scope, DateScope::Days7);
    assert!(view.cost_mode);
    assert!(view.privacy_mode);
    assert_eq!(view.active_tab, Tab::Sessions);
}

#[test]
fn test_compiled_turn_filter_utc_range_parity() {
    let day = NaiveDate::from_ymd_opt(2026, 11, 25).unwrap(); // Wednesday of 2026-W48
    let prev_day = day.pred_opt().unwrap();
    let next_day = day.succ_opt().unwrap();
    let (wk_mon, wk_sun) = iso_week_bounds("2026-W48").unwrap();
    let before_wk = wk_mon.pred_opt().unwrap();
    let after_wk = wk_sun.succ_opt().unwrap();

    let make_local_ts = |d: NaiveDate, h: u32, m: u32, s: u32| -> DateTime<Utc> {
        Local
            .from_local_datetime(&d.and_hms_opt(h, m, s).unwrap())
            .earliest()
            .unwrap()
            .with_timezone(&Utc)
    };
    let probe_times = [
        make_local_ts(before_wk, 23, 59, 59),
        make_local_ts(wk_mon, 0, 0, 0),
        make_local_ts(prev_day, 23, 59, 59),
        make_local_ts(day, 0, 0, 0),
        make_local_ts(day, 12, 34, 56),
        make_local_ts(day, 23, 59, 59),
        make_local_ts(next_day, 0, 0, 0),
        make_local_ts(wk_sun, 23, 59, 59),
        make_local_ts(after_wk, 0, 0, 0),
    ];

    let date_f = SessionFilter::Date("2026-11-25".into());
    let compiled_date = date_f.compile();
    assert!(matches!(compiled_date, CompiledTurnFilter::UtcRange(..)));

    let week_f = SessionFilter::Week("2026-W48".into());
    let compiled_week = week_f.compile();
    assert!(matches!(compiled_week, CompiledTurnFilter::UtcRange(..)));

    let bad_date = SessionFilter::Date("not-a-date".into());
    let compiled_bad = bad_date.compile();
    assert!(matches!(compiled_bad, CompiledTurnFilter::Never));

    let m_id = intern_str_id("m");
    for ts in probe_times {
        let turn = TurnRecord::new(
            0,
            Some(ts),
            m_id,
            false,
            1,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        );
        let local_d = ts.with_timezone(&Local).date_naive();
        assert_eq!(compiled_date.matches_turn(&turn), local_d == day, "date mismatch at {ts}");
        assert_eq!(
            compiled_week.matches_turn(&turn),
            local_d >= wk_mon && local_d <= wk_sun,
            "week mismatch at {ts}"
        );
        assert!(!compiled_bad.matches_turn(&turn));
    }

    // Turn with timestamp_utc == None never matches Date/Week filters
    let none_turn = TurnRecord::new(
        0,
        None,
        m_id,
        false,
        1,
        0,
        0,
        0,
        1,
        0,
        0,
        0,
        0,
        None,
        CostBreakdown::default(),
    );
    assert!(!compiled_date.matches_turn(&none_turn));
    assert!(!compiled_week.matches_turn(&none_turn));
}

#[test]
fn test_ensure_filtered_defers_session_rows_cache_off_sessions_tab() {
    let s1 = make_session("s1", "C:/Users/a/repo", "gemini-4-neon-xhigh", (2026, 11, 25), 2);
    let s2 = make_session("s2", "C:/Users/a/repo", "claude-opus-4-6", (2026, 11, 25), 3);
    let sessions = vec![s1, s2];
    let agg = crate::stats::aggregate_sessions(&sessions);
    let snap = ScanSnapshot {
        data_dir: std::path::PathBuf::from("."),
        data_dirs: Vec::new(),
        sessions,
        agg,
        active_health: None,
        statusline: None,
        statusline_changed: false,
        quota_providers: Vec::new(),
        budget: BudgetConfig::default(),
        budget_changed: false,
        budget_path: None,
        session_meta: HashMap::new(),
        session_meta_changed: false,
        session_meta_path: None,
        archived_sessions_count: 0,
        archive_enabled: false,
        archive_path: None,
        model_rate_labels: HashMap::new(),
        pricing_rows: Vec::new(),
        pricing_path: None,
        custom_pricing_count: 0,
        pricing_changed: false,
        skipped_empty: 0,
        skipped_lines: 0,
        files_cached: 0,
        files_reparsed: 0,
        scan_ms: 0.0,
        warning: None,
    };

    // On Tab::Overview, ensure_filtered must NOT eagerly build session_rows_cache
    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.active_tab = Tab::Overview;
    view.selected_session = Some("stale-deleted-id".into());
    view.ensure_filtered(&snap);
    assert!(view.borrowing_all_scope);
    assert!(view.cached_sessions.is_empty());
    assert_eq!(view.cached_sessions.capacity(), 0);
    assert!(view.session_rows_cache.borrow().is_none());
    assert!(view.selected_session.is_none());

    // On Tab::Sessions, ensure_filtered populates session_rows_cache and selects first row
    view.active_tab = Tab::Sessions;
    view.mark_data_dirty();
    view.ensure_filtered(&snap);
    assert!(view.borrowing_all_scope);
    assert!(view.cached_sessions.is_empty());
    assert!(view.session_rows_cache.borrow().is_some());
    assert!(view.selected_session.is_some());
}

#[test]
fn test_fmt_buf_stack_utf8_truncation_safety() {
    let mut b = FmtBuf::new();
    let _ = write!(b, "{:.1}/{:.1} GB", 16.34, 32.0);
    assert_eq!(b.as_str(), "16.3/32.0 GB");
    b.clear();
    let _ = write!(b, "{}", "测".repeat(30)); // 90 bytes > 64-byte stack buf
    assert!(b.as_str().len() <= 64);
    assert_eq!(b.as_str().chars().count(), 21); // 21 * 3 = 63 bytes on valid char boundary
}

#[test]
fn test_lazy_redactor_builds_only_in_privacy_mode() {
    let s1 = make_session("uuid-1", "C:/Users/alice/secret", "gemini-4-neon-xhigh", (2026, 11, 24), 2);
    let agg = crate::stats::aggregate_sessions(std::slice::from_ref(&s1));
    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.cached_sessions = vec![s1];
    view.cached_agg = agg;

    // Non-privacy mode never builds redactor tables
    assert_eq!(view.format_session_id(None, "uuid-1").as_ref(), "uuid-1");
    assert!(!view.redactor_built.get());

    // Flipping privacy_mode lazily builds on first access
    view.privacy_mode = true;
    let rid = view.format_session_id(None, "uuid-1");
    assert!(view.redactor_built.get());
    assert!(rid.starts_with("S-"));

    // Toggling privacy_mode off clears the redactor immediately
    let mut human = true;
    let mut light = false;
    let _ = view.apply_action(HWND::default(), ClickAction::TogglePrivacyMode, None, &mut human, &mut light);
    assert!(!view.privacy_mode);
    assert!(!view.redactor_built.get());
}

#[test]
fn test_discrete_plot_hover_gating() {
    let mut view = DashboardView::new(false, DateScope::Today, false, true, false);
    view.discrete_plots.push(DiscretePlot::VerticalBars {
        plot: rect_f(100.0, 100.0, 100.0, 50.0),
        n: 4, // slots: [100..125), [125..150), [150..175), [175..200)
    });
    view.discrete_plots.push(DiscretePlot::Heatmap(HeatmapGridGeom {
        gx0: 10.0,
        gy0: 10.0,
        cell: 10.0,
        gap: 2.0,
        n_weeks: 3,
    }));
    view.discrete_plots.push(DiscretePlot::RowRects {
        bounds: rect_f(300.0, 10.0, 80.0, 45.0),
        rows: vec![
            rect_f(300.0, 10.0, 80.0, 20.0),
            rect_f(300.0, 35.0, 80.0, 20.0),
        ],
    });
    view.discrete_plots.push(DiscretePlot::TimeSeries {
        x0: 400.0,
        pr: 490.0,
        pt_y: 10.0,
        pb_y: 60.0,
        dx: 10.0,
        n: 10,
    });

    // VerticalBars: entering bar 0 repaints once; moving inside bar 0 skips; entering bar 1 repaints once
    assert!(view.on_mouse_move(105.0, 120.0));
    assert!(!view.on_mouse_move(118.0, 130.0));
    assert!(view.on_mouse_move(130.0, 120.0));
    assert!(!view.on_mouse_move(145.0, 120.0));

    // Heatmap: entering cell (0,0) repaints; moving inside same cell skips; hitting gap leaves cell
    assert!(view.on_mouse_move(12.0, 12.0));
    assert!(!view.on_mouse_move(18.0, 18.0));
    assert!(view.on_mouse_move(21.0, 15.0)); // in gap -> None
    assert!(!view.on_mouse_move(21.5, 15.0));

    // RowRects: entering row 0 repaints; moving inside row 0 skips; row 1 repaints
    assert!(view.on_mouse_move(310.0, 15.0));
    assert!(!view.on_mouse_move(360.0, 20.0));
    assert!(view.on_mouse_move(310.0, 40.0));

    // TimeSeries: quantized by dx=10; moving within same sample skips; next sample repaints
    assert!(view.on_mouse_move(401.0, 30.0));
    assert!(!view.on_mouse_move(403.0, 35.0));
    assert!(view.on_mouse_move(412.0, 30.0));

    // Leaving everything repaints once, then on_mouse_leave returns false
    assert!(view.on_mouse_move(0.0, 0.0));
    assert!(!view.on_mouse_leave());
}

#[test]
fn test_telemetry_tick_repaint_modes() {
    let mut view = DashboardView::new(false, DateScope::Today, false, true, false);
    view.dirty_filter = false;
    view.active_tab = Tab::Overview;
    view.overview_top = OverviewTopMode::WeeklyCompare;

    let mut tel = SystemTelemetry::new(4);
    tel.latest.cpu_pct = 24.4;
    tel.latest.mem_pct = 51.2;
    tel.latest.mem_used_gb = 16.34;
    tel.latest.mem_total_gb = 32.0;

    // First tick with no previous sig and no surface falls back to Full
    assert_eq!(view.on_telemetry_tick(&tel), TelemetryRepaintMode::Full);

    // Once signature is recorded, identical displayed values return Skip
    view.last_hero_telemetry_sig = Some(HeroTelemetrySig::from_telemetry(&tel));
    assert_eq!(view.on_telemetry_tick(&tel), TelemetryRepaintMode::Skip);

    // Sub-rounding jitter (24.4 -> 24.1, still "24%"; 16.34 -> 16.32, still "16.3") also returns Skip
    tel.latest.cpu_pct = 24.1;
    tel.latest.mem_used_gb = 16.32;
    assert_eq!(view.on_telemetry_tick(&tel), TelemetryRepaintMode::Skip);

    // Tab::System always requires Full repaint for live 90s waveform
    view.active_tab = Tab::System;
    assert_eq!(view.on_telemetry_tick(&tel), TelemetryRepaintMode::Full);
    view.active_tab = Tab::Overview;

    // Toast expiry forces a Full repaint to clear the banner
    view.had_active_toast = true;
    assert_eq!(view.on_telemetry_tick(&tel), TelemetryRepaintMode::Full);
    view.had_active_toast = false;

    // Visible CPU% change with no retained surface returns Full (caller falls back)
    tel.latest.cpu_pct = 37.0;
    assert_eq!(view.on_telemetry_tick(&tel), TelemetryRepaintMode::Full);
}

#[test]
fn test_zero_clone_all_scope_parity_and_cow_formatting() {
    let mut parent = make_session(
        "p-all-0001",
        "C:/Users/alice/my-repo",
        "gemini-4-neon-xhigh",
        (2026, 11, 24),
        3,
    );
    parent.title = "主会话标题".into();
    let mut child = make_session(
        "c-all-0002",
        "C:/Users/alice/my-repo",
        "claude-opus-4-6",
        (2026, 11, 24),
        2,
    );
    child.title = "子任务".into();
    child.is_subagent = true;
    child.parent_id = Some(parent.conversation_id.clone());
    child.parent_title = parent.title.clone();

    let sessions = vec![parent.clone(), child.clone()];
    let agg = crate::stats::aggregate_sessions(&sessions);
    let snap = ScanSnapshot {
        data_dir: std::path::PathBuf::from("."),
        data_dirs: Vec::new(),
        sessions,
        agg,
        active_health: None,
        statusline: None,
        statusline_changed: false,
        quota_providers: Vec::new(),
        budget: BudgetConfig::default(),
        budget_changed: false,
        budget_path: None,
        session_meta: HashMap::new(),
        session_meta_changed: false,
        session_meta_path: None,
        archived_sessions_count: 0,
        archive_enabled: false,
        archive_path: None,
        model_rate_labels: HashMap::new(),
        pricing_rows: Vec::new(),
        pricing_path: None,
        custom_pricing_count: 0,
        pricing_changed: false,
        skipped_empty: 0,
        skipped_lines: 0,
        files_cached: 0,
        files_reparsed: 0,
        scan_ms: 0.0,
        warning: None,
    };

    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.active_tab = Tab::Sessions;
    view.ensure_filtered(&snap);

    // DateScope::All borrows directly from &snap without cloning sessions/agg
    assert!(view.borrowing_all_scope);
    assert!(view.cached_sessions.is_empty());
    assert_eq!(view.cached_sessions.capacity(), 0);
    assert_eq!(view.active_sessions(Some(&snap)).len(), 2);
    assert_eq!(view.active_agg(Some(&snap)).total.calls, 5);

    // Non-privacy Cow<'_, str> formatters borrow directly without heap allocation
    assert!(matches!(
        view.format_session_id(Some(&snap), &parent.conversation_id),
        Cow::Borrowed("p-all-00")
    ));
    assert!(matches!(
        view.format_session_title(Some(&snap), &parent),
        Cow::Borrowed("主会话标题")
    ));
    assert!(matches!(
        view.format_workspace_short(Some(&snap), &parent.workspace),
        Cow::Borrowed("my-repo")
    ));

    // Grouped sessions, subagent count, detail, calls, and exports all resolve against &snap
    let rows = view.display_sessions_for_tab(Some(&snap));
    assert_eq!(rows.len(), 1);
    assert_eq!(view.row_session(&rows[0], Some(&snap)).conversation_id, "p-all-0001");
    assert_eq!(view.count_subagents_of("p-all-0001", Some(&snap)).0, 1);
    assert!(view.session_for_detail("p-all-0001", Some(&snap)).is_some());
    assert_eq!(view.call_rows(Some(&snap)).len(), 5);
    assert!(view.export_sessions_csv(Some(&snap)).contains("p-all-00"));
    assert!(view.export_calls_csv(Some(&snap)).contains("p-all-00"));
    assert!(view.export_daily_csv(&snap).contains("2026-11-24"));
    let js = view.export_snapshot_json(&snap);
    assert!(js.contains("p-all-00"));

    // Privacy redactor still builds cleanly from borrowed &snap
    view.privacy_mode = true;
    let red_id = view.format_session_id(Some(&snap), "p-all-0001");
    assert_eq!(red_id.as_ref(), "S-001");
    let red_ws = view.format_workspace_short(Some(&snap), "C:/Users/alice/my-repo");
    assert_eq!(red_ws.as_ref(), "项目 A");
}

#[test]
fn test_fmt_buf_and_workspace_slice_parity() {
    let mut b = FmtBuf::new();
    for n in [
        0u64,
        1,
        42,
        999,
        1_000,
        1_234,
        12_345,
        999_999,
        1_000_000,
        1_540_000,
        999_999_999,
        2_500_000_000,
    ] {
        b.clear();
        fmt_commas_buf(&mut b, n);
        assert_eq!(b.as_str(), fmt_commas(n), "commas({n})");
        b.clear();
        fmt_compact_buf(&mut b, n);
        assert_eq!(b.as_str(), fmt_compact(n), "compact({n})");
        b.clear();
        fmt_num_buf(&mut b, n, true);
        assert_eq!(b.as_str(), fmt_num(n, true), "num_h({n})");
        b.clear();
        fmt_num_buf(&mut b, n, false);
        assert_eq!(b.as_str(), fmt_num(n, false), "num_exact({n})");
    }

    for usd in [0.0, 0.0001, 0.0009, 0.001, 0.005, 0.1234, 1.25, 12.34, 999.99, 1_234.56, 12_345.0] {
        b.clear();
        fmt_usd_compact_buf(&mut b, usd);
        assert_eq!(b.as_str(), fmt_usd_compact(usd), "usd_compact({usd})");
        b.clear();
        fmt_usd_precise_buf(&mut b, usd);
        assert_eq!(b.as_str(), fmt_usd_precise(usd), "usd_precise({usd})");
        b.clear();
        fmt_usd_buf(&mut b, usd, true);
        assert_eq!(b.as_str(), fmt_usd_compact(usd), "usd_h({usd})");
        b.clear();
        fmt_usd_buf(&mut b, usd, false);
        assert_eq!(b.as_str(), fmt_usd_precise(usd), "usd_exact({usd})");
    }

    let unpriced = CostBreakdown {
        unpriced_calls: 2,
        ..Default::default()
    };
    b.clear();
    fmt_cost_buf(&mut b, &unpriced, 2, true);
    assert_eq!(b.as_str(), fmt_cost_compact(&unpriced, 2));
    b.clear();
    fmt_cost_buf(&mut b, &unpriced, 2, false);
    assert_eq!(b.as_str(), fmt_cost(&unpriced, 2, false));

    let partial = CostBreakdown {
        input_usd: 1.25,
        unpriced_calls: 1,
        ..Default::default()
    };
    b.clear();
    fmt_cost_buf(&mut b, &partial, 3, true);
    assert_eq!(b.as_str(), fmt_cost_compact(&partial, 3));
    b.clear();
    fmt_cost_buf(&mut b, &partial, 3, false);
    assert_eq!(b.as_str(), fmt_cost(&partial, 3, false));

    for ws in [
        "",
        "(未知工作区)",
        "C:\\Users\\alice\\agent-home\\",
        "/home/alice/projects/gauge/",
        "simple-repo",
        "///",
    ] {
        assert_eq!(
            workspace_short_slice(ws),
            crate::stats::workspace_short_name(ws),
            "ws={ws}"
        );
    }

    assert_eq!(str_prefix_chars("abcdef123456", 8), "abcdef12");
    assert_eq!(str_prefix_chars("你好世界测试", 3), "你好世");
    assert_eq!(str_prefix_chars("short", 8), "short");
}

#[test]
fn test_custom_unbounded_scope_zero_clone_and_resize_keeps_surface() {
    let s1 = make_session("s1", "C:/Users/a/repo", "gemini-4-neon-xhigh", (2026, 11, 24), 2);
    let sessions = vec![s1];
    let agg = crate::stats::aggregate_sessions(&sessions);
    let snap = ScanSnapshot {
        data_dir: std::path::PathBuf::from("."),
        data_dirs: Vec::new(),
        sessions,
        agg,
        active_health: None,
        statusline: None,
        statusline_changed: false,
        quota_providers: Vec::new(),
        budget: BudgetConfig::default(),
        budget_changed: false,
        budget_path: None,
        session_meta: HashMap::new(),
        session_meta_changed: false,
        session_meta_path: None,
        archived_sessions_count: 0,
        archive_enabled: false,
        archive_path: None,
        model_rate_labels: HashMap::new(),
        pricing_rows: Vec::new(),
        pricing_path: None,
        custom_pricing_count: 0,
        pricing_changed: false,
        skipped_empty: 0,
        skipped_lines: 0,
        files_cached: 0,
        files_reparsed: 0,
        scan_ms: 0.0,
        warning: None,
    };

    let mut view = DashboardView::new(false, DateScope::Custom, false, true, false);
    view.custom_since = None;
    view.custom_until = None;
    view.ensure_filtered(&snap);
    assert!(
        view.borrowing_all_scope,
        "DateScope::Custom(None, None) must borrow snapshot without cloning sessions"
    );
    assert!(view.cached_sessions.is_empty());
    assert_eq!(view.cached_sessions.capacity(), 0);
    assert_eq!(view.active_sessions(Some(&snap)).len(), 1);
    assert_eq!(view.active_agg(Some(&snap)).total.calls, 2);

    view.last_hero_telemetry_sig = Some(HeroTelemetrySig {
        cpu_pct_round: 10,
        mem_pct_round: 20,
        mem_used_tenth: 100,
        mem_total_tenth: 320,
        cpu_cores: 8,
    });
    view.hero_block4_layout = Some(HeroBlock4Layout {
        band: rect_f(0.0, 0.0, 100.0, 50.0),
        x3: 0.0,
        y: 0.0,
        h: 50.0,
        b4: rect_f(0.0, 0.0, 100.0, 50.0),
    });
    view.on_resize_or_dpi_change();
    assert!(view.last_hero_telemetry_sig.is_none());
    assert!(view.hero_block4_layout.is_none());
}

#[test]
fn test_scrollbar_drag_track_jump_clamp_and_release() {
    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.max_scroll = 90;
    view.scroll_rows = 0;
    // 10 visible out of 100 total rows along a 200 DIP track [100..300], card_right = 500
    let sb = compute_vertical_scrollbar(500.0, 100.0, 300.0, 10, 100, 0, 90)
        .expect("scrollbar geometry present when max_scroll > 0");
    assert!((sb.thumb_h - 24.0).abs() < 0.01, "clamped min thumb height 24 DIP");
    assert!((sb.thumb_y - 100.0).abs() < 0.01);
    assert!(hit_rect(&sb.hit_rect, 490.0, 150.0), "14 DIP hit zone");
    assert!(!hit_rect(&sb.hit_rect, 480.0, 150.0), "outside hit zone");
    view.scrollbar = Some(sb);

    // Hover enter/leave updates cursor state and triggers repaint once.
    assert!(view.on_mouse_move(492.0, 110.0));
    assert!(view.is_hovering_interactive());
    assert!(!view.on_mouse_move(493.0, 112.0));

    // 1) Thumb press preserves grab offset (thumb [100..124], grab at y=110 => grab_y=10)
    assert!(view.on_mouse_down(492.0, 110.0));
    assert!(view.is_dragging_scrollbar());
    assert_eq!(view.scroll_rows, 0, "pressing on thumb does not jump");

    // Drag halfway down travel (travel = 200 - 24 = 176; half = 88 -> thumb_top = 188 -> y = 198)
    assert!(view.on_mouse_move(450.0, 198.0), "drag works even when cursor moves horizontally off track");
    assert_eq!(view.scroll_rows, 45);

    // Drag far past bottom clamps cleanly to max_scroll; far above top clamps to 0.
    assert!(view.on_mouse_move(492.0, 999.0));
    assert_eq!(view.scroll_rows, 90);
    assert!(view.on_mouse_move(492.0, -50.0));
    assert_eq!(view.scroll_rows, 0);

    // Mouse leave during active capture must NOT cancel drag.
    assert!(!view.on_mouse_leave());
    assert!(view.is_dragging_scrollbar());

    // Release via WM_LBUTTONUP consumes the up-event and ends drag.
    assert!(view.on_mouse_up_scrollbar());
    assert!(!view.is_dragging_scrollbar());
    assert!(!view.on_mouse_up_scrollbar(), "second release is a no-op");

    // 2) Track click below thumb jumps thumb center directly to click y and starts dragging.
    assert!(view.on_mouse_down(492.0, 288.0));
    assert!(view.is_dragging_scrollbar());
    assert_eq!(view.scroll_rows, 90, "clicking near bottom of track jumps to bottom");

    // 3) Capture loss cleanly aborts drag.
    assert!(view.on_capture_changed());
    assert!(!view.is_dragging_scrollbar());
}

#[test]
fn test_compact_call_row_and_calls_cache_release_off_tab() {
    assert!(
        std::mem::size_of::<CallRow>() <= 12,
        "CallRow must stay compact <= 12 B (got {})",
        std::mem::size_of::<CallRow>()
    );
    let r1 = CallRow::new(false, 42, 1234, Some(95));
    assert!(!r1.out_of_scope());
    assert_eq!(r1.sess_idx(), 42);
    assert_eq!(r1.turn_idx(), 1234);
    assert_eq!(r1.gap_secs(), Some(95));

    let r2 = CallRow::new(true, 7, 0, None);
    assert!(r2.out_of_scope());
    assert_eq!(r2.sess_idx(), 7);
    assert_eq!(r2.turn_idx(), 0);
    assert_eq!(r2.gap_secs(), None);

    let s1 = make_session("s1", "C:/Users/a/repo", "gemini-4-neon-xhigh", (2026, 11, 25), 4);
    let mut view = DashboardView::new(false, DateScope::All, false, true, false);
    view.cached_sessions = vec![s1];
    view.active_tab = Tab::Calls;
    assert_eq!(view.call_rows(None).len(), 4);
    assert!(view.call_rows_cache.borrow().is_some());

    // Switching off Tab::Calls immediately releases `call_rows_cache`.
    let mut human = true;
    let mut light = false;
    let _ = view.apply_action(
        HWND::default(),
        ClickAction::SelectTab(Tab::Overview),
        None,
        &mut human,
        &mut light,
    );
    assert!(
        view.call_rows_cache.borrow().is_none(),
        "call_rows_cache must drop when switching off Tab::Calls"
    );
}
