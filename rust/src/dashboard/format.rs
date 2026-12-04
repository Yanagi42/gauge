//! Stack-allocated hot-path formatters, source/workspace labels, and privacy redactor.

use chrono::{DateTime, Datelike, Local};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use crate::pricing::CostBreakdown;
use crate::stats::{fmt_commas, AggregatedStats, SessionInfo, SourceKind, TurnRecord};

/// Zero-allocation stack formatter for short hot-path labels (`"24%"`, `"12轮"`, `"16.3/32.0 GB"`).
pub(in crate::dashboard) struct FmtBuf {
    buf: [u8; 64],
    len: usize,
}

impl FmtBuf {
    #[inline]
    pub(in crate::dashboard) fn new() -> Self {
        Self {
            buf: [0u8; 64],
            len: 0,
        }
    }

    #[inline]
    pub(in crate::dashboard) fn clear(&mut self) {
        self.len = 0;
    }

    #[inline]
    pub(in crate::dashboard) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl std::fmt::Write for FmtBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len().saturating_sub(self.len);
        if bytes.len() <= avail {
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        } else {
            let mut take = avail;
            while take > 0 && !s.is_char_boundary(take) {
                take -= 1;
            }
            self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
            self.len += take;
        }
        Ok(())
    }
}

/// Zero-allocation slice mirror of `stats::workspace_short_name`.
#[inline]
pub(in crate::dashboard) fn workspace_short_slice(workspace: &str) -> &str {
    let trimmed = workspace.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed == "(未知工作区)" || trimmed == "(unknown)" {
        return "";
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
}

/// Zero-allocation UTF-8 safe prefix slice of at most `max_chars` scalar values.
#[inline]
pub(in crate::dashboard) fn str_prefix_chars(s: &str, max_chars: usize) -> &str {
    if s.is_ascii() {
        return &s[..s.len().min(max_chars)];
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

pub(in crate::dashboard) fn fmt_commas_buf(buf: &mut FmtBuf, mut v: u64) {
    let mut rev = [0u8; 26];
    let mut n = 0usize;
    let mut digits = 0usize;
    loop {
        if digits > 0 && digits % 3 == 0 {
            rev[n] = b',';
            n += 1;
        }
        rev[n] = b'0' + (v % 10) as u8;
        n += 1;
        digits += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    rev[..n].reverse();
    if let Ok(s) = std::str::from_utf8(&rev[..n]) {
        let _ = buf.write_str(s);
    }
}

pub(in crate::dashboard) fn fmt_compact_buf(buf: &mut FmtBuf, v: u64) {
    if v >= 1_000_000_000 {
        let _ = write!(buf, "{:.2}B", v as f64 / 1_000_000_000.0);
    } else if v >= 1_000_000 {
        let _ = write!(buf, "{:.2}M", v as f64 / 1_000_000.0);
    } else if v >= 10_000 {
        let _ = write!(buf, "{:.1}K", v as f64 / 1_000.0);
    } else if v >= 1_000 {
        let _ = write!(buf, "{:.2}K", v as f64 / 1_000.0);
    } else {
        let _ = write!(buf, "{v}");
    }
}

#[inline]
pub(in crate::dashboard) fn fmt_num_buf(buf: &mut FmtBuf, v: u64, human: bool) {
    if human {
        fmt_compact_buf(buf, v);
    } else {
        fmt_commas_buf(buf, v);
    }
}

pub(in crate::dashboard) fn fmt_usd_compact_buf(buf: &mut FmtBuf, v: f64) {
    if !v.is_finite() || v <= 0.0 {
        let _ = buf.write_str("$0.00");
        return;
    }
    if v >= 10_000.0 {
        let _ = write!(buf, "${:.1}K", v / 1_000.0);
    } else if v >= 1_000.0 {
        let _ = write!(buf, "${:.2}K", v / 1_000.0);
    } else if v >= 0.01 {
        let _ = write!(buf, "${v:.2}");
    } else if v >= 0.001 {
        let _ = write!(buf, "${v:.3}");
    } else {
        let _ = buf.write_str("<$0.001");
    }
}

pub(in crate::dashboard) fn fmt_usd_precise_buf(buf: &mut FmtBuf, v: f64) {
    if !v.is_finite() || v <= 0.0 {
        let _ = buf.write_str("$0.00");
        return;
    }
    if v >= 1_000.0 {
        let rounded = (v * 100.0).round() as u64;
        let dollars = rounded / 100;
        let cents = rounded % 100;
        let _ = buf.write_str("$");
        fmt_commas_buf(buf, dollars);
        let _ = write!(buf, ".{cents:02}");
    } else if v >= 0.01 {
        let _ = write!(buf, "${v:.2}");
    } else if v >= 0.0001 {
        let _ = write!(buf, "${v:.4}");
    } else {
        let _ = buf.write_str("<$0.0001");
    }
}

#[inline]
pub(in crate::dashboard) fn fmt_usd_buf(buf: &mut FmtBuf, v: f64, human: bool) {
    if human {
        fmt_usd_compact_buf(buf, v);
    } else {
        fmt_usd_precise_buf(buf, v);
    }
}

pub(in crate::dashboard) fn fmt_cost_buf(buf: &mut FmtBuf, cost: &CostBreakdown, calls: u64, human: bool) {
    if calls == 0 {
        let _ = buf.write_str("$0.00");
        return;
    }
    if cost.is_fully_unpriced(calls) {
        let _ = buf.write_str("-");
        return;
    }
    fmt_usd_buf(buf, cost.total_usd(), human);
    if cost.has_unpriced() {
        let _ = buf.write_str("*");
    }
}

pub(in crate::dashboard) fn is_unknown_workspace(ws: &str) -> bool {
    let t = ws.trim();
    t.is_empty() || t == "(未知工作区)" || t == "(unknown)"
}

pub(in crate::dashboard) fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

pub(in crate::dashboard) fn alpha_label(mut idx: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'A' + (idx % 26) as u8) as char);
        if idx < 26 {
            break;
        }
        idx = idx / 26 - 1;
    }
    chars.into_iter().rev().collect()
}

pub fn redact_data_dir(path: &Path) -> String {
    let norm = path.to_string_lossy().replace('\\', "/");
    let trimmed = norm.trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    for suffix in ["antigravity-cli", "antigravity", "antigravity-ide", "tmp"] {
        if lower == format!(".gemini/{suffix}") || lower.ends_with(&format!("/.gemini/{suffix}")) {
            return format!("~/.gemini/{suffix}");
        }
    }
    for suffix in [".config/claude", ".claude", ".codex", ".grok"] {
        if lower == suffix || lower.ends_with(&format!("/{suffix}")) {
            return format!("~/{suffix}");
        }
    }
    "<已脱敏目录>".to_string()
}

/// Returns the quiet monochrome badge text (without brackets) for a session's `SourceKind`.
/// When `has_non_antigravity` is `false`, preserves legacy behavior (`Cli` has no prefix;
/// `App` / `IDE` / `自定义` stay unchanged). When non-AGY agents exist, labels all sources
/// uniformly as `AGY` / `App` / `IDE` / `Claude` / `Codex` / `Grok` / `Gemini`.
pub fn format_source_tag(source: SourceKind, has_non_antigravity: bool) -> Option<&'static str> {
    match source {
        SourceKind::Cli => has_non_antigravity.then_some("AGY"),
        SourceKind::App => Some("App"),
        SourceKind::Ide => Some("IDE"),
        SourceKind::ClaudeCode => Some("Claude"),
        SourceKind::Codex => Some("Codex"),
        SourceKind::GrokBuild => Some("Grok"),
        SourceKind::GeminiCli => Some("Gemini"),
        SourceKind::Custom => Some(if has_non_antigravity { "AGY" } else { "自定义" }),
    }
}

/// Formats turn thinking/reasoning metadata: prefers exact `reasoning_tokens` (`X tok`, used by
/// Codex & Gemini CLI) over plaintext `thinking_chars` (`X 字`, used by Antigravity & Claude Code).
pub fn format_turn_thinking(t: &TurnRecord) -> Option<String> {
    if !t.has_thinking() {
        return None;
    }
    if t.reasoning_tokens() > 0 {
        Some(format!("{} tok", fmt_commas(t.reasoning_tokens())))
    } else if t.thinking_chars() > 0 {
        Some(format!("{} 字", fmt_commas(t.thinking_chars())))
    } else {
        None
    }
}

/// Formats all active read-only source directories for the System tab footer (privacy-safe when redacted).
pub fn format_active_sources_line(
    data_dirs: &[(SourceKind, std::path::PathBuf)],
    fallback_dir: &Path,
    privacy_mode: bool,
) -> String {
    let fmt_one = |kind: SourceKind, dir: &Path| -> String {
        let eff_path: std::borrow::Cow<'_, Path> = if kind == SourceKind::GeminiCli
            && dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(".gemini"))
        {
            std::borrow::Cow::Owned(dir.join("tmp"))
        } else {
            std::borrow::Cow::Borrowed(dir)
        };
        let path_disp = if privacy_mode {
            redact_data_dir(&eff_path)
        } else {
            eff_path.display().to_string()
        };
        format!("[{}] {}", kind.label_short(), path_disp)
    };
    if data_dirs.is_empty() {
        let disp = if privacy_mode {
            redact_data_dir(fallback_dir)
        } else {
            fallback_dir.display().to_string()
        };
        return format!("活跃来源: {disp}");
    }
    let parts: Vec<String> = data_dirs.iter().map(|(k, p)| fmt_one(*k, p)).collect();
    format!("活跃来源({}): {}", data_dirs.len(), parts.join(" · "))
}

#[inline]
pub(in crate::dashboard) fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    let hb = haystack.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    let first = nb[0];
    for i in 0..=(hb.len() - nb.len()) {
        if hb[i].to_ascii_lowercase() == first
            && hb[i + 1..i + nb.len()]
                .iter()
                .zip(&nb[1..])
                .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            return true;
        }
    }
    false
}

pub(in crate::dashboard) fn source_matches_query(source: SourceKind, q: &str) -> bool {
    if contains_ascii_icase(source.label_short(), q) || contains_ascii_icase(source.as_str(), q) {
        return true;
    }
    let fam = source.agent_family();
    if contains_ascii_icase(fam.label_short(), q) || contains_ascii_icase(fam.label_full(), q) {
        return true;
    }
    fam.search_aliases()
        .iter()
        .any(|alias| contains_ascii_icase(alias, q))
}

pub fn redact_pricing_path(path: Option<&Path>) -> String {
    let fname = path
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("pricing.json");
    format!("./{fname}")
}

#[derive(Debug, Clone, Default)]
pub struct Redactor {
    session_ids: HashMap<String, String>,
    session_titles: HashMap<String, String>,
    parent_titles: HashMap<String, String>,
    workspaces: HashMap<String, String>,
}

impl Redactor {
    pub fn build(sessions: &[SessionInfo], agg: &AggregatedStats) -> Self {
        Self::build_slices(sessions, &[], agg)
    }

    /// Zero-clone builder over primary in-scope sessions + optional out-of-scope pinned sessions.
    pub fn build_slices(
        primary: &[SessionInfo],
        extra: &[SessionInfo],
        agg: &AggregatedStats,
    ) -> Self {
        let mut out = Self::default();

        // 1) Deterministic workspace aliases ranked by total token volume descending.
        let mut ws_ranked: Vec<(&str, u64)> = agg
            .by_workspace
            .iter()
            .filter(|(ws, _)| !is_unknown_workspace(ws))
            .map(|(ws, (_, c))| (ws.as_str(), c.total_tokens()))
            .collect();
        ws_ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        for (idx, (ws, _)) in ws_ranked.into_iter().enumerate() {
            out.workspaces
                .insert(ws.to_string(), format!("项目 {}", alpha_label(idx)));
        }
        let mut next_ws = out.workspaces.len();
        let mut extra_ws: Vec<&str> = primary
            .iter()
            .chain(extra.iter())
            .map(|s| s.workspace.as_str())
            .filter(|ws| !is_unknown_workspace(ws) && !out.workspaces.contains_key(*ws))
            .collect();
        extra_ws.sort_unstable();
        extra_ws.dedup();
        for ws in extra_ws {
            out.workspaces
                .insert(ws.to_string(), format!("项目 {}", alpha_label(next_ws)));
            next_ws += 1;
        }

        // 2) Deterministic session & subagent aliases (preserves parent-child linkage).
        let present: HashSet<&str> = primary
            .iter()
            .chain(extra.iter())
            .map(|s| s.conversation_id.as_str())
            .collect();
        let mut root_nums: HashMap<&str, usize> = HashMap::new();
        let mut root_idx = 0usize;
        for s in primary.iter().chain(extra.iter()) {
            let attached_child = s.is_subagent
                && s.parent_id
                    .as_deref()
                    .map(|pid| present.contains(pid))
                    .unwrap_or(false);
            if attached_child {
                continue;
            }
            root_idx += 1;
            root_nums.insert(s.conversation_id.as_str(), root_idx);
            let sid = format!("S-{root_idx:03}");
            let title = if s.is_subagent {
                format!("子会话 #{root_idx}")
            } else {
                format!("会话 #{root_idx}")
            };
            out.session_ids.insert(s.conversation_id.clone(), sid);
            out.session_titles.insert(s.conversation_id.clone(), title.clone());
            out.parent_titles.insert(s.conversation_id.clone(), title);
        }

        let mut sub_counts: HashMap<&str, usize> = HashMap::new();
        let mut orphan_parent_idx = 0usize;
        for s in primary.iter().chain(extra.iter()) {
            if let Some(pid) = s.parent_id.as_deref() {
                if s.is_subagent {
                    if let Some(&p_num) = root_nums.get(pid) {
                        let c = sub_counts.entry(pid).or_insert(0);
                        *c += 1;
                        let sub_n = *c;
                        out.session_ids
                            .insert(s.conversation_id.clone(), format!("S-{p_num:03}.{sub_n}"));
                        out.session_titles
                            .insert(s.conversation_id.clone(), format!("子任务 #{p_num}.{sub_n}"));
                    } else if !out.parent_titles.contains_key(pid) {
                        orphan_parent_idx += 1;
                        out.parent_titles
                            .insert(pid.to_string(), format!("父任务 #{orphan_parent_idx}"));
                        out.session_ids
                            .entry(pid.to_string())
                            .or_insert_with(|| format!("P-{orphan_parent_idx:03}"));
                    }
                }
            }
        }

        out
    }

    pub fn session_id(&self, cid: &str) -> String {
        self.session_ids
            .get(cid)
            .cloned()
            .unwrap_or_else(|| "S-???".to_string())
    }

    pub fn session_title(&self, s: &SessionInfo) -> String {
        self.session_titles
            .get(&s.conversation_id)
            .cloned()
            .unwrap_or_else(|| {
                if s.is_subagent {
                    "子会话".to_string()
                } else {
                    "会话".to_string()
                }
            })
    }

    pub fn parent_title(&self, pid: &str) -> String {
        self.parent_titles
            .get(pid)
            .or_else(|| self.session_titles.get(pid))
            .cloned()
            .unwrap_or_else(|| "父任务".to_string())
    }

    pub fn workspace_label(&self, ws: &str) -> String {
        if is_unknown_workspace(ws) {
            "(未知工作区)".to_string()
        } else {
            self.workspaces
                .get(ws)
                .cloned()
                .unwrap_or_else(|| "项目 ?".to_string())
        }
    }

    pub fn workspace_short(&self, ws: &str) -> String {
        if workspace_short_slice(ws).is_empty() {
            String::new()
        } else {
            self.workspace_label(ws)
        }
    }
}


/// Compact human-scannable Chinese relative timestamp for session rows (`刚刚`/`3m前`/`2h前`/`昨天`/`04/12`).
pub fn fmt_relative_time_cn(ts: Option<DateTime<Local>>, now: DateTime<Local>) -> String {
    let Some(t) = ts else {
        return "-".to_string();
    };
    let delta = now.signed_duration_since(t).num_seconds();
    if delta < 60 {
        return "刚刚".to_string();
    }
    if delta < 3600 {
        return format!("{}m前", delta / 60);
    }
    let today = now.date_naive();
    let d = t.date_naive();
    if d == today && delta < 86_400 {
        return format!("{}h前", delta / 3600);
    }
    if today.signed_duration_since(d).num_days() == 1 {
        return "昨天".to_string();
    }
    if d.year() == today.year() {
        t.format("%m/%d").to_string()
    } else {
        t.format("%y/%m/%d").to_string()
    }
}


pub(in crate::dashboard) fn preview_short_model(display: &str) -> String {
    let t = display.trim();
    if t.is_empty() {
        return String::new();
    }
    let clean = t
        .strip_prefix("models/")
        .unwrap_or(t)
        .replace(" (Preview)", "")
        .replace(" (preview)", "")
        .replace(" (High)", "")
        .replace(" (Low)", "");
    if clean.chars().count() > 20 {
        let mut s: String = clean.chars().take(19).collect();
        s.push('…');
        s
    } else {
        clean
    }
}

