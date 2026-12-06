//! Strictly read-only incremental adapter for xAI Grok Build (`grok`) local session logs.
//!
//! Strict pure-text whitelist under `<root>` (`$GROK_HOME` or `~/.grok`):
//!   - `<root>/sessions/<encoded-cwd>/<session-id>/usage.json` (authoritative per-turn token usage)
//!   - `<root>/sessions/<encoded-cwd>/<session-id>/summary.json` (optional title, cwd, timestamps)
//!   - `<root>/sessions/<encoded-cwd>/<session-id>/events.jsonl` (optional tool calls & loop timestamps;
//!     skipped in `summary_only` mode)
//!   - `<root>/sessions/<encoded-cwd>/<session-id>/subagents/<child-id>/meta.json` (optional parent link)
//!
//! Strictly NEVER opens or touches `session_search.sqlite`, `worktrees.db`, `auth.json`,
//! `config.toml`, `trusted_folders.toml`, `agent_id`, `models_cache.json`, `settings_cache.json`,
//! `prompt_history.jsonl`, `updates.jsonl`, `chat_history.jsonl`, or any symlink.
//! Every directory and file access passes `SafeFs` (non-symlink + canonical-root containment).

use chrono::{DateTime, Utc};
use memchr::memmem;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::pricing::CostBreakdown;
use crate::sources::{
    clean_single_line, compute_running_hint, non_symlink_dir, parse_timestamp_utc,
    retain_latest_turn_for_summary, AdapterPoll, FileSig, ParsedSession, SafeFs,
    SessionSummaryData, SourceAdapter, SourceScanResult,
};
use crate::stats::{
    intern_str_id, push_tools_into_pool, LocalTzCache, SourceKind, StrId, TurnRecord,
};

const MAX_CALL_SPLIT: usize = 2000;

#[derive(Debug, Clone, Default)]
struct UsageModelEntry {
    input_tokens: u64,
    output_tokens: u64,
    cached_read_tokens: u64,
    cache_creation_tokens: u64,
    reasoning_tokens: u64,
    model_calls: u64,
}

#[derive(Debug, Clone, Default)]
struct CachedSummary {
    sig: FileSig,
    id: String,
    cwd: String,
    title: String,
    current_model: String,
}

#[derive(Debug, Clone, Default)]
struct CachedSubagentLink {
    sig: FileSig,
    parent_id: String,
    child_id: String,
    description: String,
    child_cwd: String,
}

#[derive(Debug, Clone, Default)]
struct EventTurnTrace {
    loop_timestamps: Vec<Option<DateTime<Utc>>>,
    loop_tools: Vec<Vec<StrId>>,
}

#[derive(Debug, Clone, Default)]
struct ParsedEvents {
    /// Keyed by 0-based `turn_number` from `turn_started` (corresponds to `usage.json` `turnNumber - 1`).
    by_turn: HashMap<u64, EventTurnTrace>,
    last_step_running: bool,
    skipped_lines: usize,
}

#[derive(Debug, Clone)]
struct CachedGrokSession {
    usage_sig: FileSig,
    summary_sig: Option<FileSig>,
    events_sig: Option<FileSig>,
    session_id: String,
    workspace: String,
    title: String,
    turns: Arc<[TurnRecord]>,
    tool_pool: Arc<[StrId]>,
    summary_data: Option<Arc<SessionSummaryData>>,
    last_step_running: bool,
    skipped_lines: usize,
}

pub struct GrokBuildAdapter {
    safe_fs: SafeFs,
    session_cache: HashMap<PathBuf, CachedGrokSession>,
    summary_cache: HashMap<PathBuf, CachedSummary>,
    subagent_meta_cache: HashMap<PathBuf, CachedSubagentLink>,
    session_hints: HashMap<String, (String, String)>,
    summary_only: bool,
    has_scanned: bool,
    last_found_root: bool,
}

impl GrokBuildAdapter {
    pub fn new(root: PathBuf) -> Self {
        Self {
            safe_fs: SafeFs::new(root),
            session_cache: HashMap::new(),
            summary_cache: HashMap::new(),
            subagent_meta_cache: HashMap::new(),
            session_hints: HashMap::new(),
            summary_only: false,
            has_scanned: false,
            last_found_root: false,
        }
    }

    fn sessions_dir(&self) -> PathBuf {
        self.safe_fs.root().join("sessions")
    }

    fn refresh_summary(&mut self, summary_path: &Path) -> Option<CachedSummary> {
        let Some((sig, freshly_canon)) = self.safe_fs.is_safe_regular_file_checked(summary_path) else {
            self.summary_cache.remove(summary_path);
            return None;
        };
        if let Some(prev) = self.summary_cache.get(summary_path) {
            if prev.sig == sig {
                return Some(prev.clone());
            }
        }
        let fh = self.safe_fs.open_for_read(summary_path, freshly_canon)?;
        let parsed = parse_summary_file(fh, sig);
        self.summary_cache
            .insert(summary_path.to_path_buf(), parsed.clone());
        Some(parsed)
    }

    fn scan_internal(
        &mut self,
        scan_now_utc: DateTime<Utc>,
        skip_if_unchanged: bool,
    ) -> AdapterPoll {
        self.safe_fs.refresh_root();
        let sessions_dir = self.sessions_dir();
        if !non_symlink_dir(&sessions_dir) {
            let had_any = !self.session_cache.is_empty() || self.last_found_root;
            self.session_cache.clear();
            self.summary_cache.clear();
            self.subagent_meta_cache.clear();
            self.session_hints.clear();
            self.safe_fs.retain_verified(&HashSet::new());
            self.safe_fs.retain_verified_dirs(&HashSet::new());
            self.has_scanned = true;
            self.last_found_root = false;
            if skip_if_unchanged && !had_any {
                return AdapterPoll::Unchanged {
                    found_root: false,
                    files_cached: 0,
                    skipped_empty: 0,
                    skipped_lines: 0,
                };
            }
            return AdapterPoll::Changed(SourceScanResult::default());
        }

        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
        let mut seen_session_dirs: HashSet<PathBuf> = HashSet::new();
        let mut seen_summary_paths: HashSet<PathBuf> = HashSet::new();
        let mut seen_meta_paths: HashSet<PathBuf> = HashSet::new();

        struct DiscoveredSession {
            dir: PathBuf,
            dir_name: String,
            decoded_cwd: String,
            usage_path: PathBuf,
            usage_sig: Option<(FileSig, bool)>,
            summary_path: PathBuf,
            events_path: PathBuf,
        }

        let mut discovered: Vec<DiscoveredSession> = Vec::new();
        let mut any_changed = !self.has_scanned || !self.last_found_root;

        if self.safe_fs.is_safe_dir(&sessions_dir) {
            seen_dirs.insert(sessions_dir.clone());
            if let Ok(cwd_entries) = fs::read_dir(&sessions_dir) {
                for cwd_entry in cwd_entries.flatten() {
                    let cwd_dir = cwd_entry.path();
                    if !non_symlink_dir(&cwd_dir) || !self.safe_fs.is_safe_dir(&cwd_dir) {
                        continue;
                    }
                    seen_dirs.insert(cwd_dir.clone());
                    let decoded_cwd = cwd_dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(percent_decode_utf8)
                        .unwrap_or_default();

                    let Ok(sess_entries) = fs::read_dir(&cwd_dir) else {
                        continue;
                    };
                    for sess_entry in sess_entries.flatten() {
                        let sdir = sess_entry.path();
                        if !non_symlink_dir(&sdir) || !self.safe_fs.is_safe_dir(&sdir) {
                            continue;
                        }
                        seen_dirs.insert(sdir.clone());
                        let dir_name = sdir
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        if dir_name.is_empty() {
                            continue;
                        }

                        // Scan optional `subagents/<child-id>/meta.json` for parent→child linkage.
                        let sub_root = sdir.join("subagents");
                        if non_symlink_dir(&sub_root) && self.safe_fs.is_safe_dir(&sub_root) {
                            seen_dirs.insert(sub_root.clone());
                            if let Ok(sub_entries) = fs::read_dir(&sub_root) {
                                for sub_entry in sub_entries.flatten() {
                                    let ch_dir = sub_entry.path();
                                    if !non_symlink_dir(&ch_dir) || !self.safe_fs.is_safe_dir(&ch_dir)
                                    {
                                        continue;
                                    }
                                    seen_dirs.insert(ch_dir.clone());
                                    let meta_path = ch_dir.join("meta.json");
                                    let Some((msig, mcanon)) =
                                        self.safe_fs.is_safe_regular_file_checked(&meta_path)
                                    else {
                                        continue;
                                    };
                                    seen_files.insert(meta_path.clone());
                                    seen_meta_paths.insert(meta_path.clone());
                                    let unchanged = self
                                        .subagent_meta_cache
                                        .get(&meta_path)
                                        .is_some_and(|prev| prev.sig == msig);
                                    if !unchanged {
                                        if let Some(fh) = self.safe_fs.open_for_read(&meta_path, mcanon) {
                                            let child_fallback = ch_dir
                                                .file_name()
                                                .and_then(|s| s.to_str())
                                                .unwrap_or("");
                                            if let Some(link) = parse_subagent_meta(
                                                fh,
                                                msig,
                                                &dir_name,
                                                child_fallback,
                                            ) {
                                                self.subagent_meta_cache
                                                    .insert(meta_path, link);
                                                any_changed = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        let usage_path = sdir.join("usage.json");
                        let usage_sig = self.safe_fs.is_safe_regular_file_checked(&usage_path);
                        if usage_sig.is_some() {
                            seen_files.insert(usage_path.clone());
                        }
                        let summary_path = sdir.join("summary.json");
                        let events_path = sdir.join("events.jsonl");

                        discovered.push(DiscoveredSession {
                            dir: sdir,
                            dir_name,
                            decoded_cwd: decoded_cwd.clone(),
                            usage_path,
                            usage_sig,
                            summary_path,
                            events_path,
                        });
                    }
                }
            }
        }

        let prev_meta_len = self.subagent_meta_cache.len();
        self.subagent_meta_cache
            .retain(|k, _| seen_meta_paths.contains(k));
        if self.subagent_meta_cache.len() != prev_meta_len {
            any_changed = true;
        }

        let mut child_to_link: HashMap<String, CachedSubagentLink> =
            HashMap::with_capacity(self.subagent_meta_cache.len());
        for link in self.subagent_meta_cache.values() {
            if !link.child_id.is_empty() && !link.parent_id.is_empty() {
                child_to_link.insert(link.child_id.clone(), link.clone());
            }
        }

        let mut files_cached = 0usize;
        let mut files_reparsed = 0usize;
        let mut skipped_empty = 0usize;
        let mut skipped_lines = 0usize;

        for item in &discovered {
            let summary = self.refresh_summary(&item.summary_path);
            if summary.is_some() {
                seen_files.insert(item.summary_path.clone());
                seen_summary_paths.insert(item.summary_path.clone());
            }
            let summary_sig = summary.as_ref().map(|s| s.sig);

            let Some((usage_sig, usage_canon)) = item.usage_sig else {
                skipped_empty += 1;
                continue;
            };

            seen_session_dirs.insert(item.dir.clone());

            let events_sig_pair = if self.summary_only {
                None
            } else {
                let p = self.safe_fs.is_safe_regular_file_checked(&item.events_path);
                if p.is_some() {
                    seen_files.insert(item.events_path.clone());
                }
                p
            };
            let events_sig = events_sig_pair.map(|(s, _)| s);

            let need_reparse = match self.session_cache.get(&item.dir) {
                Some(entry)
                    if entry.usage_sig == usage_sig
                        && entry.summary_sig == summary_sig
                        && entry.events_sig == events_sig =>
                {
                    files_cached += 1;
                    false
                }
                _ => true,
            };

            if need_reparse {
                let Some(ufh) = self.safe_fs.open_for_read(&item.usage_path, usage_canon) else {
                    continue;
                };
                let events = if let Some((_, ev_canon)) = events_sig_pair {
                    self.safe_fs
                        .open_for_read(&item.events_path, ev_canon)
                        .map(parse_events_file)
                        .unwrap_or_default()
                } else {
                    ParsedEvents::default()
                };

                let mut fresh = parse_grok_session(
                    ufh,
                    usage_sig,
                    summary.as_ref(),
                    events,
                    events_sig,
                    &item.dir_name,
                    &item.decoded_cwd,
                );
                if self.summary_only {
                    let mut tz = LocalTzCache::new();
                    let keep_tail = usage_sig
                        .mtime_utc()
                        .is_none_or(|m| (Utc::now() - m).num_seconds() <= crate::health::HEALTH_TAIL_RETAIN_SECS);
                    fresh.summary_data = Some(Arc::new(SessionSummaryData::from_turns_with_tail(
                        &fresh.turns,
                        &mut tz,
                        keep_tail,
                    )));
                    fresh.turns = retain_latest_turn_for_summary(&fresh.turns);
                    fresh.tool_pool = Arc::from([]);
                }
                files_reparsed += 1;
                any_changed = true;
                self.session_cache.insert(item.dir.clone(), fresh);
            }
        }

        let prev_sess_len = self.session_cache.len();
        self.session_cache
            .retain(|k, _| seen_session_dirs.contains(k));
        if self.session_cache.len() != prev_sess_len {
            any_changed = true;
        }
        self.summary_cache
            .retain(|k, _| seen_summary_paths.contains(k));
        self.safe_fs.retain_verified(&seen_files);
        self.safe_fs.retain_verified_dirs(&seen_dirs);

        self.has_scanned = true;
        self.last_found_root = true;

        if skip_if_unchanged && !any_changed {
            for entry in self.session_cache.values() {
                skipped_lines += entry.skipped_lines;
                if entry.turns.is_empty() {
                    skipped_empty += 1;
                }
            }
            return AdapterPoll::Unchanged {
                found_root: true,
                files_cached,
                skipped_empty,
                skipped_lines,
            };
        }

        let mut sessions = Vec::with_capacity(self.session_cache.len());
        let mut fresh_hints: HashMap<String, (String, String)> =
            HashMap::with_capacity(discovered.len());

        for item in &discovered {
            if let Some(sm) = self.summary_cache.get(&item.summary_path) {
                let cid = if !sm.id.is_empty() {
                    sm.id.clone()
                } else {
                    item.dir_name.clone()
                };
                let ws = if !sm.cwd.is_empty() {
                    sm.cwd.clone()
                } else {
                    item.decoded_cwd.clone()
                };
                if !sm.title.is_empty() || !ws.is_empty() {
                    fresh_hints.insert(cid, (sm.title.clone(), ws));
                }
            }
        }

        for cached in self.session_cache.values() {
            skipped_lines += cached.skipped_lines;
            if cached.turns.is_empty() {
                skipped_empty += 1;
                continue;
            }
            let link = child_to_link.get(&cached.session_id);
            let is_subagent = link.is_some();
            let parent_id = link
                .map(|l| l.parent_id.clone())
                .filter(|p| !p.is_empty() && p != &cached.session_id);

            let title = if !cached.title.is_empty() {
                cached.title.clone()
            } else if let Some(desc) = link.map(|l| l.description.as_str()).filter(|s| !s.is_empty())
            {
                desc.to_string()
            } else if is_subagent {
                "(子会话)".to_string()
            } else {
                cached.session_id.clone()
            };
            let raw_workspace = if !cached.workspace.is_empty() {
                cached.workspace.clone()
            } else if let Some(cw) = link.map(|l| l.child_cwd.as_str()).filter(|s| !s.is_empty()) {
                cw.to_string()
            } else {
                String::new()
            };
            let workspace = if raw_workspace.is_empty() {
                "(未知工作区)".to_string()
            } else {
                raw_workspace.clone()
            };

            if !title.is_empty() || !raw_workspace.is_empty() {
                fresh_hints.insert(cached.session_id.clone(), (title.clone(), raw_workspace));
            }

            let last_file_mtime_utc = cached.usage_sig.mtime_utc();
            let is_running_hint =
                compute_running_hint(cached.last_step_running, last_file_mtime_utc, scan_now_utc);

            sessions.push(ParsedSession {
                conversation_id: cached.session_id.clone(),
                title,
                workspace,
                source: SourceKind::GrokBuild,
                is_subagent,
                parent_id,
                parent_title: String::new(),
                turns: Arc::clone(&cached.turns),
                tool_pool: Arc::clone(&cached.tool_pool),
                summary: cached.summary_data.clone(),
                last_file_mtime_utc,
                last_step_running: cached.last_step_running,
                is_running_hint,
            });
        }

        self.session_hints = fresh_hints;
        AdapterPoll::Changed(SourceScanResult {
            sessions,
            skipped_empty,
            skipped_lines,
            files_cached,
            files_reparsed,
            found_root: true,
        })
    }
}

impl SourceAdapter for GrokBuildAdapter {
    fn kind(&self) -> SourceKind {
        SourceKind::GrokBuild
    }

    fn root(&self) -> &Path {
        self.safe_fs.root()
    }

    fn watched_dirs(&self) -> Vec<PathBuf> {
        let p = self.sessions_dir();
        if non_symlink_dir(&p) {
            vec![p]
        } else {
            Vec::new()
        }
    }

    fn lookup_session_hint(&mut self, cid: &str) -> Option<(String, String)> {
        self.session_hints.get(cid).cloned()
    }

    fn scan(&mut self, scan_now_utc: DateTime<Utc>) -> SourceScanResult {
        match self.scan_internal(scan_now_utc, false) {
            AdapterPoll::Changed(res) => res,
            AdapterPoll::Unchanged {
                found_root,
                files_cached,
                skipped_empty,
                skipped_lines,
            } => SourceScanResult {
                found_root,
                files_cached,
                skipped_empty,
                skipped_lines,
                ..Default::default()
            },
            AdapterPoll::Delta { .. } => SourceScanResult::default(),
        }
    }

    fn poll_changes(&mut self, scan_now_utc: DateTime<Utc>) -> AdapterPoll {
        self.scan_internal(scan_now_utc, self.has_scanned)
    }

    fn set_summary_only(&mut self, enabled: bool) {
        if self.summary_only != enabled {
            self.summary_only = enabled;
            self.session_cache.clear();
            self.has_scanned = false;
        }
    }

    fn load_full_session(&mut self, cid: &str, scan_now_utc: DateTime<Utc>) -> Option<ParsedSession> {
        let sdir = self
            .session_cache
            .iter()
            .find(|(_, c)| c.session_id == cid)
            .map(|(p, _)| p.clone())?;
        let usage_path = sdir.join("usage.json");
        let (usage_sig, ufh) = self.safe_fs.open_safe_regular_file(&usage_path)?;
        let summary_path = sdir.join("summary.json");
        let summary = self
            .safe_fs
            .open_safe_regular_file(&summary_path)
            .map(|(ssig, sfh)| parse_summary_file(sfh, ssig));
        let events_path = sdir.join("events.jsonl");
        let (events_sig, events) = match self.safe_fs.open_safe_regular_file(&events_path) {
            Some((esig, efh)) => (Some(esig), parse_events_file(efh)),
            None => (None, ParsedEvents::default()),
        };

        let dir_name = sdir.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let decoded_cwd = sdir
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .map(percent_decode_utf8)
            .unwrap_or_default();

        let fresh = parse_grok_session(
            ufh,
            usage_sig,
            summary.as_ref(),
            events,
            events_sig,
            dir_name,
            &decoded_cwd,
        );
        if fresh.turns.is_empty() {
            return None;
        }

        let link = self
            .subagent_meta_cache
            .values()
            .find(|l| l.child_id == fresh.session_id);
        let is_subagent = link.is_some();
        let parent_id = link
            .map(|l| l.parent_id.clone())
            .filter(|p| !p.is_empty() && p != &fresh.session_id);
        let title = if !fresh.title.is_empty() {
            fresh.title
        } else if let Some(desc) = link.map(|l| l.description.as_str()).filter(|s| !s.is_empty()) {
            desc.to_string()
        } else if is_subagent {
            "(子会话)".to_string()
        } else {
            fresh.session_id.clone()
        };
        let workspace = if !fresh.workspace.is_empty() {
            fresh.workspace
        } else if let Some(cw) = link.map(|l| l.child_cwd.as_str()).filter(|s| !s.is_empty()) {
            cw.to_string()
        } else {
            "(未知工作区)".to_string()
        };
        let last_file_mtime_utc = usage_sig.mtime_utc();
        let is_running_hint =
            compute_running_hint(fresh.last_step_running, last_file_mtime_utc, scan_now_utc);

        Some(ParsedSession {
            conversation_id: fresh.session_id,
            title,
            workspace,
            source: SourceKind::GrokBuild,
            is_subagent,
            parent_id,
            parent_title: String::new(),
            turns: fresh.turns,
            tool_pool: fresh.tool_pool,
            summary: None,
            last_file_mtime_utc,
            last_step_running: fresh.last_step_running,
            is_running_hint,
        })
    }

    fn adopt_priced_turns(
        &mut self,
        _cid: &str,
        old_turns: &Arc<[TurnRecord]>,
        priced_turns: &Arc<[TurnRecord]>,
    ) {
        for entry in self.session_cache.values_mut() {
            if Arc::ptr_eq(&entry.turns, old_turns) {
                entry.turns = Arc::clone(priced_turns);
                break;
            }
        }
    }
}

/// Decodes `%XX` UTF-8 percent-encoded directory names (e.g. `C%3A%5CUsers%5Calice`).
pub(crate) fn percent_decode_utf8(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
fn obj_u64(m: &Map<String, Value>, key: &str) -> u64 {
    m.get(key)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .unwrap_or(0)
}

#[inline]
fn obj_str<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    m.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_usage_model_entry(m: &Map<String, Value>) -> UsageModelEntry {
    UsageModelEntry {
        input_tokens: obj_u64(m, "inputTokens"),
        output_tokens: obj_u64(m, "outputTokens"),
        cached_read_tokens: obj_u64(m, "cachedReadTokens"),
        cache_creation_tokens: obj_u64(m, "cacheCreationTokens"),
        reasoning_tokens: obj_u64(m, "reasoningTokens"),
        model_calls: obj_u64(m, "modelCalls"),
    }
}

fn parse_model_usage_map(parent: &Map<String, Value>) -> BTreeMap<String, UsageModelEntry> {
    let mut out = BTreeMap::new();
    if let Some(mu) = parent.get("modelUsage").and_then(Value::as_object) {
        for (model, val) in mu {
            let trimmed = model.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(obj) = val.as_object() {
                out.insert(trimmed.to_string(), parse_usage_model_entry(obj));
            }
        }
    }
    out
}

fn parse_summary_file(mut fh: File, sig: FileSig) -> CachedSummary {
    let mut buf = Vec::with_capacity(sig.len.min(64 * 1024) as usize);
    let _ = fh.read_to_end(&mut buf);
    let Ok(val) = serde_json::from_slice::<Value>(&buf) else {
        return CachedSummary {
            sig,
            ..Default::default()
        };
    };
    let Some(root) = val.as_object() else {
        return CachedSummary {
            sig,
            ..Default::default()
        };
    };
    let (id, cwd) = match root.get("info").and_then(Value::as_object) {
        Some(info) => (
            obj_str(info, "id").unwrap_or("").to_string(),
            obj_str(info, "cwd").unwrap_or("").to_string(),
        ),
        None => (String::new(), String::new()),
    };
    let title = obj_str(root, "session_summary")
        .map(|s| clean_single_line(s, 140))
        .unwrap_or_default();
    let current_model = obj_str(root, "current_model_id").unwrap_or("").to_string();
    CachedSummary {
        sig,
        id,
        cwd,
        title,
        current_model,
    }
}

fn parse_subagent_meta(
    mut fh: File,
    sig: FileSig,
    parent_dir_name: &str,
    child_dir_name: &str,
) -> Option<CachedSubagentLink> {
    let mut buf = Vec::with_capacity(sig.len.min(32 * 1024) as usize);
    let _ = fh.read_to_end(&mut buf);
    let val = serde_json::from_slice::<Value>(&buf).ok()?;
    let root = val.as_object()?;
    let parent_id = obj_str(root, "parent_session_id")
        .unwrap_or(parent_dir_name)
        .to_string();
    let child_id = obj_str(root, "child_session_id")
        .or_else(|| obj_str(root, "subagent_id"))
        .unwrap_or(child_dir_name)
        .to_string();
    if parent_id.is_empty() || child_id.is_empty() || parent_id == child_id {
        return None;
    }
    let description = obj_str(root, "description")
        .map(|s| clean_single_line(s, 140))
        .unwrap_or_default();
    let child_cwd = obj_str(root, "child_cwd").unwrap_or("").to_string();
    Some(CachedSubagentLink {
        sig,
        parent_id,
        child_id,
        description,
        child_cwd,
    })
}

/// Fast byte-prefiltered reader for Grok `events.jsonl`.
/// Skips 90%+ high-frequency `phase_changed` lines without invoking serde.
fn parse_events_file(fh: File) -> ParsedEvents {
    let mut out = ParsedEvents::default();
    let mut reader = BufReader::with_capacity(32 * 1024, fh);
    let mut line = Vec::with_capacity(512);
    let mut cur_turn: Option<u64> = None;
    let mut in_open_turn = false;

    loop {
        line.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        if memmem::find(&line, b"\"turn_started\"").is_none()
            && memmem::find(&line, b"\"turn_ended\"").is_none()
            && memmem::find(&line, b"\"loop_started\"").is_none()
            && memmem::find(&line, b"\"tool_started\"").is_none()
        {
            continue;
        }
        let trimmed = trim_ascii_bytes(&line);
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(trimmed) else {
            out.skipped_lines += 1;
            continue;
        };
        match obj_str(&obj, "type") {
            Some("turn_started") => {
                let tnum = obj_u64(&obj, "turn_number");
                cur_turn = Some(tnum);
                in_open_turn = true;
                out.by_turn.entry(tnum).or_default();
            }
            Some("turn_ended") => {
                in_open_turn = false;
            }
            Some("loop_started") => {
                if let Some(tnum) = cur_turn {
                    let trace = out.by_turn.entry(tnum).or_default();
                    let ts = parse_timestamp_utc(obj.get("ts"));
                    trace.loop_timestamps.push(ts);
                    trace.loop_tools.push(Vec::new());
                }
            }
            Some("tool_started") => {
                if let (Some(tnum), Some(tname)) = (cur_turn, obj_str(&obj, "tool_name")) {
                    let trace = out.by_turn.entry(tnum).or_default();
                    if trace.loop_tools.is_empty() {
                        trace.loop_timestamps.push(parse_timestamp_utc(obj.get("ts")));
                        trace.loop_tools.push(Vec::new());
                    }
                    if let Some(last) = trace.loop_tools.last_mut() {
                        last.push(intern_str_id(tname));
                    }
                }
            }
            _ => {}
        }
    }

    out.last_step_running = in_open_turn;
    out
}

#[inline]
fn trim_ascii_bytes(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if first.is_ascii_whitespace() {
            b = &b[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = b.last() {
        if last.is_ascii_whitespace() {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

#[inline]
fn split_share(total: u64, n: usize, idx: usize) -> u64 {
    let q = total / (n as u64);
    let rem = (total % (n as u64)) as usize;
    q + u64::from(idx < rem)
}

fn parse_grok_session(
    mut ufh: File,
    usage_sig: FileSig,
    summary: Option<&CachedSummary>,
    events: ParsedEvents,
    events_sig: Option<FileSig>,
    dir_name: &str,
    decoded_cwd: &str,
) -> CachedGrokSession {
    let mut buf = Vec::with_capacity(usage_sig.len.min(512 * 1024) as usize);
    let _ = ufh.read_to_end(&mut buf);
    let root_val = serde_json::from_slice::<Value>(&buf).ok();
    let root_obj = root_val.as_ref().and_then(Value::as_object);

    let session_id = root_obj
        .and_then(|o| obj_str(o, "sessionId"))
        .or_else(|| summary.map(|s| s.id.as_str()).filter(|s| !s.is_empty()))
        .unwrap_or(dir_name)
        .to_string();

    let workspace = summary
        .map(|s| s.cwd.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(decoded_cwd)
        .to_string();

    let title = summary
        .map(|s| s.title.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();

    let session_obj = root_obj.and_then(|o| o.get("session")).and_then(Value::as_object);
    let fallback_model = summary
        .map(|s| s.current_model.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| session_obj.and_then(|s| obj_str(s, "primaryModelId")))
        .unwrap_or("unknown");

    let updated_ts = root_obj
        .and_then(|o| parse_timestamp_utc(o.get("updatedAt")))
        .or_else(|| usage_sig.mtime_utc());

    let mut turns: Vec<TurnRecord> = Vec::new();
    let mut tool_pool: Vec<StrId> = Vec::new();

    if let Some(root) = root_obj {
        let mut emitted_from_turns = false;
        if let Some(raw_turns) = root.get("turns").and_then(Value::as_array) {
            for (turn_pos, tv) in raw_turns.iter().enumerate() {
                let Some(ut) = tv.as_object() else {
                    continue;
                };
                let tn_raw = obj_u64(ut, "turnNumber");
                let turn_num = if tn_raw > 0 {
                    tn_raw
                } else {
                    (turn_pos as u64) + 1
                };
                let ended_ts = parse_timestamp_utc(ut.get("endedAt")).or(updated_ts);

                // `events.jsonl` uses 0-based `turn_number` while `usage.json` uses 1-based `turnNumber`.
                let trace = events
                    .by_turn
                    .get(&turn_num.saturating_sub(1))
                    .or_else(|| events.by_turn.get(&turn_num));

                let model_map = parse_model_usage_map(ut);
                let entries: Vec<(String, UsageModelEntry)> = if !model_map.is_empty() {
                    model_map.into_iter().collect()
                } else {
                    let model = obj_str(ut, "primaryModelId")
                        .unwrap_or(fallback_model)
                        .to_string();
                    vec![(model, parse_usage_model_entry(ut))]
                };

                for (entry_idx, (model_str, mu)) in entries.into_iter().enumerate() {
                    let new_input = mu
                        .input_tokens
                        .saturating_sub(mu.cached_read_tokens)
                        .saturating_sub(mu.cache_creation_tokens);
                    let total_any = new_input
                        .saturating_add(mu.cached_read_tokens)
                        .saturating_add(mu.cache_creation_tokens)
                        .saturating_add(mu.output_tokens);
                    if total_any == 0 {
                        continue;
                    }
                    emitted_from_turns = true;

                    let n_calls = (mu.model_calls as usize).clamp(1, MAX_CALL_SPLIT);
                    let model_id = intern_str_id(&model_str);
                    let attach_trace = entry_idx == 0;
                    let base_step =
                        (turn_num as i64).saturating_mul(1000) + (entry_idx as i64) * 100;

                    for idx in 0..n_calls {
                        let c_in = split_share(new_input, n_calls, idx);
                        let c_cr = split_share(mu.cached_read_tokens, n_calls, idx);
                        let c_cw = split_share(mu.cache_creation_tokens, n_calls, idx);
                        let c_out = split_share(mu.output_tokens, n_calls, idx);
                        let c_reas = split_share(mu.reasoning_tokens, n_calls, idx);
                        if c_in == 0 && c_cr == 0 && c_cw == 0 && c_out == 0 {
                            continue;
                        }

                        let ts = if attach_trace {
                            trace
                                .and_then(|tr| tr.loop_timestamps.get(idx).copied().flatten())
                                .or(ended_ts)
                        } else {
                            ended_ts
                        };

                        let (tool_start, tool_len) = if attach_trace {
                            if let Some(tr) = trace {
                                if idx + 1 < n_calls {
                                    if let Some(slot) = tr.loop_tools.get(idx) {
                                        push_tools_into_pool(&mut tool_pool, slot)
                                    } else {
                                        (0, 0)
                                    }
                                } else if idx < tr.loop_tools.len() {
                                    let mut combined: Vec<StrId> = Vec::new();
                                    for extra in &tr.loop_tools[idx..] {
                                        combined.extend_from_slice(extra);
                                    }
                                    push_tools_into_pool(&mut tool_pool, &combined)
                                } else {
                                    (0, 0)
                                }
                            } else {
                                (0, 0)
                            }
                        } else {
                            (0, 0)
                        };

                        turns.push(TurnRecord::new(
                            base_step + idx as i64,
                            ts,
                            model_id,
                            false,
                            c_in,
                            c_cr,
                            c_cw,
                            0,
                            c_out,
                            c_reas,
                            tool_start,
                            tool_len,
                            0,
                            None,
                            CostBreakdown::default(),
                        ));
                    }
                }
            }
        }

        // Fallback if a usage.json has session totals but an empty `turns` array.
        if !emitted_from_turns {
            if let Some(sess) = session_obj {
                let model_map = parse_model_usage_map(sess);
                let entries: Vec<(String, UsageModelEntry)> = if !model_map.is_empty() {
                    model_map.into_iter().collect()
                } else {
                    let model = obj_str(sess, "primaryModelId")
                        .unwrap_or(fallback_model)
                        .to_string();
                    vec![(model, parse_usage_model_entry(sess))]
                };
                for (entry_idx, (model_str, mu)) in entries.into_iter().enumerate() {
                    let new_input = mu
                        .input_tokens
                        .saturating_sub(mu.cached_read_tokens)
                        .saturating_sub(mu.cache_creation_tokens);
                    let total_any = new_input
                        .saturating_add(mu.cached_read_tokens)
                        .saturating_add(mu.cache_creation_tokens)
                        .saturating_add(mu.output_tokens);
                    if total_any == 0 {
                        continue;
                    }
                    let n_calls = (mu.model_calls as usize).clamp(1, MAX_CALL_SPLIT);
                    let model_id = intern_str_id(&model_str);
                    for idx in 0..n_calls {
                        let c_in = split_share(new_input, n_calls, idx);
                        let c_cr = split_share(mu.cached_read_tokens, n_calls, idx);
                        let c_cw = split_share(mu.cache_creation_tokens, n_calls, idx);
                        let c_out = split_share(mu.output_tokens, n_calls, idx);
                        let c_reas = split_share(mu.reasoning_tokens, n_calls, idx);
                        if c_in == 0 && c_cr == 0 && c_cw == 0 && c_out == 0 {
                            continue;
                        }
                        turns.push(TurnRecord::new(
                            1000 + (entry_idx as i64) * 100 + idx as i64,
                            updated_ts,
                            model_id,
                            false,
                            c_in,
                            c_cr,
                            c_cw,
                            0,
                            c_out,
                            c_reas,
                            0,
                            0,
                            0,
                            None,
                            CostBreakdown::default(),
                        ));
                    }
                }
            }
        }
    }

    CachedGrokSession {
        usage_sig,
        summary_sig: summary.map(|s| s.sig),
        events_sig,
        session_id,
        workspace,
        title,
        turns: Arc::from(turns),
        tool_pool: Arc::from(tool_pool),
        summary_data: None,
        last_step_running: events.last_step_running,
        skipped_lines: events.skipped_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::turn_tool_ids_from_pool;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let p = std::env::temp_dir().join(format!(
                "gauge_grok_test_{label}_{}_{ns}",
                std::process::id()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_percent_decode_windows_cwd() {
        assert_eq!(
            percent_decode_utf8("C%3A%5CUsers%5Calice%5Cpomo-memo-flash"),
            r"C:\Users\alice\pomo-memo-flash"
        );
        assert_eq!(
            percent_decode_utf8("C%3A%5C%E4%B8%AD%E6%96%87"),
            r"C:\中文"
        );
    }

    #[test]
    fn test_grok_build_usage_events_subagents_and_summary_only_parity() {
        let tmp = TempDir::new("full");
        let root = tmp.path();
        let cwd_dir = root
            .join("sessions")
            .join("C%3A%5CUsers%5Calice%5Cdemo-app");
        let parent_id = "01a18dab-fdcd-7c82-9f8d-ac7940327fda";
        let child_id = "01a18ddc-536d-7b60-b052-2999d8145702";
        let parent_dir = cwd_dir.join(parent_id);
        let child_dir = cwd_dir.join(child_id);
        let meta_dir = parent_dir.join("subagents").join(child_id);
        fs::create_dir_all(&meta_dir).unwrap();
        fs::create_dir_all(&child_dir).unwrap();

        // Plant SQLite + secrets + noisy streams that must NEVER break or be read.
        fs::write(
            root.join("sessions").join("session_search.sqlite"),
            b"SQLite format 3\0",
        )
        .unwrap();
        fs::write(root.join("worktrees.db"), b"SQLite format 3\0").unwrap();
        fs::write(root.join("auth.json"), b"{\"token\":\"secret\"}").unwrap();
        fs::write(parent_dir.join("updates.jsonl"), b"not json at all!!!").unwrap();

        fs::write(
            parent_dir.join("summary.json"),
            r#"{
              "info": { "id": "01a18dab-fdcd-7c82-9f8d-ac7940327fda", "cwd": "C:\\Users\\alice\\demo-app" },
              "session_summary": "Fix Grok build pipeline",
              "current_model_id": "grok-4.7-build-fast"
            }"#,
        )
        .unwrap();

        fs::write(
            parent_dir.join("usage.json"),
            r#"{
              "sessionId": "01a18dab-fdcd-7c82-9f8d-ac7940327fda",
              "updatedAt": "2026-10-30T17:30:15.531Z",
              "session": {
                "inputTokens": 78379,
                "outputTokens": 1743,
                "cachedReadTokens": 54656,
                "cacheCreationTokens": 0,
                "reasoningTokens": 1031,
                "totalTokens": 80122,
                "modelCalls": 3,
                "primaryModelId": "grok-4.7-build-fast"
              },
              "turns": [
                {
                  "turnNumber": 1,
                  "endedAt": "2026-10-30T17:30:15.531Z",
                  "inputTokens": 78379,
                  "outputTokens": 1743,
                  "cachedReadTokens": 54656,
                  "cacheCreationTokens": 0,
                  "reasoningTokens": 1031,
                  "totalTokens": 80122,
                  "modelCalls": 3,
                  "primaryModelId": "grok-4.7-build-fast",
                  "modelUsage": {
                    "grok-4.7-build-fast": {
                      "inputTokens": 78379,
                      "outputTokens": 1743,
                      "cachedReadTokens": 54656,
                      "cacheCreationTokens": 0,
                      "reasoningTokens": 1031,
                      "totalTokens": 80122,
                      "modelCalls": 3
                    }
                  }
                }
              ]
            }"#,
        )
        .unwrap();

        fs::write(
            parent_dir.join("events.jsonl"),
            concat!(
                r#"{"ts":"2026-10-30T17:29:49.527Z","type":"turn_started","turn_number":0}"#, "\n",
                r#"{"ts":"2026-10-30T17:29:49.579Z","type":"loop_started","loop_index":0}"#, "\n",
                r#"{"ts":"2026-10-30T17:29:50.000Z","type":"phase_changed","phase":"waiting_for_model"}"#, "\n",
                r#"{"ts":"2026-10-30T17:29:52.548Z","type":"tool_started","tool_name":"read_file"}"#, "\n",
                r#"{"ts":"2026-10-30T17:29:53.787Z","type":"loop_started","loop_index":1}"#, "\n",
                r#"{"ts":"2026-10-30T17:29:57.315Z","type":"tool_started","tool_name":"write"}"#, "\n",
                r#"{"ts":"2026-10-30T17:30:13.173Z","type":"loop_started","loop_index":2}"#, "\n",
                r#"{"ts":"2026-10-30T17:30:15.429Z","type":"turn_ended","outcome":"completed"}"#, "\n",
            ),
        )
        .unwrap();

        fs::write(
            meta_dir.join("meta.json"),
            r#"{
              "parent_session_id": "01a18dab-fdcd-7c82-9f8d-ac7940327fda",
              "child_session_id": "01a18ddc-536d-7b60-b052-2999d8145702",
              "description": "Audit cargo config"
            }"#,
        )
        .unwrap();
        fs::write(
            child_dir.join("usage.json"),
            r#"{
              "sessionId": "01a18ddc-536d-7b60-b052-2999d8145702",
              "updatedAt": "2026-10-30T17:30:10.000Z",
              "turns": [
                {
                  "turnNumber": 1,
                  "endedAt": "2026-10-30T17:30:10.000Z",
                  "inputTokens": 12000,
                  "outputTokens": 500,
                  "cachedReadTokens": 8000,
                  "cacheCreationTokens": 0,
                  "reasoningTokens": 200,
                  "modelCalls": 1,
                  "primaryModelId": "grok-4.7"
                }
              ]
            }"#,
        )
        .unwrap();

        let mut adapter = GrokBuildAdapter::new(root.to_path_buf());
        let res = adapter.scan(Utc::now());
        assert!(res.found_root);
        assert_eq!(res.sessions.len(), 2);

        let parent = res
            .sessions
            .iter()
            .find(|s| s.conversation_id == parent_id)
            .expect("parent session");
        assert_eq!(parent.source, SourceKind::GrokBuild);
        assert_eq!(parent.title, "Fix Grok build pipeline");
        assert_eq!(parent.workspace, r"C:\Users\alice\demo-app");
        assert!(!parent.is_subagent);
        assert_eq!(parent.turns.len(), 3);
        let sum_in: u64 = parent.turns.iter().map(|t| t.input_tokens()).sum();
        let sum_cr: u64 = parent.turns.iter().map(|t| t.cache_read_tokens()).sum();
        let sum_out: u64 = parent.turns.iter().map(|t| t.output_tokens()).sum();
        let sum_reas: u64 = parent.turns.iter().map(|t| t.reasoning_tokens()).sum();
        assert_eq!(sum_in, 78379 - 54656);
        assert_eq!(sum_cr, 54656);
        assert_eq!(sum_out, 1743);
        assert_eq!(sum_reas, 1031);
        assert!(parent
            .turns
            .iter()
            .all(|t| t.model_str() == "grok-4.7-build-fast"));

        let t0: Vec<&str> = turn_tool_ids_from_pool(&parent.tool_pool, &parent.turns[0])
            .iter()
            .map(|id| id.as_str())
            .collect();
        let t1: Vec<&str> = turn_tool_ids_from_pool(&parent.tool_pool, &parent.turns[1])
            .iter()
            .map(|id| id.as_str())
            .collect();
        assert_eq!(t0, vec!["read_file"]);
        assert_eq!(t1, vec!["write"]);

        let child = res
            .sessions
            .iter()
            .find(|s| s.conversation_id == child_id)
            .expect("child session");
        assert!(child.is_subagent);
        assert_eq!(child.parent_id.as_deref(), Some(parent_id));
        assert_eq!(child.title, "Audit cargo config");
        assert_eq!(child.workspace, r"C:\Users\alice\demo-app");
        assert_eq!(child.turns.len(), 1);
        assert_eq!(child.turns[0].input_tokens(), 4000);
        assert_eq!(child.turns[0].cache_read_tokens(), 8000);
        assert_eq!(child.turns[0].output_tokens(), 500);
        assert_eq!(child.turns[0].reasoning_tokens(), 200);

        match adapter.poll_changes(Utc::now()) {
            AdapterPoll::Unchanged { files_cached, .. } => assert_eq!(files_cached, 2),
            other => panic!(
                "expected Unchanged, got {:?}",
                std::mem::discriminant(&other)
            ),
        }

        adapter.set_summary_only(true);
        let sum_res = adapter.scan(Utc::now());
        let p_sum = sum_res
            .sessions
            .iter()
            .find(|s| s.conversation_id == parent_id)
            .unwrap();
        assert_eq!(p_sum.turns.len(), 1);
        let sd = p_sum.summary.as_ref().expect("summary data");
        assert_eq!(sd.turns_count, 3);
        let b_calls: u64 = sd.buckets.iter().map(|b| b.calls).sum();
        let b_in: u64 = sd.buckets.iter().map(|b| b.input_tokens).sum();
        let b_cr: u64 = sd.buckets.iter().map(|b| b.cache_read_tokens).sum();
        let b_out: u64 = sd.buckets.iter().map(|b| b.output_tokens).sum();
        assert_eq!(b_calls, 3);
        assert_eq!(b_in, 78379 - 54656);
        assert_eq!(b_cr, 54656);
        assert_eq!(b_out, 1743);

        let full = adapter.load_full_session(parent_id, Utc::now()).unwrap();
        assert_eq!(full.turns.len(), 3);
        assert!(full.summary.is_none());
    }
}
