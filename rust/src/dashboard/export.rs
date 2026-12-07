//! Privacy-aware CSV/JSON snapshot exporters and editor/statusline text formatters.

use chrono::{Local, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::pricing::{fmt_rate_plain, PricingTableRow};
use crate::quota::{
    format_statusline_settings_snippet, format_tui_statusline_command,
    resolve_agy_statusline_exe_path, BudgetConfig,
};
use crate::stats::{DateScope, ScanSnapshot, TokenCounts};

use super::format::{csv_escape, str_prefix_chars, workspace_short_slice, Redactor};
use super::DashboardView;

impl DashboardView {
    /// Per-call CSV (UTF-8 BOM). Only token metadata and tool *names* are exported — never
    /// prompts, tool arguments, or outputs; session labels follow privacy mode.
    pub fn export_calls_csv(&self, snapshot: Option<&ScanSnapshot>) -> String {
        let mut out = String::from("\u{FEFF}time,session_id,source,step,model,kind,tools,tool_count,input_tokens,cache_read_tokens,cache_write_tokens,output_tokens,reasoning_tokens,total_tokens,context_tokens,cache_hit_pct,thinking_chars,gen_secs,output_tps,gap_secs,cost_usd,workspace,session_title\n");
        self.with_call_rows(snapshot, |rows, _, _, _| {
            for r in rows {
                let s = self.call_session(r, snapshot);
                let t = &s.turns[r.turn_idx()];
                let time = t
                    .timestamp_utc()
                    .map(|u| u.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_default();
                let kind = if t.is_checkpoint() {
                    "compaction"
                } else if !t.has_tools() {
                    "reply"
                } else {
                    "tool_call"
                };
                let cost_b = t.cost_breakdown();
                let cost = if cost_b.is_fully_unpriced(1) {
                    String::new()
                } else {
                    format!("{:.6}", cost_b.total_usd())
                };
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:.2},{},{},{},{},{},{},{}\n",
                    time,
                    csv_escape(&self.format_session_id(snapshot, &s.conversation_id)),
                    s.source.as_str(),
                    t.step_index(),
                    csv_escape(t.model_str()),
                    kind,
                    csv_escape(&s.join_turn_tools(t, ";")),
                    t.tool_count(),
                    t.input_tokens(),
                    t.cache_read_tokens(),
                    t.cache_write_tokens(),
                    t.output_tokens(),
                    t.reasoning_tokens(),
                    t.total_tokens(),
                    t.total_input(),
                    t.cache_hit_rate(),
                    t.thinking_chars(),
                    t.gen_ds()
                        .map(|ds| {
                            if ds % 10 == 0 {
                                (ds / 10).to_string()
                            } else {
                                format!("{:.1}", ds as f64 / 10.0)
                            }
                        })
                        .unwrap_or_default(),
                    t.output_tps().map(|v| format!("{v:.1}")).unwrap_or_default(),
                    r.gap_secs().map(|g| g.to_string()).unwrap_or_default(),
                    cost,
                    csv_escape(&self.format_workspace_label(snapshot, &s.workspace)),
                    csv_escape(&self.format_session_title(snapshot, s)),
                ));
            }
        });
        out
    }


    pub fn format_budget_fields(cfg: &BudgetConfig) -> [String; 4] {
        let fmt_b = |v: f64| if v > 0.0 { format!("{v:.2}") } else { String::new() };
        [
            fmt_b(cfg.daily_usd),
            fmt_b(cfg.weekly_usd),
            format!("{:.0}", cfg.warn_pct),
            format!("{:.0}", cfg.critical_pct),
        ]
    }

    pub fn format_custom_date_fields(&self) -> [String; 2] {
        [
            self.custom_since
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default(),
            self.custom_until
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default(),
        ]
    }

    pub fn format_statusline_config_snippet() -> String {
        let exe = resolve_agy_statusline_exe_path();
        format_statusline_settings_snippet(&exe)
    }

    pub fn format_statusline_tui_command() -> String {
        let exe = resolve_agy_statusline_exe_path();
        format_tui_statusline_command(&exe)
    }

    pub fn export_sessions_csv(&self, snapshot: Option<&ScanSnapshot>) -> String {
        let mut out = String::from("\u{FEFF}id,source,archived,last_active,calls,active_secs,thinking_turns,model,cache_hit_pct,input_tokens,cache_read_tokens,cache_write_tokens,output_tokens,total_tokens,cost_usd,peak_context,workspace,title\n");
        let csv_esc = |s: &str| {
            if s.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s.to_string()
            }
        };
        for row in self.display_sessions(snapshot, true) {
            let s = self.row_session(&row, snapshot);
            let sid = self.format_session_id(snapshot, &s.conversation_id);
            let title = self.format_session_title(snapshot, s);
            let ws = self.format_workspace_label(snapshot, &s.workspace);
            let last = row
                .last_time
                .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            let c = row.counts;
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{},{:.2},{},{},{},{},{},{:.6},{},{},{}\n",
                csv_esc(&sid),
                s.source.as_str(),
                s.is_archived,
                csv_esc(&last),
                c.calls,
                s.active_duration_secs(),
                s.thinking_turns,
                csv_esc(&row.primary_model),
                c.cache_hit_rate(),
                c.input_tokens,
                c.cache_read_tokens,
                c.cache_write_tokens,
                c.output_tokens,
                c.total_tokens(),
                c.cost.total_usd(),
                c.peak_context,
                csv_esc(&ws),
                csv_esc(&title),
            ));
        }
        out
    }

    pub fn export_daily_csv(&self, snapshot: &ScanSnapshot) -> String {
        let by_day = if self.tab_uses_scope() {
            &self.active_agg(Some(snapshot)).by_day
        } else {
            &snapshot.agg.by_day
        };
        let mut out = String::from("\u{FEFF}date,calls,input_tokens,cache_read_tokens,cache_write_tokens,output_tokens,total_tokens,non_cached_tokens,cache_hit_pct,cost_usd,cache_saved_usd,peak_context\n");
        for (day, c) in by_day {
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{},{:.2},{:.6},{:.6},{}\n",
                day,
                c.calls,
                c.input_tokens,
                c.cache_read_tokens,
                c.cache_write_tokens,
                c.output_tokens,
                c.total_tokens(),
                c.non_cached_tokens(),
                c.cache_hit_rate(),
                c.cost.total_usd(),
                c.cost.cache_saved_usd,
                c.peak_context,
            ));
        }
        out
    }

    pub fn export_snapshot_json(&self, snapshot: &ScanSnapshot) -> String {
        let tc_json = |c: &TokenCounts| {
            json!({
                "calls": c.calls,
                "input_tokens": c.input_tokens,
                "cache_read_tokens": c.cache_read_tokens,
                "cache_write_tokens": c.cache_write_tokens,
                "output_tokens": c.output_tokens,
                "total_tokens": c.total_tokens(),
                "non_cached_tokens": c.non_cached_tokens(),
                "cache_hit_rate_pct": (c.cache_hit_rate() * 100.0).round() / 100.0,
                "peak_context": c.peak_context,
                "cost_usd": (c.cost.total_usd() * 1e6).round() / 1e6,
                "cache_saved_usd": (c.cost.cache_saved_usd * 1e6).round() / 1e6,
            })
        };
        let use_full = !self.tab_uses_scope() && self.scope != DateScope::All;
        let full_redactor = if use_full && self.privacy_mode {
            Some(Redactor::build(&snapshot.sessions, &snapshot.agg))
        } else {
            None
        };
        let agg_ref = if use_full {
            &snapshot.agg
        } else {
            self.active_agg(Some(snapshot))
        };
        let scope_str = if use_full {
            format!("{:?}", DateScope::All)
        } else {
            format!("{:?}", self.scope)
        };
        let sessions_v: Vec<Value> = if use_full {
            snapshot
                .sessions
                .iter()
                .map(|s| {
                    let (sid, title, ws) = if let Some(red) = full_redactor.as_ref() {
                        (
                            red.session_id(&s.conversation_id),
                            red.session_title(s),
                            red.workspace_label(&s.workspace),
                        )
                    } else {
                        let short_ws = workspace_short_slice(&s.workspace);
                        (
                            str_prefix_chars(&s.conversation_id, 8).to_string(),
                            s.title.clone(),
                            if short_ws.is_empty() {
                                "(未知工作区)".to_string()
                            } else {
                                short_ws.to_string()
                            },
                        )
                    };
                    json!({
                        "id": sid,
                        "title": title,
                        "workspace": ws,
                        "source": s.source.as_str(),
                        "is_archived": s.is_archived,
                        "primary_model": s.primary_model(),
                        "active_duration_secs": s.active_duration_secs(),
                        "thinking_turns": s.thinking_turns,
                        "tools": s.tool_counts(),
                        "stats": tc_json(&s.counts),
                    })
                })
                .collect()
        } else {
            self.display_sessions(Some(snapshot), true)
                .into_iter()
                .map(|r| {
                    let s = self.row_session(&r, Some(snapshot));
                    json!({
                        "id": self.format_session_id(Some(snapshot), &s.conversation_id),
                        "title": self.format_session_title(Some(snapshot), s),
                        "workspace": self.format_workspace_label(Some(snapshot), &s.workspace),
                        "source": s.source.as_str(),
                        "is_archived": s.is_archived,
                        "primary_model": r.primary_model.as_ref(),
                        "active_duration_secs": s.active_duration_secs(),
                        "thinking_turns": s.thinking_turns,
                        "tools": s.tool_counts(),
                        "stats": tc_json(&r.counts),
                    })
                })
                .collect()
        };
        let by_day: BTreeMap<&String, Value> = agg_ref
            .by_day
            .iter()
            .map(|(k, c)| (k, tc_json(c)))
            .collect();
        let by_model: BTreeMap<&String, Value> = agg_ref
            .by_model
            .iter()
            .map(|(k, c)| (k, tc_json(c)))
            .collect();
        let by_agent: BTreeMap<&str, Value> = agg_ref
            .by_agent
            .iter()
            .map(|(fam, (cnt, c))| {
                (
                    fam.as_str(),
                    json!({
                        "label": fam.label_full(),
                        "sessions": cnt,
                        "stats": tc_json(c),
                    }),
                )
            })
            .collect();
        let payload = json!({
            "exported_at": Utc::now().to_rfc3339(),
            "redacted": self.privacy_mode,
            "scope": scope_str,
            "overview": tc_json(&agg_ref.total),
            "active_duration_secs": agg_ref.total_active_secs,
            "thinking_turns": agg_ref.total_thinking_turns,
            "by_agent": by_agent,
            "by_tool": agg_ref.by_tool,
            "by_day": by_day,
            "by_model": by_model,
            "sessions": sessions_v,
            "archived_sessions_count": snapshot.archived_sessions_count,
        });
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into())
    }

    pub fn format_row_fields(row: &PricingTableRow) -> [String; 5] {
        let model = row.model.clone();
        if let Some(r) = row.rate {
            [
                model,
                fmt_rate_plain(r.input),
                fmt_rate_plain(r.cache_read),
                fmt_rate_plain(r.cache_write),
                fmt_rate_plain(r.output),
            ]
        } else {
            [model, String::new(), "0.00".to_string(), String::new(), String::new()]
        }
    }
}
