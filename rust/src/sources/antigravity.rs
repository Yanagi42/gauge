//! Strictly read-only incremental adapter for Antigravity (`agy` CLI / 2.0 App / IDE).
//!
//! Only opens whitelisted plain-text files with read-only handles:
//!   - `<data_dir>/brain/<id>/.system_generated/logs/transcript.jsonl`
//!     (fallback to `transcript_full.jsonl` only if absent)
//!   - `<data_dir>/annotations/<id>.pbtxt`
//!   - `<data_dir>/cache/conversation_metadata.json`
//!
//! Never writes to disk, never touches SQLite databases (`conversations/*.db`), never reads credentials.

use chrono::{DateTime, Duration, Local, NaiveDate, NaiveTime, TimeZone, Utc};
use memchr::memmem;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};

use crate::pricing::{CostBreakdown, PricingCatalog};
use crate::quota::{
    atomic_write_file_with, try_with_state_file_lock_nonblocking, QuotaBurnContext, QuotaFamily,
    QuotaFamilyBurn, StatuslineSnapshot,
};
use crate::sources::{
    clean_single_line, compute_running_hint, decode_file_uri, hex_val, is_uuid_like,
    last_turn_archive_sig_from, non_symlink_dir, open_and_verify_file_under_canon_root,
    parse_rfc3339_utc, parse_rfc3339_utc_bytes, path_eq_platform, read_header_fingerprint,
    relative_components_under, retain_latest_turn_for_summary, skip_json_value_bytes,
    skip_json_ws_bytes, stat_dir_fast, stat_regular_file_fast, try_seek_for_tail, AdapterPoll,
    CharCount, FileSig, FlexTimestamp, HeaderFingerprint, InternedStrIdSeed, KeyStr, OptFlexBool,
    OptFlexI64, OptFlexString, OptFlexU64, ParsedSession, SafeFs, SessionSummaryData,
    SourceAdapter, SourceScanResult, SummaryAccumulator,
};
use crate::stats::{
    intern_str_id, is_compaction_model, LocalTzCache, SourceKind, StrId, TokenCounts, TurnRecord,
    COMPACTION_MODEL_LABEL,
};

const PARALLEL_MIN_FILES: usize = 2;
const PARALLEL_MIN_BYTES: u64 = 1_048_576;
/// 4 threads × 32 KB `BufReader` cuts Windows NT Heap LFH multi-affinity overhead by ~1.2 MB
/// while maintaining ~87 ms cold-scan latency (empirical Phase 4 benchmark).
const PARALLEL_MAX_THREADS: usize = 4;
const TODAY_PARALLEL_MAX_THREADS: usize = 4;
const PARALLEL_STAT_MIN_DIRS: usize = 48;
/// Only cache settled transcripts untouched for >= 90s (strictly older than `WORKER_LIVE_WINDOW_SECS = 60`)
/// so live TPS, cache-hit, and active-worker tracking are never served from cache.
const SETTLED_CACHE_MIN_AGE_SECS: u64 = 90;
/// Cold historical `brain/<cid>` directories (outside the mtime window or old empty dirs) are
/// skipped via an opaque PII-free hash set for up to 60s before re-probing, avoiding thousands
/// of redundant NTFS `stat` calls on every statusline tick. Explicit active sessions and newly
/// created directories always bypass this skip index immediately.
const STATUSLINE_COLD_INDEX_TTL_SECS: u64 = 60;
const STATUSLINE_CACHE_SCHEMA_VERSION: u64 = 2;
const STATUSLINE_CACHE_MAX_BYTES: u64 = 1024 * 1024;
const PROBE_BUDGET_CHECK_STRIDE: usize = 16;
const SCAN_LINE_BUDGET_CHECK_STRIDE: u32 = 256;

/// Pops the next queued work item while recovering gracefully if another worker thread panicked
/// while holding the lock (never cascades a panic on poisoned mutex).
#[inline]
fn pop_task_locked<T>(queue: &Mutex<Vec<T>>) -> Option<T> {
    queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pop()
}

/// Converts local midnight of `date` to `DateTime<Utc>` infallibly without `.unwrap()`.
#[inline]
fn local_midnight_utc(date: NaiveDate, prefer_latest: bool) -> DateTime<Utc> {
    let naive = date.and_time(NaiveTime::MIN);
    let mapped = Local.from_local_datetime(&naive);
    let local_dt = if prefer_latest {
        mapped.latest()
    } else {
        mapped.earliest()
    };
    local_dt
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

/// Computes a saturating exclusive end-of-day UTC instant for `target_date`.
/// On `NaiveDate::MAX` (`succ_opt() == None`), saturates at `DateTime::<Utc>::MAX_UTC`
/// instead of panicking on `start_utc + Duration::days(1)` in UTC+0 / UTC-X timezones.
#[inline]
fn saturating_day_end_utc<F>(
    target_date: NaiveDate,
    start_utc: DateTime<Utc>,
    midnight_fn: F,
) -> DateTime<Utc>
where
    F: FnOnce(NaiveDate, bool) -> DateTime<Utc>,
{
    match target_date.succ_opt() {
        Some(next_local_date) => midnight_fn(next_local_date, true),
        None => start_utc
            .checked_add_signed(Duration::days(1))
            .unwrap_or(DateTime::<Utc>::MAX_UTC),
    }
}

/// Computes the 60-second mtime lookback cutoff when `earliest_scan_utc <= now_utc`,
/// saturating at `DateTime::<Utc>::MIN_UTC` so `NaiveDate::MIN` never underflows on UTC+0 / UTC-X.
#[inline]
fn saturating_mtime_cutoff(
    earliest_scan_utc: DateTime<Utc>,
    now_utc: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if earliest_scan_utc <= now_utc {
        Some(
            earliest_scan_utc
                .checked_sub_signed(Duration::seconds(60))
                .unwrap_or(DateTime::<Utc>::MIN_UTC),
        )
    } else {
        None
    }
}
const TODAY_PARALLEL_MIN_BYTES: u64 = 256 * 1024;
const TRANSCRIPT_BUF_CAP: usize = 32 * 1024;
/// Only negatively cache empty `brain/<cid>` dirs whose mtime is at least 5 seconds old so
/// newly-created sessions populated within the same 15.6 ms NTFS clock quantum are never missed.
const EMPTY_DIR_CACHE_MIN_AGE_SECS: i64 = 5;

#[inline]
fn is_old_enough_for_empty_cache(dir_sig: FileSig, scan_now_utc: DateTime<Utc>) -> bool {
    dir_sig
        .mtime_utc()
        .is_some_and(|mt| (scan_now_utc - mt).num_seconds() >= EMPTY_DIR_CACHE_MIN_AGE_SECS)
}

/// Rare out-of-line tail state kept ONLY while trailing tool steps are still streaming in.
/// Boxing avoids embedding 72 B of empty `Vec`+`HashMap` inline in every `CachedTranscript` bucket.
#[derive(Debug, Clone, Default)]
struct TailGenState {
    pending_gen_indices: Vec<usize>,
    recent_generic_ts: HashMap<i64, DateTime<Utc>>,
}

#[derive(Debug, Clone)]
struct CachedTranscript {
    sig: FileSig,
    header: HeaderFingerprint,
    committed_offset: u64,
    turns: Arc<[TurnRecord]>,
    tool_pool: Arc<[StrId]>,
    /// Populated only in `summary_only` pill mode; when `Some`, `turns` retains at most the single
    /// latest turn (with empty tool span) for `latest_context()`. Wrapped in `Arc` so adapter,
    /// `adapter_caches`, and `last_full_summaries` share one allocation and `CachedTranscript`
    /// stays compact inline (~200 B vs 432 B).
    summary: Option<Arc<SessionSummaryData>>,
    /// Exact tool count of the single retained last turn in `summary_only` mode (for `gen_secs`
    /// resolution and lossless `LiveArchiveSig` parity without storing `Box<[Arc<str>]>`).
    last_turn_tool_count: usize,
    fallback_step: i64,
    seen_user_input: bool,
    first_user_preview: String,
    subagent_parent_id: Option<String>,
    subagent_preview: String,
    is_swarm_subagent: bool,
    subagent_meta_is_swarm_ping: bool,
    last_step_running: bool,
    committed_skipped_lines: usize,
    trailing_skipped_lines: usize,
    /// Out-of-line pending `gen_secs` tracking (always `None` for finished historical transcripts).
    tail_gen: Option<Box<TailGenState>>,
    max_seen_step: i64,
}

impl CachedTranscript {
    fn total_skipped_lines(&self) -> usize {
        self.committed_skipped_lines + self.trailing_skipped_lines
    }
}

#[derive(Debug, Clone)]
struct CachedMetaEntry {
    title: String,
    preview: String,
    workspace: String,
    is_internal: bool,
}

pub struct AntigravityAdapter {
    kind: SourceKind,
    safe_fs: SafeFs,
    transcript_cache: HashMap<PathBuf, CachedTranscript>,
    cid_transcript_path: HashMap<String, PathBuf>,
    /// Negative cache of `brain/<cid>` dirs that had NO `.system_generated` subdir, keyed by
    /// the `brain/<cid>` directory's `DirEntry` `FileSig` (0 syscalls on warm polls until mtime changes).
    empty_conv_dirs: HashMap<String, FileSig>,
    /// Flat `annotations/<cid>.pbtxt` cache populated via a single `fs::read_dir` pass using
    /// `DirEntry` metadata (0 extra per-file stats on Windows -> ~0.4 ms vs 8.2 ms!).
    ann_by_cid: HashMap<String, (PathBuf, FileSig, String)>,
    meta_sig: Option<FileSig>,
    meta_cache: HashMap<String, CachedMetaEntry>,
    summary_only: bool,
    has_scanned: bool,
    last_found_root: bool,
    last_skipped_empty: usize,
    last_skipped_lines: usize,
}

impl AntigravityAdapter {
    pub fn new(kind: SourceKind, root: PathBuf) -> Self {
        Self {
            kind,
            safe_fs: SafeFs::new(root),
            transcript_cache: HashMap::new(),
            cid_transcript_path: HashMap::new(),
            empty_conv_dirs: HashMap::new(),
            ann_by_cid: HashMap::new(),
            meta_sig: None,
            meta_cache: HashMap::new(),
            summary_only: false,
            has_scanned: false,
            last_found_root: false,
            last_skipped_empty: 0,
            last_skipped_lines: 0,
        }
    }

    /// Returns `true` if `conversation_metadata.json` changed.
    fn refresh_metadata_cache(&mut self, seen_paths: &mut HashSet<PathBuf>) -> bool {
        let path = self
            .safe_fs
            .root()
            .join("cache")
            .join("conversation_metadata.json");
        let Some((sig, freshly_canon)) = self.safe_fs.is_safe_regular_file_checked(&path) else {
            let had = self.meta_sig.is_some() || !self.meta_cache.is_empty();
            self.meta_sig = None;
            self.meta_cache.clear();
            return had;
        };
        seen_paths.insert(path.clone());
        if self.meta_sig == Some(sig) {
            return false;
        }
        if let Some(fh) = self.safe_fs.open_for_read(&path, freshly_canon) {
            self.meta_cache = parse_metadata_json_reader(fh);
            self.meta_cache.shrink_to_fit();
            self.meta_sig = Some(sig);
            return true;
        }
        false
    }

    /// Scans `annotations/` in a single `fs::read_dir` pass using `DirEntry` metadata on Windows
    /// (zero extra per-file syscalls for unchanged `.pbtxt` files) and only opens modified files.
    fn refresh_annotations_cache(
        &mut self,
        seen_paths: &mut HashSet<PathBuf>,
        seen_dirs: &mut HashSet<PathBuf>,
    ) -> bool {
        let ann_dir = self.safe_fs.root().join("annotations");
        if !self.safe_fs.is_safe_dir(&ann_dir) {
            let had = !self.ann_by_cid.is_empty();
            self.ann_by_cid.clear();
            return had;
        }
        seen_dirs.insert(ann_dir.clone());
        let Ok(entries) = fs::read_dir(&ann_dir) else {
            return false;
        };

        let mut changed = false;
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(name_str) = fname.to_str() else { continue };
            let Some(cid) = name_str.strip_suffix(".pbtxt") else {
                continue;
            };
            if cid.is_empty() {
                continue;
            }
            let path = entry.path();
            let Some((sig, freshly_canon)) =
                self.safe_fs.stat_verified_dir_entry_checked(&path, &entry)
            else {
                continue;
            };
            seen_paths.insert(path.clone());

            if let Some((_, cached_sig, _)) = self.ann_by_cid.get(cid) {
                if *cached_sig == sig {
                    continue;
                }
            }
            let mut title = String::new();
            if let Some(mut fh) = self.safe_fs.open_for_read(&path, freshly_canon) {
                let mut text = String::new();
                if fh.read_to_string(&mut text).is_ok() {
                    title = parse_pbtxt_title(&text);
                }
            }
            self.ann_by_cid.insert(cid.to_string(), (path, sig, title));
            changed = true;
        }

        let prev_len = self.ann_by_cid.len();
        self.ann_by_cid.retain(|_, (p, _, _)| seen_paths.contains(p));
        if self.ann_by_cid.len() != prev_len {
            changed = true;
        }
        changed
    }

    fn lookup_annotation_title(&mut self, cid: &str) -> String {
        if let Some((_, _, title)) = self.ann_by_cid.get(cid) {
            return title.clone();
        }
        let path = self
            .safe_fs
            .root()
            .join("annotations")
            .join(format!("{cid}.pbtxt"));
        let Some((sig, freshly_canon)) = self.safe_fs.is_safe_regular_file_checked(&path) else {
            return String::new();
        };
        let mut title = String::new();
        if let Some(mut fh) = self.safe_fs.open_for_read(&path, freshly_canon) {
            let mut text = String::new();
            if fh.read_to_string(&mut text).is_ok() {
                title = parse_pbtxt_title(&text);
            }
        }
        self.ann_by_cid.insert(cid.to_string(), (path, sig, title.clone()));
        title
    }

    fn build_parsed_session(
        &self,
        cid: String,
        cached: &CachedTranscript,
        scan_now_utc: DateTime<Utc>,
    ) -> ParsedSession {
        let ann_title = self
            .ann_by_cid
            .get(&cid)
            .map(|(_, _, t)| t.as_str())
            .unwrap_or("");
        let meta = self.meta_cache.get(&cid);
        let is_subagent = match meta {
            Some(m) if m.is_internal => true,
            Some(_) => false,
            None => cached.subagent_parent_id.is_some() || cached.is_swarm_subagent,
        };
        let parent_id = if is_subagent {
            cached
                .subagent_parent_id
                .as_deref()
                .filter(|p| *p != cid.as_str())
                .map(String::from)
        } else {
            None
        };
        let title = if !ann_title.is_empty() {
            ann_title.to_string()
        } else if let Some(m) = meta.filter(|m| !m.title.is_empty()) {
            m.title.clone()
        } else if let Some(m) = meta.filter(|m| !m.preview.is_empty()) {
            m.preview.clone()
        } else if !cached.first_user_preview.is_empty() {
            cached.first_user_preview.clone()
        } else if is_subagent && !cached.subagent_preview.is_empty() {
            cached.subagent_preview.clone()
        } else if is_subagent {
            "(子会话)".to_string()
        } else {
            "(未命名会话)".to_string()
        };
        let workspace = meta
            .filter(|m| !m.workspace.is_empty())
            .map(|m| m.workspace.clone())
            .unwrap_or_else(|| "(未知工作区)".to_string());

        let last_file_mtime_utc = cached.sig.mtime_utc();
        let is_running_hint =
            compute_running_hint(cached.last_step_running, last_file_mtime_utc, scan_now_utc);

        ParsedSession {
            conversation_id: cid,
            title,
            workspace,
            source: self.kind,
            is_subagent,
            parent_id,
            parent_title: String::new(),
            turns: Arc::clone(&cached.turns),
            tool_pool: Arc::clone(&cached.tool_pool),
            summary: cached.summary.clone(),
            last_file_mtime_utc,
            last_step_running: cached.last_step_running,
            is_running_hint,
        }
    }

    /// Warm-poll fast check of `annotations/` that avoids allocating a `seen_paths` `HashSet`
    /// when every `.pbtxt` entry matches its cached signature and count.
    fn refresh_annotations_cache_warm(&mut self) -> bool {
        let ann_dir = self.safe_fs.root().join("annotations");
        if !self.safe_fs.is_safe_dir(&ann_dir) {
            let had = !self.ann_by_cid.is_empty();
            self.ann_by_cid.clear();
            return had;
        }
        let Ok(entries) = fs::read_dir(&ann_dir) else {
            return false;
        };

        let mut matched_count = 0usize;
        let mut changed = false;
        let mut seen_cids: Option<HashSet<String>> = None;

        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(name_str) = fname.to_str() else { continue };
            let Some(cid) = name_str.strip_suffix(".pbtxt") else {
                continue;
            };
            if cid.is_empty() {
                continue;
            }
            let path = entry.path();
            let Some((sig, freshly_canon)) =
                self.safe_fs.stat_verified_dir_entry_checked(&path, &entry)
            else {
                continue;
            };
            if let Some(set) = seen_cids.as_mut() {
                set.insert(cid.to_string());
            }
            if let Some((_, cached_sig, _)) = self.ann_by_cid.get(cid) {
                if *cached_sig == sig {
                    matched_count += 1;
                    continue;
                }
            }
            let mut title = String::new();
            if let Some(mut fh) = self.safe_fs.open_for_read(&path, freshly_canon) {
                let mut text = String::new();
                if fh.read_to_string(&mut text).is_ok() {
                    title = parse_pbtxt_title(&text);
                }
            }
            self.ann_by_cid.insert(cid.to_string(), (path, sig, title));
            changed = true;
            if seen_cids.is_none() {
                // Only allocate full seen set on rare deletion/update reconciliation.
                let mut set = HashSet::with_capacity(self.ann_by_cid.len() + 4);
                set.insert(cid.to_string());
                seen_cids = Some(set);
            }
        }

        if !changed && matched_count == self.ann_by_cid.len() {
            return false;
        }
        // Reconcile any deleted annotation file cleanly via a second tiny read_dir pass only if needed.
        if matched_count < self.ann_by_cid.len() {
            if let Ok(rd2) = fs::read_dir(&ann_dir) {
                let mut present: HashSet<String> = HashSet::with_capacity(self.ann_by_cid.len());
                for e in rd2.flatten() {
                    let f = e.file_name();
                    if let Some(cid) = f.to_str().and_then(|s| s.strip_suffix(".pbtxt")) {
                        present.insert(cid.to_string());
                    }
                }
                let prev_len = self.ann_by_cid.len();
                self.ann_by_cid.retain(|k, _| present.contains(k));
                if self.ann_by_cid.len() != prev_len {
                    changed = true;
                }
            }
        }
        changed
    }

    fn scan_internal(&mut self, scan_now_utc: DateTime<Utc>, skip_if_unchanged: bool) -> AdapterPoll {
        self.safe_fs.refresh_root();
        let brain_dir = self.safe_fs.root().join("brain");
        if !self.safe_fs.is_safe_dir(&brain_dir) {
            let changed = !self.has_scanned
                || self.last_found_root
                || !self.transcript_cache.is_empty()
                || !self.ann_by_cid.is_empty()
                || !self.meta_cache.is_empty();
            self.transcript_cache.clear();
            self.cid_transcript_path.clear();
            self.empty_conv_dirs.clear();
            self.ann_by_cid.clear();
            self.meta_sig = None;
            self.meta_cache.clear();
            self.safe_fs.clear_verified();
            self.has_scanned = true;
            self.last_found_root = false;
            self.last_skipped_empty = 0;
            self.last_skipped_lines = 0;
            return if skip_if_unchanged && !changed {
                AdapterPoll::Unchanged {
                    found_root: false,
                    files_cached: 0,
                    skipped_empty: 0,
                    skipped_lines: 0,
                }
            } else {
                AdapterPoll::Changed(SourceScanResult::default())
            };
        }

        let canon_root = self.safe_fs.canon_root().map(Path::to_path_buf);

        // ---------- ULTRA-FAST WARM NO-OP POLL PATH ----------
        // Runs parallel `GetFileAttributesExW` across verified transcripts, uses 0-syscall
        // `empty_conv_dirs` mtime cache, and skips 320+ `PathBuf` clones into `seen_paths`
        // whenever nothing changed!
        if self.has_scanned && self.last_found_root && skip_if_unchanged {
            let meta_path = self
                .safe_fs
                .root()
                .join("cache")
                .join("conversation_metadata.json");
            let meta_unchanged = match self.safe_fs.is_safe_regular_file_checked(&meta_path) {
                Some((sig, _)) => self.meta_sig == Some(sig),
                None => self.meta_sig.is_none() && self.meta_cache.is_empty(),
            };
            if meta_unchanged {
                let ann_changed = self.refresh_annotations_cache_warm();
                if !ann_changed {
                    if let Ok(entries) = fs::read_dir(&brain_dir) {
                        let mut known: Vec<&PathBuf> =
                            Vec::with_capacity(self.cid_transcript_path.len());
                        let mut empty_hits = 0usize;
                        let mut any_unknown = false;

                        for entry in entries.flatten() {
                            let Ok(ft) = entry.file_type() else { continue };
                            if ft.is_symlink() || !ft.is_dir() {
                                continue;
                            }
                            let name = entry.file_name();
                            let Some(cid) = name.to_str() else { continue };
                            if let Some(cached_path) = self.cid_transcript_path.get(cid) {
                                if self.safe_fs.is_verified_file(cached_path) {
                                    known.push(cached_path);
                                    continue;
                                }
                            }
                            if let Some(cached_empty_sig) = self.empty_conv_dirs.get(cid) {
                                if let Some(cur_dir_sig) = dir_entry_sig(&entry) {
                                    if *cached_empty_sig == cur_dir_sig {
                                        empty_hits += 1;
                                        continue;
                                    }
                                }
                            }
                            any_unknown = true;
                            break;
                        }

                        if !any_unknown && known.len() == self.transcript_cache.len() {
                            let all_same = if known.len() >= PARALLEL_STAT_MIN_DIRS {
                                let n_threads = std::thread::available_parallelism()
                                    .map(|n| n.get())
                                    .unwrap_or(2)
                                    .clamp(2, PARALLEL_MAX_THREADS)
                                    .min(known.len());
                                let chunk_sz = (known.len() + n_threads - 1) / n_threads;
                                let tc = &self.transcript_cache;
                                std::thread::scope(|scope| {
                                    let handles: Vec<_> = known
                                        .chunks(chunk_sz)
                                        .map(|slice| {
                                            scope.spawn(move || {
                                                for &p in slice {
                                                    let Some(sig) = stat_regular_file_fast(p) else {
                                                        return false;
                                                    };
                                                    match tc.get(p) {
                                                        Some(entry) if entry.sig == sig => {}
                                                        _ => return false,
                                                    }
                                                }
                                                true
                                            })
                                        })
                                        .collect();
                                    let mut ok = true;
                                    for h in handles {
                                        if !h.join().unwrap_or(false) {
                                            ok = false;
                                        }
                                    }
                                    ok
                                })
                            } else {
                                known.iter().all(|&p| {
                                    stat_regular_file_fast(p).is_some_and(|sig| {
                                        self.transcript_cache
                                            .get(p)
                                            .is_some_and(|e| e.sig == sig)
                                    })
                                })
                            };

                            if all_same {
                                let _ = empty_hits;
                                return AdapterPoll::Unchanged {
                                    found_root: true,
                                    files_cached: known.len(),
                                    skipped_empty: self.last_skipped_empty,
                                    skipped_lines: self.last_skipped_lines,
                                };
                            }
                        }
                    }
                }
            }
        }

        // ---------- FULL COLD / INCREMENTAL RECONCILE PATH ----------
        let mut seen_paths: HashSet<PathBuf> =
            HashSet::with_capacity(self.transcript_cache.len() + self.ann_by_cid.len() + 8);
        let mut seen_dirs: HashSet<PathBuf> = HashSet::with_capacity(4);
        seen_dirs.insert(brain_dir.clone());

        let mut any_changed = !self.has_scanned || !self.last_found_root;

        let Ok(entries) = fs::read_dir(&brain_dir) else {
            if self.refresh_metadata_cache(&mut seen_paths) {
                any_changed = true;
            }
            if self.refresh_annotations_cache(&mut seen_paths, &mut seen_dirs) {
                any_changed = true;
            }
            let _ = any_changed;
            self.has_scanned = true;
            self.last_found_root = true;
            return AdapterPoll::Changed(SourceScanResult {
                found_root: true,
                ..Default::default()
            });
        };

        // Use `DirEntry::file_type()` + `DirEntry::metadata()` (0 extra syscalls on Windows)
        // to reject symlinks/non-directories and capture free directory mtimes for empty-dir caching.
        let mut conv_dirs: Vec<(String, PathBuf, Option<FileSig>)> =
            Vec::with_capacity(self.transcript_cache.len() + 8);
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(cid) = name.to_str() else { continue };
            let dir_sig = dir_entry_sig(&entry);
            conv_dirs.push((cid.to_string(), entry.path(), dir_sig));
        }
        conv_dirs.sort_unstable_by(|a, b| a.1.cmp(&b.1));

        let mut files_cached = 0usize;
        let mut files_reparsed = 0usize;
        let mut skipped_empty = 0usize;
        let mut skipped_lines = 0usize;
        let mut candidate_files: Vec<(String, PathBuf)> = Vec::with_capacity(conv_dirs.len());
        let mut seen_cids: HashSet<String> = HashSet::with_capacity(conv_dirs.len());

        // Stage 1 (Cold parallel): overlap `conversation_metadata.json`, `annotations/*.pbtxt`,
        // and parallel `stat_regular_file_fast` across all `brain/<cid>` directories!
        if let Some(canon_root_ref) = canon_root
            .as_deref()
            .filter(|_| !self.has_scanned && conv_dirs.len() >= PARALLEL_STAT_MIN_DIRS)
        {
            let meta_path = self
                .safe_fs
                .root()
                .join("cache")
                .join("conversation_metadata.json");
            let ann_dir = self.safe_fs.root().join("annotations");
            let ann_entries: Vec<(String, PathBuf)> = if self.safe_fs.is_safe_dir(&ann_dir) {
                seen_dirs.insert(ann_dir.clone());
                fs::read_dir(&ann_dir)
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|e| {
                        let f = e.file_name();
                        let cid = f.to_str()?.strip_suffix(".pbtxt")?;
                        if cid.is_empty() {
                            return None;
                        }
                        Some((cid.to_string(), e.path()))
                    })
                    .collect()
            } else {
                Vec::new()
            };

            enum ColdProbe {
                Found(String, PathBuf, FileSig),
                EmptyNoSysGen(String, Option<FileSig>),
                EmptyWithSysGen,
            }

            let n_threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .clamp(2, PARALLEL_MAX_THREADS);
            let chunk_sz = (conv_dirs.len() + n_threads - 1) / n_threads;

            let (meta_res, ann_res, probe_chunks) = std::thread::scope(|scope| {
                // Dedicated lightweight worker for metadata + annotations while stat workers run.
                let meta_ann_h = scope.spawn(move || {
                    let meta_out = open_and_verify_file_under_canon_root(&meta_path, canon_root_ref)
                        .map(|(sig, fh)| {
                            let mut map = parse_metadata_json_reader(fh);
                            map.shrink_to_fit();
                            (meta_path, sig, map)
                        });
                    let mut anns = Vec::with_capacity(ann_entries.len());
                    for (cid, p) in ann_entries {
                        if let Some((sig, mut fh)) =
                            open_and_verify_file_under_canon_root(&p, canon_root_ref)
                        {
                            let mut text = String::new();
                            let title = if fh.read_to_string(&mut text).is_ok() {
                                parse_pbtxt_title(&text)
                            } else {
                                String::new()
                            };
                            anns.push((cid, p, sig, title));
                        }
                    }
                    (meta_out, anns)
                });

                let probe_handles: Vec<_> = conv_dirs
                    .chunks(chunk_sz)
                    .map(|slice| {
                        scope.spawn(move || {
                            let mut out = Vec::with_capacity(slice.len());
                            for (cid, conv_dir, dir_sig) in slice {
                                let logs_dir = conv_dir.join(".system_generated").join("logs");
                                let primary = logs_dir.join("transcript.jsonl");
                                if let Some(sig) = stat_regular_file_fast(&primary) {
                                    out.push(ColdProbe::Found(cid.clone(), primary, sig));
                                } else if stat_dir_fast(&logs_dir).is_some() {
                                    let fallback = logs_dir.join("transcript_full.jsonl");
                                    if let Some(sig) = stat_regular_file_fast(&fallback) {
                                        out.push(ColdProbe::Found(cid.clone(), fallback, sig));
                                    } else {
                                        out.push(ColdProbe::EmptyWithSysGen);
                                    }
                                } else if stat_dir_fast(&conv_dir.join(".system_generated"))
                                    .is_none()
                                {
                                    out.push(ColdProbe::EmptyNoSysGen(cid.clone(), *dir_sig));
                                } else {
                                    out.push(ColdProbe::EmptyWithSysGen);
                                }
                            }
                            out
                        })
                    })
                    .collect();

                let (m_out, a_out) = meta_ann_h.join().unwrap_or((None, Vec::new()));
                let mut chunks = Vec::with_capacity(probe_handles.len());
                for h in probe_handles {
                    if let Ok(v) = h.join() {
                        chunks.push(v);
                    }
                }
                (m_out, a_out, chunks)
            });

            if let Some((mp, msig, mmap)) = meta_res {
                self.safe_fs.mark_verified_file(mp.clone());
                seen_paths.insert(mp);
                self.meta_sig = Some(msig);
                self.meta_cache = mmap;
            }
            for (cid, p, sig, title) in ann_res {
                self.safe_fs.mark_verified_file(p.clone());
                seen_paths.insert(p.clone());
                self.ann_by_cid.insert(cid, (p, sig, title));
            }

            let mut pending: Vec<(String, PathBuf, FileSig)> = Vec::with_capacity(conv_dirs.len());
            let mut pending_bytes: u64 = 0;
            for chunk in probe_chunks {
                for item in chunk {
                    match item {
                        ColdProbe::Found(cid, t_path, sig) => {
                            seen_cids.insert(cid.clone());
                            pending_bytes = pending_bytes.saturating_add(sig.len);
                            pending.push((cid, t_path, sig));
                        }
                        ColdProbe::EmptyNoSysGen(cid, dir_sig) => {
                            seen_cids.insert(cid.clone());
                            if let Some(ds) = dir_sig {
                                if is_old_enough_for_empty_cache(ds, scan_now_utc) {
                                    self.empty_conv_dirs.insert(cid, ds);
                                }
                            }
                            skipped_empty += 1;
                        }
                        ColdProbe::EmptyWithSysGen => {
                            skipped_empty += 1;
                        }
                    }
                }
            }

            // Stage 2 (Cold parallel): LPT-scheduled single-open verify + fast byte parse!
            pending.sort_unstable_by_key(|p| p.2.len);
            let n_parse = n_threads.min(pending.len().max(1));
            let queue = Mutex::new(pending);
            let summary_only = self.summary_only;
            let mut results: Vec<(String, PathBuf, Option<CachedTranscript>)> =
                Vec::with_capacity(conv_dirs.len());
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(n_parse);
                for _ in 0..n_parse {
                    handles.push(scope.spawn(|| {
                        let mut local = Vec::new();
                        while let Some((cid, t_path, _pre_sig)) = pop_task_locked(&queue) {
                            let parsed =
                                open_and_verify_file_under_canon_root(&t_path, canon_root_ref)
                                    .and_then(|(sig, fh)| {
                                        parse_or_tail_transcript(fh, sig, None, summary_only)
                                    });
                            local.push((cid, t_path, parsed));
                        }
                        local
                    }));
                }
                for h in handles {
                    if let Ok(local) = h.join() {
                        results.extend(local);
                    }
                }
            });

            for (cid, t_path, parsed) in results {
                if let Some(fresh) = parsed {
                    files_reparsed += 1;
                    any_changed = true;
                    self.safe_fs.mark_verified_file(t_path.clone());
                    seen_paths.insert(t_path.clone());
                    self.cid_transcript_path.insert(cid.clone(), t_path.clone());
                    self.transcript_cache.insert(t_path.clone(), fresh);
                    candidate_files.push((cid, t_path));
                }
            }
            candidate_files.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        } else {
            // Normal incremental / small-dataset path
            if self.refresh_metadata_cache(&mut seen_paths) {
                any_changed = true;
            }
            if self.refresh_annotations_cache(&mut seen_paths, &mut seen_dirs) {
                any_changed = true;
            }

            struct PendingTranscript {
                t_path: PathBuf,
                sig: FileSig,
                fh: File,
                prev: Option<CachedTranscript>,
                had_prev: bool,
            }
            let mut pending: Vec<PendingTranscript> = Vec::new();
            let mut pending_bytes: u64 = 0;

            for (cid, conv_dir, dir_sig) in conv_dirs {
                seen_cids.insert(cid.clone());
                // Fast 1-syscall path for already-verified cached transcript paths.
                let mut resolved: Option<(PathBuf, FileSig, bool)> = None;
                if let Some(cached_path) = self.cid_transcript_path.get(&cid).cloned() {
                    if let Some(sig) = self.safe_fs.stat_verified_file(&cached_path) {
                        resolved = Some((cached_path, sig, false));
                    } else {
                        self.cid_transcript_path.remove(&cid);
                    }
                }
                let (t_path, sig, freshly_canon) = if let Some(triple) = resolved {
                    triple
                } else {
                    // Check empty-dir negative cache before touching filesystem.
                    if let (Some(cached_ds), Some(cur_ds)) =
                        (self.empty_conv_dirs.get(&cid), dir_sig)
                    {
                        if *cached_ds == cur_ds {
                            skipped_empty += 1;
                            continue;
                        }
                    }
                    self.empty_conv_dirs.remove(&cid);
                    let logs_dir = conv_dir.join(".system_generated").join("logs");
                    let primary = logs_dir.join("transcript.jsonl");
                    // Probe `transcript.jsonl` directly BEFORE `stat_dir_fast(logs_dir)`!
                    let found = if let Some((s, fc)) =
                        self.safe_fs.is_safe_regular_file_checked(&primary)
                    {
                        Some((primary, s, fc))
                    } else if stat_dir_fast(&logs_dir).is_some() {
                        let fallback = logs_dir.join("transcript_full.jsonl");
                        self.safe_fs
                            .is_safe_regular_file_checked(&fallback)
                            .map(|(s, fc)| (fallback, s, fc))
                    } else {
                        if let Some(ds) = dir_sig {
                            if is_old_enough_for_empty_cache(ds, scan_now_utc)
                                && stat_dir_fast(&conv_dir.join(".system_generated")).is_none()
                            {
                                self.empty_conv_dirs.insert(cid.clone(), ds);
                            }
                        }
                        None
                    };
                    let Some((p, s, fc)) = found else {
                        skipped_empty += 1;
                        continue;
                    };
                    self.cid_transcript_path.insert(cid.clone(), p.clone());
                    (p, s, fc)
                };

                seen_paths.insert(t_path.clone());

                let need_reparse = match self.transcript_cache.get(&t_path) {
                    Some(entry) if entry.sig == sig => {
                        files_cached += 1;
                        false
                    }
                    _ => true,
                };

                if need_reparse {
                    let prev = self.transcript_cache.remove(&t_path);
                    let had_prev = prev.is_some();
                    if let Some(fh) = self.safe_fs.open_for_read(&t_path, freshly_canon) {
                        pending_bytes = pending_bytes.saturating_add(sig.len);
                        pending.push(PendingTranscript {
                            t_path: t_path.clone(),
                            sig,
                            fh,
                            prev,
                            had_prev,
                        });
                        candidate_files.push((cid, t_path));
                    } else if had_prev {
                        any_changed = true;
                    }
                } else {
                    candidate_files.push((cid, t_path));
                }
            }

            let summary_only = self.summary_only;
            if pending.len() >= PARALLEL_MIN_FILES && pending_bytes >= PARALLEL_MIN_BYTES {
                pending.sort_unstable_by_key(|p| p.sig.len);
                let n_threads = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(2)
                    .clamp(2, PARALLEL_MAX_THREADS)
                    .min(pending.len());
                let queue = Mutex::new(pending);
                let mut results: Vec<(PathBuf, Option<CachedTranscript>, bool)> = Vec::new();
                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(n_threads);
                    for _ in 0..n_threads {
                        handles.push(scope.spawn(|| {
                            let mut local = Vec::new();
                            while let Some(t) = pop_task_locked(&queue) {
                                let parsed =
                                    parse_or_tail_transcript(t.fh, t.sig, t.prev, summary_only);
                                local.push((t.t_path, parsed, t.had_prev));
                            }
                            local
                        }));
                    }
                    for h in handles {
                        if let Ok(local) = h.join() {
                            results.extend(local);
                        }
                    }
                });
                for (t_path, parsed, had_prev) in results {
                    if let Some(fresh) = parsed {
                        files_reparsed += 1;
                        any_changed = true;
                        self.transcript_cache.insert(t_path, fresh);
                    } else if had_prev {
                        any_changed = true;
                    }
                }
            } else {
                for t in pending {
                    if let Some(fresh) =
                        parse_or_tail_transcript(t.fh, t.sig, t.prev, summary_only)
                    {
                        files_reparsed += 1;
                        any_changed = true;
                        self.transcript_cache.insert(t.t_path, fresh);
                    } else if t.had_prev {
                        any_changed = true;
                    }
                }
            }
        }

        let mut active_files: Vec<(String, PathBuf)> = Vec::with_capacity(candidate_files.len());
        for (cid, t_path) in candidate_files {
            if let Some(entry) = self.transcript_cache.get(&t_path) {
                skipped_lines += entry.total_skipped_lines();
                if entry.turns.is_empty() {
                    skipped_empty += 1;
                    continue;
                }
                active_files.push((cid, t_path));
            }
        }

        let prev_cache_len = self.transcript_cache.len();
        self.transcript_cache.retain(|k, _| seen_paths.contains(k));
        self.cid_transcript_path.retain(|_, p| seen_paths.contains(p));
        self.empty_conv_dirs.retain(|k, _| seen_cids.contains(k));
        if self.transcript_cache.len() != prev_cache_len {
            any_changed = true;
        }
        self.safe_fs.retain_verified(&seen_paths);
        self.safe_fs.retain_verified_dirs(&seen_dirs);
        if !self.has_scanned {
            self.transcript_cache.shrink_to_fit();
            self.cid_transcript_path.shrink_to_fit();
            self.empty_conv_dirs.shrink_to_fit();
            self.ann_by_cid.shrink_to_fit();
            self.safe_fs.shrink_to_fit();
        }

        self.has_scanned = true;
        self.last_found_root = true;
        self.last_skipped_empty = skipped_empty;
        self.last_skipped_lines = skipped_lines;

        if skip_if_unchanged && !any_changed {
            return AdapterPoll::Unchanged {
                found_root: true,
                files_cached,
                skipped_empty,
                skipped_lines,
            };
        }

        let mut sessions = Vec::with_capacity(active_files.len());
        for (cid, t_path) in active_files {
            let Some(cached) = self.transcript_cache.get(&t_path) else {
                continue;
            };
            sessions.push(self.build_parsed_session(cid, cached, scan_now_utc));
        }

        AdapterPoll::Changed(SourceScanResult {
            sessions,
            skipped_empty,
            skipped_lines,
            files_cached,
            files_reparsed,
            found_root: true,
        })
    }

    fn poll_hinted_internal(
        &mut self,
        paths: &[PathBuf],
        scan_now_utc: DateTime<Utc>,
    ) -> Option<AdapterPoll> {
        if !self.has_scanned || !self.last_found_root || paths.is_empty() {
            return None;
        }
        self.safe_fs.refresh_root();

        let mut transcript_hints: Vec<(String, PathBuf)> = Vec::new();
        let mut ann_hints: Vec<(String, PathBuf)> = Vec::new();
        let mut meta_hinted = false;

        for p in paths {
            let comps = relative_components_under(self.safe_fs.root(), p)?;
            match comps.as_slice() {
                [b, cid, sg, logs, fname]
                    if b.eq_ignore_ascii_case("brain")
                        && sg.eq_ignore_ascii_case(".system_generated")
                        && logs.eq_ignore_ascii_case("logs")
                        && (fname.eq_ignore_ascii_case("transcript.jsonl")
                            || fname.eq_ignore_ascii_case("transcript_full.jsonl")) =>
                {
                    if !transcript_hints.iter().any(|(c, _)| c == cid) {
                        transcript_hints.push((cid.clone(), p.clone()));
                    }
                }
                [ann, fname] if ann.eq_ignore_ascii_case("annotations") => {
                    let Some(stem) = fname
                        .strip_suffix(".pbtxt")
                        .or_else(|| fname.strip_suffix(".PBTXT"))
                    else {
                        continue;
                    };
                    if stem.is_empty() {
                        continue;
                    }
                    if !ann_hints.iter().any(|(c, _)| c == stem) {
                        ann_hints.push((stem.to_string(), p.clone()));
                    }
                }
                [cache, fname]
                    if cache.eq_ignore_ascii_case("cache")
                        && fname.eq_ignore_ascii_case("conversation_metadata.json") =>
                {
                    meta_hinted = true;
                }
                // Any other file under the Antigravity root (e.g., `messages/*.json`,
                // `swarm/board.jsonl`, `*.metadata.json`, `cache/last_conversations.json`)
                // is never read by AntigravityAdapter: ignore it instead of triggering a full sweep.
                _ => continue,
            }
        }

        if meta_hinted {
            let meta_path = self
                .safe_fs
                .root()
                .join("cache")
                .join("conversation_metadata.json");
            let Some((sig, _)) = self.safe_fs.is_safe_regular_file_checked(&meta_path) else {
                return None;
            };
            if self.meta_sig != Some(sig) {
                // Metadata can update titles/workspaces across many sessions: run clean full sweep.
                return None;
            }
        }

        let mut affected_cids: HashSet<String> = HashSet::new();
        let mut files_reparsed = 0usize;

        for (cid, raw_ann_path) in ann_hints {
            let ann_path = self
                .ann_by_cid
                .get(&cid)
                .filter(|(p, _, _)| path_eq_platform(p, &raw_ann_path))
                .map(|(p, _, _)| p.clone())
                .unwrap_or(raw_ann_path);
            let Some((sig, freshly_canon)) = self.safe_fs.is_safe_regular_file_checked(&ann_path)
            else {
                // Deleted annotation: fall back cleanly to full sweep.
                return None;
            };
            if self
                .ann_by_cid
                .get(&cid)
                .is_some_and(|(_, prev_sig, _)| *prev_sig == sig)
            {
                continue;
            }
            let mut title = String::new();
            if let Some(mut fh) = self.safe_fs.open_for_read(&ann_path, freshly_canon) {
                let mut text = String::new();
                if fh.read_to_string(&mut text).is_ok() {
                    title = parse_pbtxt_title(&text);
                }
            }
            self.ann_by_cid
                .insert(cid.clone(), (ann_path, sig, title));
            if self.cid_transcript_path.contains_key(&cid) {
                affected_cids.insert(cid);
            }
        }

        for (cid, raw_t_path) in transcript_hints {
            let t_path = self
                .cid_transcript_path
                .get(&cid)
                .filter(|existing| path_eq_platform(existing, &raw_t_path))
                .cloned()
                .unwrap_or(raw_t_path);
            let (sig, freshly_canon) = if self.safe_fs.is_verified_file(&t_path) {
                let Some(s) = self.safe_fs.stat_verified_file(&t_path) else {
                    // Deleted or replaced with symlink: fall back cleanly to full sweep.
                    return None;
                };
                (s, false)
            } else {
                self.safe_fs.is_safe_regular_file_checked(&t_path)?
            };

            if self
                .transcript_cache
                .get(&t_path)
                .is_some_and(|c| c.sig == sig)
            {
                continue;
            }

            let fh = self.safe_fs.open_for_read(&t_path, freshly_canon)?;
            let prev = self.transcript_cache.remove(&t_path);
            let fresh = parse_or_tail_transcript(fh, sig, prev, self.summary_only)?;
            self.transcript_cache.insert(t_path.clone(), fresh);
            self.cid_transcript_path.insert(cid.clone(), t_path);
            files_reparsed += 1;
            affected_cids.insert(cid);
        }

        if affected_cids.is_empty() {
            return Some(AdapterPoll::Unchanged {
                found_root: true,
                files_cached: self.transcript_cache.len(),
                skipped_empty: self.last_skipped_empty,
                skipped_lines: self.last_skipped_lines,
            });
        }

        let mut skipped_lines = 0usize;
        for entry in self.transcript_cache.values() {
            skipped_lines += entry.total_skipped_lines();
        }
        self.last_skipped_lines = skipped_lines;

        let mut updated_sessions = Vec::with_capacity(affected_cids.len());
        let mut removed_cids = Vec::new();
        for cid in affected_cids {
            let Some(t_path) = self.cid_transcript_path.get(&cid) else {
                removed_cids.push(cid);
                continue;
            };
            let Some(cached) = self.transcript_cache.get(t_path) else {
                removed_cids.push(cid);
                continue;
            };
            if cached.turns.is_empty() {
                removed_cids.push(cid);
            } else {
                updated_sessions.push(self.build_parsed_session(cid, cached, scan_now_utc));
            }
        }

        Some(AdapterPoll::Delta {
            updated_sessions,
            removed_cids,
            files_cached: self.transcript_cache.len().saturating_sub(files_reparsed),
            files_reparsed,
            skipped_empty: self.last_skipped_empty,
            skipped_lines,
        })
    }
}

impl SourceAdapter for AntigravityAdapter {
    fn kind(&self) -> SourceKind {
        self.kind
    }

    fn root(&self) -> &Path {
        self.safe_fs.root()
    }

    fn watched_dirs(&self) -> Vec<PathBuf> {
        let root = self.safe_fs.root();
        let mut out = Vec::new();
        for sub in ["brain", "annotations", "cache"] {
            let p = root.join(sub);
            if non_symlink_dir(&p) {
                out.push(p);
            }
        }
        out
    }

    fn lookup_session_hint(&mut self, cid: &str) -> Option<(String, String)> {
        let p_ann = self.lookup_annotation_title(cid);
        let p_meta = self.meta_cache.get(cid);
        let ptitle = if !p_ann.is_empty() {
            p_ann
        } else if let Some(m) = p_meta.filter(|m| !m.title.is_empty()) {
            m.title.clone()
        } else if let Some(m) = p_meta.filter(|m| !m.preview.is_empty()) {
            m.preview.clone()
        } else {
            String::new()
        };
        let pws = p_meta
            .filter(|m| !m.workspace.is_empty())
            .map(|m| m.workspace.clone())
            .unwrap_or_default();
        if !ptitle.is_empty() || !pws.is_empty() {
            Some((ptitle, pws))
        } else {
            None
        }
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

    fn poll_hinted(&mut self, paths: &[PathBuf], scan_now_utc: DateTime<Utc>) -> Option<AdapterPoll> {
        self.poll_hinted_internal(paths, scan_now_utc)
    }

    fn set_summary_only(&mut self, enabled: bool) {
        if self.summary_only != enabled {
            self.summary_only = enabled;
            self.transcript_cache.clear();
            self.cid_transcript_path.clear();
            self.empty_conv_dirs.clear();
            self.has_scanned = false;
        }
    }

    fn load_full_session(&mut self, cid: &str, scan_now_utc: DateTime<Utc>) -> Option<ParsedSession> {
        let t_path = self.cid_transcript_path.get(cid)?.clone();
        let (sig, fh) = self.safe_fs.open_safe_regular_file(&t_path)?;
        let fresh = parse_or_tail_transcript(fh, sig, None, false)?;
        if fresh.turns.is_empty() {
            return None;
        }
        Some(self.build_parsed_session(cid.to_string(), &fresh, scan_now_utc))
    }

    fn release_turns_for_pricing(&mut self, cid: &str, turns: &Arc<[TurnRecord]>) -> bool {
        if let Some(t_path) = self.cid_transcript_path.get(cid) {
            if let Some(entry) = self.transcript_cache.get_mut(t_path) {
                if Arc::ptr_eq(&entry.turns, turns) {
                    entry.turns = Arc::from([]);
                    return true;
                }
            }
        }
        false
    }

    fn restore_priced_turns(&mut self, cid: &str, priced_turns: &Arc<[TurnRecord]>) {
        if let Some(t_path) = self.cid_transcript_path.get(cid) {
            if let Some(entry) = self.transcript_cache.get_mut(t_path) {
                entry.turns = Arc::clone(priced_turns);
            }
        }
    }

    fn adopt_priced_turns(
        &mut self,
        cid: &str,
        old_turns: &Arc<[TurnRecord]>,
        priced_turns: &Arc<[TurnRecord]>,
    ) {
        if let Some(t_path) = self.cid_transcript_path.get(cid) {
            if let Some(entry) = self.transcript_cache.get_mut(t_path) {
                if Arc::ptr_eq(&entry.turns, old_turns) {
                    entry.turns = Arc::clone(priced_turns);
                }
            }
        }
    }
}

#[inline]
fn dir_entry_sig(entry: &fs::DirEntry) -> Option<FileSig> {
    let meta = entry.metadata().ok()?;
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(FileSig {
        mtime_secs: mtime.as_secs(),
        mtime_nanos: mtime.subsec_nanos(),
        len: meta.len(),
    })
}

// ---------- Zero-DOM Streaming Transcript Line Parser + Fast Byte Scanner + Tailing ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyStepType {
    Other,
    UserInput,
    SystemMessage,
    Checkpoint,
}

impl AgyStepType {
    #[inline]
    fn from_bytes(b: &[u8]) -> Self {
        match b {
            b"USER_INPUT" => AgyStepType::UserInput,
            b"SYSTEM_MESSAGE" => AgyStepType::SystemMessage,
            b"CHECKPOINT" => AgyStepType::Checkpoint,
            _ => AgyStepType::Other,
        }
    }

    #[inline]
    fn from_str(s: &str) -> Self {
        Self::from_bytes(s.as_bytes())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolCaptureMode {
    None,
    CountOnly,
    Capture,
}

struct RawAgyLine {
    step_type: AgyStepType,
    step_index: Option<i64>,
    created_at: Option<DateTime<Utc>>,
    model: Option<StrId>,
    has_tokens: bool,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    output_tokens: u64,
    tool_start: u32,
    tool_len: u16,
    tool_count: usize,
    thinking_chars: u64,
    content: Option<String>,
}

struct AgyLineSeed<'a> {
    capture_content: bool,
    tool_mode: ToolCaptureMode,
    capture_thinking: bool,
    tool_pool: &'a mut Vec<StrId>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for AgyLineSeed<'a> {
    type Value = RawAgyLine;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            capture_content: bool,
            tool_mode: ToolCaptureMode,
            capture_thinking: bool,
            tool_pool: &'a mut Vec<StrId>,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = RawAgyLine;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("Antigravity transcript JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = RawAgyLine {
                    step_type: AgyStepType::Other,
                    step_index: None,
                    created_at: None,
                    model: None,
                    has_tokens: false,
                    input_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: None,
                    cache_creation_tokens: None,
                    cache_creation_input_tokens: None,
                    output_tokens: 0,
                    tool_start: 0,
                    tool_len: 0,
                    tool_count: 0,
                    thinking_chars: 0,
                    content: None,
                };
                while let Some(key) = map.next_key::<&str>()? {
                    match key {
                        "type" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                out.step_type = AgyStepType::from_str(&s);
                            }
                        }
                        "step_index" => {
                            if let OptFlexI64(Some(v)) = map.next_value()? {
                                out.step_index = Some(v);
                            }
                        }
                        "created_at" => {
                            let FlexTimestamp(ts) = map.next_value()?;
                            out.created_at = ts;
                        }
                        "model" => {
                            out.model = map.next_value_seed(InternedStrIdSeed)?;
                        }
                        "input_tokens" => {
                            if let OptFlexU64(Some(v)) = map.next_value()? {
                                out.has_tokens = true;
                                out.input_tokens = v;
                            }
                        }
                        "cache_read_tokens" => {
                            if let OptFlexU64(Some(v)) = map.next_value()? {
                                out.has_tokens = true;
                                out.cache_read_tokens = v;
                            }
                        }
                        "cache_write_tokens" => {
                            if let OptFlexU64(Some(v)) = map.next_value()? {
                                out.has_tokens = true;
                                out.cache_write_tokens = Some(v);
                            }
                        }
                        "cache_creation_tokens" => {
                            if let OptFlexU64(Some(v)) = map.next_value()? {
                                out.has_tokens = true;
                                out.cache_creation_tokens = Some(v);
                            }
                        }
                        "cache_creation_input_tokens" => {
                            if let OptFlexU64(Some(v)) = map.next_value()? {
                                out.has_tokens = true;
                                out.cache_creation_input_tokens = Some(v);
                            }
                        }
                        "output_tokens" => {
                            if let OptFlexU64(Some(v)) = map.next_value()? {
                                out.has_tokens = true;
                                out.output_tokens = v;
                            }
                        }
                        "tool_calls" if self.tool_mode != ToolCaptureMode::None => {
                            match self.tool_mode {
                                ToolCaptureMode::Capture => {
                                    let (ts, tl) = map.next_value_seed(AgyToolCallsSeed {
                                        tool_pool: self.tool_pool,
                                    })?;
                                    out.tool_start = ts;
                                    out.tool_len = tl;
                                    out.tool_count = tl as usize;
                                }
                                ToolCaptureMode::CountOnly => {
                                    out.tool_count = map.next_value_seed(AgyToolCallsCountSeed)?;
                                }
                                ToolCaptureMode::None => {
                                    let _: IgnoredAny = map.next_value()?;
                                }
                            }
                        }
                        "thinking" if self.capture_thinking => {
                            let CharCount(c) = map.next_value()?;
                            out.thinking_chars = c;
                        }
                        "content" if self.capture_content => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                out.content = Some(s);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(V {
            capture_content: self.capture_content,
            tool_mode: self.tool_mode,
            capture_thinking: self.capture_thinking,
            tool_pool: self.tool_pool,
        })
    }
}

/// Zero-allocation tool-call counter for `summary_only` serde fallback.
struct AgyToolCallsCountSeed;

impl<'de> de::DeserializeSeed<'de> for AgyToolCallsCountSeed {
    type Value = usize;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = usize;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("tool_calls array (count-only)")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut count = 0usize;
                while let Some(has_name) = seq.next_element_seed(AgyToolCallHasNameSeed)? {
                    if has_name {
                        count += 1;
                    }
                }
                Ok(count)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(0)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(0)
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct AgyToolCallHasNameSeed;

impl<'de> de::DeserializeSeed<'de> for AgyToolCallHasNameSeed {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = bool;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("tool_call object (has-name)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut has = false;
                while let Some(k) = map.next_key::<&str>()? {
                    if k == "name" {
                        if let OptFlexString(Some(s)) = map.next_value()? {
                            if !s.trim().is_empty() {
                                has = true;
                            }
                        }
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(has)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(false)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(false)
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct AgyToolCallsSeed<'a> {
    tool_pool: &'a mut Vec<StrId>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for AgyToolCallsSeed<'a> {
    type Value = (u32, u16);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            tool_pool: &'a mut Vec<StrId>,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = (u32, u16);
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("tool_calls array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let start = self.tool_pool.len();
                let mut count = 0usize;
                while let Some(opt_name) = seq.next_element_seed(AgyToolCallItemSeed)? {
                    if let Some(id) = opt_name {
                        if count < u16::MAX as usize && self.tool_pool.len() < u32::MAX as usize {
                            self.tool_pool.push(id);
                            count += 1;
                        }
                    }
                }
                if count == 0 {
                    Ok((0, 0))
                } else {
                    Ok((start as u32, count as u16))
                }
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok((0, 0))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok((0, 0))
            }
        }
        deserializer.deserialize_any(V {
            tool_pool: self.tool_pool,
        })
    }
}

struct AgyToolCallItemSeed;

impl<'de> de::DeserializeSeed<'de> for AgyToolCallItemSeed {
    type Value = Option<StrId>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<StrId>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("tool_call object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut name = None;
                while let Some(k) = map.next_key::<&str>()? {
                    if k == "name" {
                        name = map.next_value_seed(InternedStrIdSeed)?;
                    } else {
                        // Skip massive `args` payloads (35+ MB!) with zero heap allocations!
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(name)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn parse_or_tail_transcript(
    mut fh: File,
    sig: FileSig,
    prev: Option<CachedTranscript>,
    summary_only: bool,
) -> Option<CachedTranscript> {
    if summary_only {
        if let Some(prev_state) = prev {
            if prev_state.summary.is_some() {
                if let Some(fresh_hdr) = try_seek_for_tail(
                    &mut fh,
                    prev_state.sig,
                    sig,
                    prev_state.header,
                    prev_state.committed_offset,
                ) {
                    return tail_transcript_summary_from_offset(fh, sig, fresh_hdr, prev_state);
                }
            }
        }
        let header = read_header_fingerprint(&mut fh)?;
        let _ = fh.seek(SeekFrom::Start(0));
        return parse_transcript_summary_full(fh, sig, header);
    }

    if let Some(prev_state) = prev {
        if prev_state.summary.is_none() {
            if let Some(fresh_hdr) = try_seek_for_tail(
                &mut fh,
                prev_state.sig,
                sig,
                prev_state.header,
                prev_state.committed_offset,
            ) {
                return tail_transcript_from_offset(fh, sig, fresh_hdr, prev_state);
            }
        }
    }
    let header = read_header_fingerprint(&mut fh)?;
    let _ = fh.seek(SeekFrom::Start(0));
    parse_transcript_full(fh, sig, header)
}

#[inline]
fn trim_ascii_ws(b: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = b.len();
    while start < end && b[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &b[start..end]
}

/// Borrows up to 320 leading valid UTF-8 bytes of a JSONL line without scanning the full line.
#[inline]
fn header_str_prefix(trimmed_bytes: &[u8]) -> &str {
    let slice = &trimmed_bytes[..trimmed_bytes.len().min(320)];
    match std::str::from_utf8(slice) {
        Ok(s) => s,
        Err(e) => std::str::from_utf8(&slice[..e.valid_up_to()]).unwrap_or(""),
    }
}

#[inline]
fn bytes_to_str_lossy(b: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(b) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(b),
    }
}

/// Zero-copy line iterator over `BufRead`: slices complete lines directly out of `BufReader`'s
/// internal buffer (~99% of lines, zero memcpy!) and only uses `spill` when a line crosses a
/// buffer chunk boundary. Tracks exact byte `offset` and `has_newline`.
fn for_each_line_zero_copy<R: BufRead, F: FnMut(&[u8], bool, u64)>(
    reader: &mut R,
    start_offset: u64,
    mut f: F,
) {
    let _ = for_each_line_zero_copy_until(reader, start_offset, |line, has_nl, off| {
        f(line, has_nl, off);
        true
    });
}

/// Early-exit variant of [`for_each_line_zero_copy`]: returns `true` if EOF was reached, or
/// `false` if `f` returned `false` to abort early (e.g. cooperative scan deadline).
fn for_each_line_zero_copy_until<R: BufRead, F: FnMut(&[u8], bool, u64) -> bool>(
    reader: &mut R,
    start_offset: u64,
    mut f: F,
) -> bool {
    let mut offset = start_offset;
    let mut spill: Vec<u8> = Vec::new();
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) if !b.is_empty() => b,
            _ => {
                if !spill.is_empty() {
                    let cont = f(&spill, false, offset);
                    spill.clear();
                    return cont;
                }
                return true;
            }
        };
        if spill.is_empty() {
            let mut pos = 0usize;
            while let Some(rel_nl) = memchr::memchr(b'\n', &avail[pos..]) {
                let end = pos + rel_nl + 1;
                offset += (end - pos) as u64;
                if !f(&avail[pos..end], true, offset) {
                    reader.consume(end);
                    return false;
                }
                pos = end;
            }
            let consumed = avail.len();
            if pos < consumed {
                spill.extend_from_slice(&avail[pos..]);
                offset += (consumed - pos) as u64;
            }
            reader.consume(consumed);
        } else if let Some(nl) = memchr::memchr(b'\n', avail) {
            let take = nl + 1;
            spill.extend_from_slice(&avail[..take]);
            offset += take as u64;
            reader.consume(take);
            let cont = f(&spill, true, offset);
            spill.clear();
            if !cont {
                return false;
            }
        } else {
            let consumed = avail.len();
            spill.extend_from_slice(avail);
            offset += consumed as u64;
            reader.consume(consumed);
        }
    }
}

// ---------- Fast Byte-Level AGY Token-Line Parser (Exact Fallback to AgyLineSeed) ----------

#[inline]
fn skip_json_ws(b: &[u8], pos: &mut usize) {
    skip_json_ws_bytes(b, pos);
}

/// Parses an unescaped JSON string literal `"..."` directly as `&[u8]`.
/// Returns `None` if escaped (`\`), malformed, or containing raw control bytes `< 0x20`.
#[inline]
fn parse_simple_json_str<'a>(b: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    if b.get(*pos) != Some(&b'"') {
        return None;
    }
    let start = *pos + 1;
    let rel = memchr::memchr2(b'"', b'\\', &b[start..])?;
    if b[start + rel] == b'\\' {
        return None;
    }
    let slice = &b[start..start + rel];
    if slice.iter().any(|&c| c < 0x20) {
        return None;
    }
    *pos = start + rel + 1;
    Some(slice)
}

#[inline]
fn parse_json_u64_strict(b: &[u8], pos: &mut usize) -> Option<u64> {
    let start = *pos;
    if start >= b.len() || !b[start].is_ascii_digit() {
        return None;
    }
    if b[start] == b'0' && b.get(start + 1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let mut val = 0u64;
    let mut i = start;
    while i < b.len() && b[i].is_ascii_digit() {
        val = val.checked_mul(10)?.checked_add((b[i] - b'0') as u64)?;
        i += 1;
    }
    if b.get(i).is_some_and(|&c| matches!(c, b'.' | b'e' | b'E')) {
        return None;
    }
    *pos = i;
    Some(val)
}

#[inline]
fn parse_json_i64_strict(b: &[u8], pos: &mut usize) -> Option<i64> {
    let mut i = *pos;
    let neg = if b.get(i) == Some(&b'-') {
        i += 1;
        true
    } else {
        false
    };
    let u = parse_json_u64_strict(b, &mut i)?;
    let v = if neg {
        if u == (i64::MAX as u64) + 1 {
            i64::MIN
        } else {
            -(i64::try_from(u).ok()?)
        }
    } else {
        i64::try_from(u).ok()?
    };
    *pos = i;
    Some(v)
}

#[inline]
fn parse_hex4(b: &[u8], pos: usize) -> Option<u16> {
    if pos + 4 > b.len() {
        return None;
    }
    let h0 = hex_val(b[pos])? as u16;
    let h1 = hex_val(b[pos + 1])? as u16;
    let h2 = hex_val(b[pos + 2])? as u16;
    let h3 = hex_val(b[pos + 3])? as u16;
    Some((h0 << 12) | (h1 << 8) | (h2 << 4) | h3)
}

/// Counts exact decoded Unicode scalar values (`str::chars().count()`) of a JSON string literal
/// directly from raw bytes with ZERO heap allocation and ZERO unescaping scratch buffer.
fn scan_json_string_char_count(b: &[u8], pos: &mut usize) -> Option<u64> {
    if b.get(*pos) != Some(&b'"') {
        return None;
    }
    let mut i = *pos + 1;
    let mut chars = 0u64;
    loop {
        let rel = memchr::memchr2(b'"', b'\\', &b[i..])?;
        let seg = &b[i..i + rel];
        if !seg.is_empty() {
            if seg.iter().all(|&c| c >= 0x20 && c < 0x80) {
                chars += seg.len() as u64;
            } else {
                if seg.iter().any(|&c| c < 0x20) {
                    return None;
                }
                if std::str::from_utf8(seg).is_err() {
                    return None;
                }
                chars += seg.iter().filter(|&&c| (c & 0xC0) != 0x80).count() as u64;
            }
        }
        i += rel;
        if b[i] == b'"' {
            *pos = i + 1;
            return Some(chars);
        }
        // Escape sequence `\`
        i += 1;
        let esc = *b.get(i)?;
        match esc {
            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                chars += 1;
                i += 1;
            }
            b'u' => {
                let code = parse_hex4(b, i + 1)?;
                i += 5;
                if (0xD800..=0xDBFF).contains(&code) {
                    // Must be followed by low surrogate `\uDC00..\uDFFF`.
                    if b.get(i) != Some(&b'\\') || b.get(i + 1) != Some(&b'u') {
                        return None;
                    }
                    let low = parse_hex4(b, i + 2)?;
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return None;
                    }
                    i += 6;
                    chars += 1;
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    return None;
                } else {
                    chars += 1;
                }
            }
            _ => return None,
        }
    }
}

/// Skips any well-balanced JSON value (`object`, `array`, `string`, `number`, `bool`, `null`).
#[inline]
fn skip_json_value(b: &[u8], pos: &mut usize) -> Option<()> {
    skip_json_value_bytes(b, pos)
}

/// Zero-allocation byte-level counter for `"tool_calls"` in `summary_only` mode.
fn count_tool_calls_fast(b: &[u8], pos: &mut usize) -> Option<usize> {
    skip_json_ws(b, pos);
    if b.get(*pos) == Some(&b'n') && b[*pos..].starts_with(b"null") {
        *pos += 4;
        return Some(0);
    }
    if b.get(*pos) != Some(&b'[') {
        return None;
    }
    *pos += 1;
    let mut count = 0usize;
    skip_json_ws(b, pos);
    if b.get(*pos) == Some(&b']') {
        *pos += 1;
        return Some(0);
    }
    loop {
        skip_json_ws(b, pos);
        if b.get(*pos) == Some(&b'{') {
            *pos += 1;
            let mut has_name = false;
            skip_json_ws(b, pos);
            if b.get(*pos) == Some(&b'}') {
                *pos += 1;
            } else {
                loop {
                    skip_json_ws(b, pos);
                    let key = parse_simple_json_str(b, pos)?;
                    skip_json_ws(b, pos);
                    if b.get(*pos) != Some(&b':') {
                        return None;
                    }
                    *pos += 1;
                    skip_json_ws(b, pos);
                    if key == b"name" {
                        if b.get(*pos) == Some(&b'"') {
                            let val_bytes = parse_simple_json_str(b, pos)?;
                            let val_str = std::str::from_utf8(val_bytes).ok()?.trim();
                            if !val_str.is_empty() {
                                has_name = true;
                            }
                        } else {
                            skip_json_value(b, pos)?;
                        }
                    } else {
                        skip_json_value(b, pos)?;
                    }
                    skip_json_ws(b, pos);
                    match b.get(*pos)? {
                        b',' => *pos += 1,
                        b'}' => {
                            *pos += 1;
                            break;
                        }
                        _ => return None,
                    }
                }
            }
            if has_name {
                count += 1;
            }
        } else {
            return None;
        }
        skip_json_ws(b, pos);
        match b.get(*pos)? {
            b',' => *pos += 1,
            b']' => {
                *pos += 1;
                break;
            }
            _ => return None,
        }
    }
    Some(count)
}

fn parse_tool_calls_fast(
    b: &[u8],
    pos: &mut usize,
    tool_pool: &mut Vec<StrId>,
) -> Option<(u32, u16)> {
    skip_json_ws(b, pos);
    if b.get(*pos) == Some(&b'n') && b[*pos..].starts_with(b"null") {
        *pos += 4;
        return Some((0, 0));
    }
    if b.get(*pos) != Some(&b'[') {
        return None;
    }
    *pos += 1;
    let start = tool_pool.len();
    let mut count = 0usize;
    skip_json_ws(b, pos);
    if b.get(*pos) == Some(&b']') {
        *pos += 1;
        return Some((0, 0));
    }
    loop {
        skip_json_ws(b, pos);
        if b.get(*pos) == Some(&b'{') {
            *pos += 1;
            let mut item_name: Option<StrId> = None;
            skip_json_ws(b, pos);
            if b.get(*pos) == Some(&b'}') {
                *pos += 1;
            } else {
                loop {
                    skip_json_ws(b, pos);
                    let key = parse_simple_json_str(b, pos)?;
                    skip_json_ws(b, pos);
                    if b.get(*pos) != Some(&b':') {
                        return None;
                    }
                    *pos += 1;
                    skip_json_ws(b, pos);
                    if key == b"name" {
                        if b.get(*pos) == Some(&b'"') {
                            let val_bytes = parse_simple_json_str(b, pos)?;
                            let val_str = std::str::from_utf8(val_bytes).ok()?.trim();
                            if !val_str.is_empty() {
                                item_name = Some(intern_str_id(val_str));
                            }
                        } else {
                            skip_json_value(b, pos)?;
                        }
                    } else {
                        skip_json_value(b, pos)?;
                    }
                    skip_json_ws(b, pos);
                    match b.get(*pos)? {
                        b',' => *pos += 1,
                        b'}' => {
                            *pos += 1;
                            break;
                        }
                        _ => return None,
                    }
                }
            }
            if let Some(id) = item_name {
                if count < u16::MAX as usize && tool_pool.len() < u32::MAX as usize {
                    tool_pool.push(id);
                    count += 1;
                }
            }
        } else {
            return None;
        }
        skip_json_ws(b, pos);
        match b.get(*pos)? {
            b',' => *pos += 1,
            b']' => {
                *pos += 1;
                break;
            }
            _ => return None,
        }
    }
    if count == 0 {
        Some((0, 0))
    } else {
        Some((start as u32, count as u16))
    }
}

/// Fast byte-level parser for standard AGY `PLANNER_RESPONSE` / `CHECKPOINT` JSON lines.
/// Eliminates full-line UTF-8 validation, `serde_json` `IgnoredAny` over 41.8 MB `tool_calls[].args`,
/// and `thinking` string unescape scratch allocations. Returns `None` on any non-standard, escaped,
/// or malformed syntax so caller falls back cleanly to `AgyLineSeed` (rolling back `tool_pool`).
fn try_parse_agy_line_fast(
    b: &[u8],
    capture_content: bool,
    tool_mode: ToolCaptureMode,
    capture_thinking: bool,
    last_model: &mut Option<(&'static str, StrId)>,
    tool_pool: &mut Vec<StrId>,
) -> Option<RawAgyLine> {
    let pool_checkpoint = tool_pool.len();
    let res = try_parse_agy_line_fast_inner(
        b,
        capture_content,
        tool_mode,
        capture_thinking,
        last_model,
        tool_pool,
    );
    if res.is_none() {
        tool_pool.truncate(pool_checkpoint);
    }
    res
}

fn try_parse_agy_line_fast_inner(
    b: &[u8],
    capture_content: bool,
    tool_mode: ToolCaptureMode,
    capture_thinking: bool,
    last_model: &mut Option<(&'static str, StrId)>,
    tool_pool: &mut Vec<StrId>,
) -> Option<RawAgyLine> {
    if capture_content {
        return None;
    }
    let mut pos = 0usize;
    skip_json_ws(b, &mut pos);
    if b.get(pos) != Some(&b'{') {
        return None;
    }
    pos += 1;

    let mut out = RawAgyLine {
        step_type: AgyStepType::Other,
        step_index: None,
        created_at: None,
        model: None,
        has_tokens: false,
        input_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: None,
        cache_creation_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: 0,
        tool_start: 0,
        tool_len: 0,
        tool_count: 0,
        thinking_chars: 0,
        content: None,
    };

    skip_json_ws(b, &mut pos);
    if b.get(pos) == Some(&b'}') {
        pos += 1;
        skip_json_ws(b, &mut pos);
        return (pos == b.len()).then_some(out);
    }

    loop {
        skip_json_ws(b, &mut pos);
        let key = parse_simple_json_str(b, &mut pos)?;
        skip_json_ws(b, &mut pos);
        if b.get(pos) != Some(&b':') {
            return None;
        }
        pos += 1;
        skip_json_ws(b, &mut pos);

        match key {
            b"type" => {
                let v = parse_simple_json_str(b, &mut pos)?;
                let st = AgyStepType::from_bytes(v);
                if matches!(st, AgyStepType::UserInput | AgyStepType::SystemMessage) {
                    return None;
                }
                out.step_type = st;
            }
            b"step_index" => {
                out.step_index = Some(parse_json_i64_strict(b, &mut pos)?);
            }
            b"created_at" => {
                if b.get(pos) == Some(&b'"') {
                    let v = parse_simple_json_str(b, &mut pos)?;
                    out.created_at = parse_rfc3339_utc_bytes(v);
                } else {
                    return None;
                }
            }
            b"model" => {
                if b.get(pos) == Some(&b'"') {
                    let v = parse_simple_json_str(b, &mut pos)?;
                    let trimmed = trim_ascii_ws(v);
                    if !trimmed.is_empty() {
                        if let Some((prev_s, prev_id)) = *last_model {
                            if prev_s.as_bytes() == trimmed {
                                out.model = Some(prev_id);
                            } else {
                                let s = std::str::from_utf8(trimmed).ok()?;
                                let id = intern_str_id(s);
                                *last_model = Some((id.as_str(), id));
                                out.model = Some(id);
                            }
                        } else {
                            let s = std::str::from_utf8(trimmed).ok()?;
                            let id = intern_str_id(s);
                            *last_model = Some((id.as_str(), id));
                            out.model = Some(id);
                        }
                    }
                } else if b.get(pos) == Some(&b'n') && b[pos..].starts_with(b"null") {
                    pos += 4;
                    out.model = None;
                } else {
                    return None;
                }
            }
            b"input_tokens" => {
                out.input_tokens = parse_json_u64_strict(b, &mut pos)?;
                out.has_tokens = true;
            }
            b"cache_read_tokens" => {
                out.cache_read_tokens = parse_json_u64_strict(b, &mut pos)?;
                out.has_tokens = true;
            }
            b"cache_write_tokens" => {
                out.cache_write_tokens = Some(parse_json_u64_strict(b, &mut pos)?);
                out.has_tokens = true;
            }
            b"cache_creation_tokens" => {
                out.cache_creation_tokens = Some(parse_json_u64_strict(b, &mut pos)?);
                out.has_tokens = true;
            }
            b"cache_creation_input_tokens" => {
                out.cache_creation_input_tokens = Some(parse_json_u64_strict(b, &mut pos)?);
                out.has_tokens = true;
            }
            b"output_tokens" => {
                out.output_tokens = parse_json_u64_strict(b, &mut pos)?;
                out.has_tokens = true;
            }
            b"tool_calls" if tool_mode != ToolCaptureMode::None => match tool_mode {
                ToolCaptureMode::Capture => {
                    let (ts, tl) = parse_tool_calls_fast(b, &mut pos, tool_pool)?;
                    out.tool_start = ts;
                    out.tool_len = tl;
                    out.tool_count = tl as usize;
                }
                ToolCaptureMode::CountOnly => {
                    out.tool_count = count_tool_calls_fast(b, &mut pos)?;
                }
                ToolCaptureMode::None => {
                    skip_json_value(b, &mut pos)?;
                }
            },
            b"thinking" if capture_thinking => {
                if b.get(pos) == Some(&b'"') {
                    out.thinking_chars = scan_json_string_char_count(b, &mut pos)?;
                } else {
                    skip_json_value(b, &mut pos)?;
                    out.thinking_chars = 0;
                }
            }
            _ => {
                skip_json_value(b, &mut pos)?;
            }
        }

        skip_json_ws(b, &mut pos);
        match b.get(pos)? {
            b',' => pos += 1,
            b'}' => {
                pos += 1;
                break;
            }
            _ => return None,
        }
    }

    skip_json_ws(b, &mut pos);
    (pos == b.len()).then_some(out)
}

#[inline]
fn head_has_type_field(head: &[u8]) -> bool {
    memmem::find(head, b"\"type\"").is_some()
}

fn parse_transcript_full(
    fh: File,
    sig: FileSig,
    header: HeaderFingerprint,
) -> Option<CachedTranscript> {
    let mut reader = BufReader::with_capacity(TRANSCRIPT_BUF_CAP, fh);
    let mut turns: Vec<TurnRecord> = Vec::new();
    let mut tool_pool: Vec<StrId> = Vec::new();
    let mut last_step_index: Option<i64> = None;
    let mut need_sort = false;
    let mut fallback_step: i64 = -1;
    let mut seen_user_input = false;
    let mut first_user_preview = String::new();
    let mut subagent_parent_id: Option<String> = None;
    let mut subagent_preview = String::new();
    let mut is_swarm_subagent = false;
    let mut subagent_meta_is_swarm_ping = false;
    let mut last_step_running = false;
    let mut committed_skipped_lines = 0usize;
    let mut trailing_skipped_lines = 0usize;
    let mut generic_ts: HashMap<i64, DateTime<Utc>> = HashMap::with_capacity(64);
    let mut max_seen_step: i64 = -1;
    let mut committed_offset: u64 = 0;
    let mut last_model: Option<(&'static str, StrId)> = None;
    let tok_finder = memmem::Finder::new(b"_tokens");
    let ui_finder = memmem::Finder::new(b"USER_INPUT");
    let sys_finder = memmem::Finder::new(b"SYSTEM_MESSAGE");

    for_each_line_zero_copy(&mut reader, 0, |raw_line, has_newline, offset| {
        let trimmed_bytes = trim_ascii_ws(raw_line);
        if trimmed_bytes.is_empty() {
            if has_newline {
                committed_offset = offset;
            }
            return;
        }

        // Inspect ONLY the leading <=320-byte ASCII JSON header before any full-line scan!
        let head = header_str_prefix(trimmed_bytes);
        let is_generic = if let Some((step, ts)) = parse_generic_step_header(head) {
            generic_ts.insert(step, ts);
            if step > max_seen_step {
                max_seen_step = step;
            }
            true
        } else {
            false
        };
        if let Some(running) = parse_step_status_running(head) {
            last_step_running = running;
        }

        let is_closed_obj =
            trimmed_bytes.first() == Some(&b'{') && trimmed_bytes.last() == Some(&b'}');

        // Immediate fast-skip for complete `GENERIC` tool output lines (~58% of all bytes!):
        // zero `USER_INPUT` scan, zero `_tokens` scan, zero UTF-8 check, zero JSON parse!
        if is_generic && is_closed_obj {
            if has_newline {
                committed_offset = offset;
            }
            return;
        }

        let head_bytes = &trimmed_bytes[..trimmed_bytes.len().min(320)];
        let has_type_in_head = head_has_type_field(head_bytes);

        let need_preview = !seen_user_input
            && (ui_finder.find(head_bytes).is_some()
                || (!has_type_in_head && ui_finder.find(trimmed_bytes).is_some()));
        let want_subagent_meta = !seen_user_input
            && turns.is_empty()
            && ((subagent_parent_id.is_none() && subagent_preview.is_empty())
                || subagent_meta_is_swarm_ping);
        let need_subagent_meta = want_subagent_meta
            && (sys_finder.find(head_bytes).is_some()
                || (!has_type_in_head && sys_finder.find(trimmed_bytes).is_some()));

        let has_tokens_substr = !is_generic && tok_finder.find(trimmed_bytes).is_some();
        if is_closed_obj && !need_preview && !need_subagent_meta && !has_tokens_substr {
            if has_newline {
                committed_offset = offset;
            }
            return;
        }

        let capture_content = need_preview || need_subagent_meta;
        let tool_mode = if has_tokens_substr {
            ToolCaptureMode::Capture
        } else {
            ToolCaptureMode::None
        };
        let pool_checkpoint = tool_pool.len();
        let parsed = if let Some(fast) = try_parse_agy_line_fast(
            trimmed_bytes,
            capture_content,
            tool_mode,
            has_tokens_substr,
            &mut last_model,
            &mut tool_pool,
        ) {
            fast
        } else {
            let line_cow = bytes_to_str_lossy(trimmed_bytes);
            let seed = AgyLineSeed {
                capture_content,
                tool_mode,
                capture_thinking: has_tokens_substr,
                tool_pool: &mut tool_pool,
            };
            let mut de = serde_json::Deserializer::from_str(&line_cow);
            match de::DeserializeSeed::deserialize(seed, &mut de) {
                Ok(p) => p,
                Err(_) => {
                    tool_pool.truncate(pool_checkpoint);
                    if has_newline && offset < sig.len {
                        committed_skipped_lines += 1;
                        committed_offset = offset;
                    } else {
                        trailing_skipped_lines += 1;
                    }
                    return;
                }
            }
        };
        if has_newline {
            committed_offset = offset;
        }

        if let Some(s) = parsed.step_index {
            if s > max_seen_step {
                max_seen_step = s;
            }
        }
        if let Some((step_index, turn)) = apply_parsed_agy_line_record(
            parsed,
            &mut fallback_step,
            &mut seen_user_input,
            &mut first_user_preview,
            &mut subagent_parent_id,
            &mut subagent_preview,
            &mut is_swarm_subagent,
            &mut subagent_meta_is_swarm_ping,
            want_subagent_meta,
        ) {
            // Fast monotonic Vec push (99.9% of AGY transcripts) avoids BTreeMap node churn!
            if step_index >= 0 {
                if last_step_index.is_none_or(|ls| step_index > ls) {
                    turns.push(turn);
                    last_step_index = Some(step_index);
                } else if last_step_index == Some(step_index) {
                    if let Some(last) = turns.last_mut() {
                        *last = turn;
                    }
                } else if let Some(pos) = turns.iter().rposition(|t| t.step_index() == step_index) {
                    turns[pos] = turn;
                } else {
                    turns.push(turn);
                    need_sort = true;
                }
            } else {
                turns.push(turn);
                need_sort = true;
            }
        } else {
            tool_pool.truncate(pool_checkpoint);
        }
    });

    if need_sort {
        turns.sort_by_key(|t| {
            let si = t.step_index();
            (if si >= 0 { si } else { i64::MAX }, t.timestamp_ms())
        });
    }

    let mut pending_gen_indices = Vec::new();
    let mut min_pending_step = i64::MAX;
    for (idx, t) in turns.iter_mut().enumerate() {
        let g = estimate_gen_ds(t, &generic_ts);
        t.set_gen_ds(g);
        let si = t.step_index();
        if g.is_none()
            && !t.is_checkpoint()
            && t.has_tools()
            && si >= 0
            && max_seen_step <= si + t.tool_count() as i64 + 4
        {
            pending_gen_indices.push(idx);
            min_pending_step = min_pending_step.min(si);
        }
    }

    // Retain ONLY generic timestamps needed for unresolved tail turns (`None` for finished sessions!).
    let tail_gen = if pending_gen_indices.is_empty() {
        None
    } else {
        generic_ts.retain(|&s, _| s >= min_pending_step);
        generic_ts.shrink_to_fit();
        Some(Box::new(TailGenState {
            pending_gen_indices,
            recent_generic_ts: generic_ts,
        }))
    };

    if seen_user_input {
        subagent_parent_id = None;
        subagent_preview.clear();
        is_swarm_subagent = false;
    }

    let last_turn_tool_count = turns.last().map_or(0, TurnRecord::tool_count);
    Some(CachedTranscript {
        sig,
        header,
        committed_offset,
        turns: turns.into(),
        tool_pool: tool_pool.into(),
        summary: None,
        last_turn_tool_count,
        fallback_step,
        seen_user_input,
        first_user_preview,
        subagent_parent_id,
        subagent_preview,
        is_swarm_subagent,
        subagent_meta_is_swarm_ping,
        last_step_running,
        committed_skipped_lines,
        trailing_skipped_lines,
        tail_gen,
        max_seen_step,
    })
}

/// Zero-historical-turn streaming parser for `summary_only` pill mode:
/// - Never allocates `Vec<TurnRecord>`, `BTreeMap`, or tool pools for historical turns!
/// - Retains only the single latest `TurnRecord` (empty tool span) for `latest_context()` plus
///   compact `SessionSummaryData` (~200 B/session) with exact `LiveArchiveSig` parity.
/// - Falls back seamlessly on rare out-of-order transcripts, compressing immediately after parse.
fn parse_transcript_summary_full(
    mut fh: File,
    sig: FileSig,
    header: HeaderFingerprint,
) -> Option<CachedTranscript> {
    let mut acc = SummaryAccumulator::new();
    let mut tz_cache = LocalTzCache::new();
    let mut prev_turn: Option<(TurnRecord, usize)> = None;
    let mut last_generic_ts: Vec<(i64, DateTime<Utc>)> = Vec::new();
    let mut saw_out_of_order = false;
    let mut fallback_step: i64 = -1;
    let mut seen_user_input = false;
    let mut first_user_preview = String::new();
    let mut subagent_parent_id: Option<String> = None;
    let mut subagent_preview = String::new();
    let mut is_swarm_subagent = false;
    let mut subagent_meta_is_swarm_ping = false;
    let mut last_step_running = false;
    let mut committed_skipped_lines = 0usize;
    let mut trailing_skipped_lines = 0usize;
    let mut max_seen_step: i64 = -1;
    let mut committed_offset: u64 = 0;
    let mut last_model: Option<(&'static str, StrId)> = None;
    let mut unused_pool: Vec<StrId> = Vec::new();
    let tok_finder = memmem::Finder::new(b"_tokens");
    let ui_finder = memmem::Finder::new(b"USER_INPUT");
    let sys_finder = memmem::Finder::new(b"SYSTEM_MESSAGE");

    {
        let mut reader = BufReader::with_capacity(TRANSCRIPT_BUF_CAP, &mut fh);
        for_each_line_zero_copy(&mut reader, 0, |raw_line, has_newline, offset| {
            if saw_out_of_order {
                return;
            }
            let trimmed_bytes = trim_ascii_ws(raw_line);
            if trimmed_bytes.is_empty() {
                if has_newline {
                    committed_offset = offset;
                }
                return;
            }

            let head = header_str_prefix(trimmed_bytes);
            let is_generic = if let Some((step, ts)) = parse_generic_step_header(head) {
                if step > max_seen_step {
                    max_seen_step = step;
                }
                if let Some((ref pt, tc)) = prev_turn {
                    let pt_step = pt.step_index();
                    if tc > 0 && pt_step >= 0 && step > pt_step && step <= pt_step + tc as i64 {
                        if let Some(slot) = last_generic_ts.iter_mut().find(|(s, _)| *s == step) {
                            slot.1 = ts;
                        } else {
                            last_generic_ts.push((step, ts));
                        }
                    }
                }
                true
            } else {
                false
            };
            if let Some(running) = parse_step_status_running(head) {
                last_step_running = running;
            }

            let is_closed_obj =
                trimmed_bytes.first() == Some(&b'{') && trimmed_bytes.last() == Some(&b'}');
            if is_generic && is_closed_obj {
                if has_newline {
                    committed_offset = offset;
                }
                return;
            }

            let head_bytes = &trimmed_bytes[..trimmed_bytes.len().min(320)];
            let has_type_in_head = head_has_type_field(head_bytes);

            let need_preview = !seen_user_input
                && (ui_finder.find(head_bytes).is_some()
                    || (!has_type_in_head && ui_finder.find(trimmed_bytes).is_some()));
            let want_subagent_meta = !seen_user_input
                && prev_turn.is_none()
                && ((subagent_parent_id.is_none() && subagent_preview.is_empty())
                    || subagent_meta_is_swarm_ping);
            let need_subagent_meta = want_subagent_meta
                && (sys_finder.find(head_bytes).is_some()
                    || (!has_type_in_head && sys_finder.find(trimmed_bytes).is_some()));

            let has_tokens_substr = !is_generic && tok_finder.find(trimmed_bytes).is_some();
            if is_closed_obj && !need_preview && !need_subagent_meta && !has_tokens_substr {
                if has_newline {
                    committed_offset = offset;
                }
                return;
            }

            let capture_content = need_preview || need_subagent_meta;
            let tool_mode = if has_tokens_substr {
                ToolCaptureMode::CountOnly
            } else {
                ToolCaptureMode::None
            };
            let parsed = if let Some(fast) = try_parse_agy_line_fast(
                trimmed_bytes,
                capture_content,
                tool_mode,
                has_tokens_substr,
                &mut last_model,
                &mut unused_pool,
            ) {
                fast
            } else {
                let line_cow = bytes_to_str_lossy(trimmed_bytes);
                let seed = AgyLineSeed {
                    capture_content,
                    tool_mode,
                    capture_thinking: has_tokens_substr,
                    tool_pool: &mut unused_pool,
                };
                let mut de = serde_json::Deserializer::from_str(&line_cow);
                match de::DeserializeSeed::deserialize(seed, &mut de) {
                    Ok(p) => p,
                    Err(_) => {
                        if has_newline && offset < sig.len {
                            committed_skipped_lines += 1;
                            committed_offset = offset;
                        } else {
                            trailing_skipped_lines += 1;
                        }
                        return;
                    }
                }
            };
            if has_newline {
                committed_offset = offset;
            }
            if let Some(s) = parsed.step_index {
                if s > max_seen_step {
                    max_seen_step = s;
                }
            }
            let tool_count = parsed.tool_count;
            if let Some((step_index, turn)) = apply_parsed_agy_line_record(
                parsed,
                &mut fallback_step,
                &mut seen_user_input,
                &mut first_user_preview,
                &mut subagent_parent_id,
                &mut subagent_preview,
                &mut is_swarm_subagent,
                &mut subagent_meta_is_swarm_ping,
                want_subagent_meta,
            ) {
                if step_index < 0 {
                    saw_out_of_order = true;
                    return;
                }
                match &mut prev_turn {
                    None => {
                        prev_turn = Some((turn, tool_count));
                        last_generic_ts.clear();
                    }
                    Some((pt, ptc)) if step_index == pt.step_index() => {
                        *pt = turn;
                        *ptc = tool_count;
                        last_generic_ts.clear();
                    }
                    Some((pt, ptc)) if step_index > pt.step_index() => {
                        // Also check timestamp monotonicity for exact active_duration_secs parity.
                        if let (Some(prev_ts), Some(cur_ts)) = (pt.timestamp_ms(), turn.timestamp_ms()) {
                            if cur_ts < prev_ts {
                                saw_out_of_order = true;
                                return;
                            }
                        }
                        acc.push_turn(pt, &mut tz_cache);
                        *pt = turn;
                        *ptc = tool_count;
                        last_generic_ts.clear();
                    }
                    Some(_) => {
                        saw_out_of_order = true;
                    }
                }
            }
        });
    }

    if saw_out_of_order {
        let _ = fh.seek(SeekFrom::Start(0));
        let mut full = parse_transcript_full(fh, sig, header)?;
        let summary = Arc::new(SessionSummaryData::from_turns(&full.turns, &mut tz_cache));
        let last_tc = full.turns.last().map_or(0, TurnRecord::tool_count);
        let slim_turns = retain_latest_turn_for_summary(&full.turns);
        let keep_pending = slim_turns.last().is_some_and(|last| {
            let si = last.step_index();
            last.gen_secs().is_none()
                && !last.is_checkpoint()
                && last_tc > 0
                && si >= 0
                && full.max_seen_step <= si + last_tc as i64 + 4
        });
        full.tail_gen = if keep_pending {
            let mut tg = full.tail_gen.unwrap_or_default();
            tg.pending_gen_indices.clear();
            tg.pending_gen_indices.push(0);
            Some(tg)
        } else {
            None
        };
        full.turns = slim_turns;
        full.tool_pool = Arc::from([]);
        full.summary = Some(summary);
        full.last_turn_tool_count = last_tc;
        return Some(full);
    }

    if seen_user_input {
        subagent_parent_id = None;
        subagent_preview.clear();
        is_swarm_subagent = false;
    }

    let mut tail_gen: Option<Box<TailGenState>> = None;
    let (turns, summary, last_turn_tool_count): (
        Arc<[TurnRecord]>,
        Arc<SessionSummaryData>,
        usize,
    ) = if let Some((mut last_turn, last_tc)) = prev_turn {
        let g = estimate_gen_ds_from_slice(&last_turn, last_tc, &last_generic_ts);
        last_turn.set_gen_ds(g);
        let si = last_turn.step_index();
        if g.is_none()
            && !last_turn.is_checkpoint()
            && last_tc > 0
            && si >= 0
            && max_seen_step <= si + last_tc as i64 + 4
        {
            let mut recent_generic_ts = HashMap::with_capacity(last_generic_ts.len());
            for &(s, ts) in &last_generic_ts {
                recent_generic_ts.insert(s, ts);
            }
            tail_gen = Some(Box::new(TailGenState {
                pending_gen_indices: vec![0],
                recent_generic_ts,
            }));
        }
        acc.push_turn(&last_turn, &mut tz_cache);
        let last_sig = Some(last_turn_archive_sig_from(&last_turn, last_tc));
        (
            Arc::from([last_turn]),
            Arc::new(acc.finish(last_sig)),
            last_tc,
        )
    } else {
        (Arc::from([]), Arc::new(acc.finish(None)), 0)
    };

    Some(CachedTranscript {
        sig,
        header,
        committed_offset,
        turns,
        tool_pool: Arc::from([]),
        summary: Some(summary),
        last_turn_tool_count,
        fallback_step,
        seen_user_input,
        first_user_preview,
        subagent_parent_id,
        subagent_preview,
        is_swarm_subagent,
        subagent_meta_is_swarm_ping,
        last_step_running,
        committed_skipped_lines,
        trailing_skipped_lines,
        tail_gen,
        max_seen_step,
    })
}

/// Incremental append-only tailer for `summary_only` mode: updates `SessionSummaryData` in O(1)
/// for monotonic appends or trailing `GENERIC` gen_secs resolution, falling back cleanly to
/// `parse_transcript_summary_full` only on rare earlier-step overwrites or out-of-order steps.
fn tail_transcript_summary_from_offset(
    mut fh: File,
    sig: FileSig,
    header: HeaderFingerprint,
    mut state: CachedTranscript,
) -> Option<CachedTranscript> {
    let start_offset = state.committed_offset;
    let mut committed_offset = start_offset;
    let mut trailing_skipped_lines = 0usize;
    let mut new_turns: Vec<(i64, TurnRecord, usize)> = Vec::new();
    let mut new_generic_ts: HashMap<i64, DateTime<Utc>> = state
        .tail_gen
        .as_mut()
        .map(|tg| std::mem::take(&mut tg.recent_generic_ts))
        .unwrap_or_default();
    let mut pending_gen_indices: Vec<usize> = state
        .tail_gen
        .as_mut()
        .map(|tg| std::mem::take(&mut tg.pending_gen_indices))
        .unwrap_or_default();
    let mut any_new_generic = false;
    let mut need_full_reparse = false;
    let mut last_model: Option<(&'static str, StrId)> = state
        .turns
        .last()
        .map(|t| (t.model_str(), t.model_id()));
    let mut unused_pool: Vec<StrId> = Vec::new();
    let prev_last_step = state.turns.last().map(TurnRecord::step_index);
    let prev_last_ts = state.turns.last().and_then(TurnRecord::timestamp_ms);
    let tok_finder = memmem::Finder::new(b"_tokens");
    let ui_finder = memmem::Finder::new(b"USER_INPUT");
    let sys_finder = memmem::Finder::new(b"SYSTEM_MESSAGE");

    {
        let mut reader = BufReader::with_capacity(TRANSCRIPT_BUF_CAP, &mut fh);
        for_each_line_zero_copy(&mut reader, start_offset, |raw_line, has_newline, offset| {
            if need_full_reparse {
                return;
            }
            let trimmed_bytes = trim_ascii_ws(raw_line);
            if trimmed_bytes.is_empty() {
                if has_newline {
                    committed_offset = offset;
                }
                return;
            }

            let head = header_str_prefix(trimmed_bytes);
            let is_generic = if let Some((step, ts)) = parse_generic_step_header(head) {
                new_generic_ts.insert(step, ts);
                if step > state.max_seen_step {
                    state.max_seen_step = step;
                }
                any_new_generic = true;
                true
            } else {
                false
            };
            if let Some(running) = parse_step_status_running(head) {
                state.last_step_running = running;
            }

            let is_closed_obj =
                trimmed_bytes.first() == Some(&b'{') && trimmed_bytes.last() == Some(&b'}');
            if is_generic && is_closed_obj {
                if has_newline {
                    committed_offset = offset;
                }
                return;
            }

            let head_bytes = &trimmed_bytes[..trimmed_bytes.len().min(320)];
            let has_type_in_head = head_has_type_field(head_bytes);
            let need_preview = !state.seen_user_input
                && (ui_finder.find(head_bytes).is_some()
                    || (!has_type_in_head && ui_finder.find(trimmed_bytes).is_some()));
            let want_subagent_meta = !state.seen_user_input
                && state.turns.is_empty()
                && new_turns.is_empty()
                && ((state.subagent_parent_id.is_none() && state.subagent_preview.is_empty())
                    || state.subagent_meta_is_swarm_ping);
            let need_subagent_meta = want_subagent_meta
                && (sys_finder.find(head_bytes).is_some()
                    || (!has_type_in_head && sys_finder.find(trimmed_bytes).is_some()));

            let has_tokens_substr = !is_generic && tok_finder.find(trimmed_bytes).is_some();
            if is_closed_obj && !need_preview && !need_subagent_meta && !has_tokens_substr {
                if has_newline {
                    committed_offset = offset;
                }
                return;
            }

            let capture_content = need_preview || need_subagent_meta;
            let tool_mode = if has_tokens_substr {
                ToolCaptureMode::CountOnly
            } else {
                ToolCaptureMode::None
            };
            let parsed = if let Some(fast) = try_parse_agy_line_fast(
                trimmed_bytes,
                capture_content,
                tool_mode,
                has_tokens_substr,
                &mut last_model,
                &mut unused_pool,
            ) {
                fast
            } else {
                let line_cow = bytes_to_str_lossy(trimmed_bytes);
                let seed = AgyLineSeed {
                    capture_content,
                    tool_mode,
                    capture_thinking: has_tokens_substr,
                    tool_pool: &mut unused_pool,
                };
                let mut de = serde_json::Deserializer::from_str(&line_cow);
                match de::DeserializeSeed::deserialize(seed, &mut de) {
                    Ok(p) => p,
                    Err(_) => {
                        if has_newline && offset < sig.len {
                            state.committed_skipped_lines += 1;
                            committed_offset = offset;
                        } else {
                            trailing_skipped_lines += 1;
                        }
                        return;
                    }
                }
            };
            if has_newline {
                committed_offset = offset;
            }
            if let Some(s) = parsed.step_index {
                if s > state.max_seen_step {
                    state.max_seen_step = s;
                }
            }
            let tool_count = parsed.tool_count;
            if let Some((step_index, turn)) = apply_parsed_agy_line_record(
                parsed,
                &mut state.fallback_step,
                &mut state.seen_user_input,
                &mut state.first_user_preview,
                &mut state.subagent_parent_id,
                &mut state.subagent_preview,
                &mut state.is_swarm_subagent,
                &mut state.subagent_meta_is_swarm_ping,
                want_subagent_meta,
            ) {
                if step_index < 0 || prev_last_step.is_some_and(|ps| step_index <= ps) {
                    need_full_reparse = true;
                    return;
                }
                if let Some((last_s, ref mut last_t, ref mut last_tc)) = new_turns.last_mut() {
                    if step_index == *last_s {
                        *last_t = turn;
                        *last_tc = tool_count;
                        return;
                    } else if step_index < *last_s {
                        need_full_reparse = true;
                        return;
                    }
                    if let (Some(pts), Some(cts)) = (last_t.timestamp_ms(), turn.timestamp_ms()) {
                        if cts < pts {
                            need_full_reparse = true;
                            return;
                        }
                    }
                } else if let (Some(pts), Some(cts)) = (prev_last_ts, turn.timestamp_ms()) {
                    if cts < pts {
                        need_full_reparse = true;
                        return;
                    }
                }
                new_turns.push((step_index, turn, tool_count));
            }
        });
    }

    if !need_full_reparse && !new_turns.is_empty() {
        if let Some(prev_sum) = state.summary.as_ref() {
            // If an earlier checkpoint had no real model yet and new turns arrive, reparse cleanly.
            if prev_sum
                .buckets
                .iter()
                .any(|b| is_compaction_model(&b.price_model) || b.price_model.as_ref() == "unknown")
            {
                need_full_reparse = true;
            }
        }
    }

    if need_full_reparse {
        let _ = fh.seek(SeekFrom::Start(0));
        return parse_transcript_summary_full(fh, sig, header);
    }

    if state.seen_user_input {
        state.subagent_parent_id = None;
        state.subagent_preview.clear();
        state.is_swarm_subagent = false;
    }

    if !new_turns.is_empty() {
        let mut tz_cache = LocalTzCache::new();
        let mut acc = state
            .summary
            .as_deref()
            .map(SummaryAccumulator::from_existing)
            .unwrap_or_default();
        let last_idx = new_turns.len() - 1;
        let mut final_turn: Option<(TurnRecord, usize)> = None;
        for (idx, (_, mut turn, tc)) in new_turns.into_iter().enumerate() {
            if idx == last_idx {
                let g = estimate_gen_ds_with_count(&turn, tc, &new_generic_ts);
                turn.set_gen_ds(g);
                acc.push_turn(&turn, &mut tz_cache);
                final_turn = Some((turn, tc));
            } else {
                acc.push_turn(&turn, &mut tz_cache);
            }
        }
        if let Some((last_turn, last_tc)) = final_turn {
            let last_sig = Some(last_turn_archive_sig_from(&last_turn, last_tc));
            pending_gen_indices.clear();
            let si = last_turn.step_index();
            if last_turn.gen_secs().is_none()
                && !last_turn.is_checkpoint()
                && last_tc > 0
                && si >= 0
                && state.max_seen_step <= si + last_tc as i64 + 4
            {
                pending_gen_indices.push(0);
                new_generic_ts.retain(|&s, _| s >= si);
                new_generic_ts.shrink_to_fit();
                state.tail_gen = Some(Box::new(TailGenState {
                    pending_gen_indices,
                    recent_generic_ts: new_generic_ts,
                }));
            } else {
                state.tail_gen = None;
            }
            state.last_turn_tool_count = last_tc;
            state.turns = Arc::from([last_turn]);
            state.summary = Some(Arc::new(acc.finish(last_sig)));
        }
    } else if any_new_generic && !pending_gen_indices.is_empty() {
        if let Some(&last) = state.turns.last() {
            let tc = state.last_turn_tool_count;
            let resolved = estimate_gen_ds_with_count(&last, tc, &new_generic_ts);
            if resolved.is_some() {
                let mut updated = last;
                updated.set_gen_ds(resolved);
                let last_sig = Some(last_turn_archive_sig_from(&updated, tc));
                if let Some(ref mut sum_arc) = state.summary {
                    Arc::make_mut(sum_arc).last_turn_archive_sig = last_sig;
                }
                state.turns = Arc::from([updated]);
                state.tail_gen = None;
            } else if state.max_seen_step > last.step_index() + tc as i64 + 4 {
                state.tail_gen = None;
            } else {
                state.tail_gen = Some(Box::new(TailGenState {
                    pending_gen_indices,
                    recent_generic_ts: new_generic_ts,
                }));
            }
        }
    } else if !pending_gen_indices.is_empty() {
        state.tail_gen = Some(Box::new(TailGenState {
            pending_gen_indices,
            recent_generic_ts: new_generic_ts,
        }));
    } else {
        state.tail_gen = None;
    }

    state.sig = sig;
    state.header = header;
    state.committed_offset = committed_offset;
    state.trailing_skipped_lines = trailing_skipped_lines;
    Some(state)
}

fn tail_transcript_from_offset(
    fh: File,
    sig: FileSig,
    header: HeaderFingerprint,
    mut state: CachedTranscript,
) -> Option<CachedTranscript> {
    let mut reader = BufReader::with_capacity(TRANSCRIPT_BUF_CAP, fh);
    let start_offset = state.committed_offset;
    let mut committed_offset: u64 = start_offset;
    let mut trailing_skipped_lines = 0usize;
    let mut new_turns: BTreeMap<i64, TurnRecord> = BTreeMap::new();
    let mut tail_tools: Vec<StrId> = Vec::new();
    let mut pending_gen_indices: Vec<usize> = state
        .tail_gen
        .as_mut()
        .map(|tg| std::mem::take(&mut tg.pending_gen_indices))
        .unwrap_or_default();
    let mut recent_generic_ts: HashMap<i64, DateTime<Utc>> = state
        .tail_gen
        .as_mut()
        .map(|tg| std::mem::take(&mut tg.recent_generic_ts))
        .unwrap_or_default();
    let mut any_new_generic = false;
    let mut last_model: Option<(&'static str, StrId)> = state
        .turns
        .last()
        .map(|t| (t.model_str(), t.model_id()));
    let tok_finder = memmem::Finder::new(b"_tokens");
    let ui_finder = memmem::Finder::new(b"USER_INPUT");
    let sys_finder = memmem::Finder::new(b"SYSTEM_MESSAGE");

    for_each_line_zero_copy(&mut reader, start_offset, |raw_line, has_newline, offset| {
        let trimmed_bytes = trim_ascii_ws(raw_line);
        if trimmed_bytes.is_empty() {
            if has_newline {
                committed_offset = offset;
            }
            return;
        }

        let head = header_str_prefix(trimmed_bytes);
        let is_generic = if let Some((step, ts)) = parse_generic_step_header(head) {
            recent_generic_ts.insert(step, ts);
            if step > state.max_seen_step {
                state.max_seen_step = step;
            }
            any_new_generic = true;
            true
        } else {
            false
        };
        if let Some(running) = parse_step_status_running(head) {
            state.last_step_running = running;
        }

        let is_closed_obj =
            trimmed_bytes.first() == Some(&b'{') && trimmed_bytes.last() == Some(&b'}');
        if is_generic && is_closed_obj {
            if has_newline {
                committed_offset = offset;
            }
            return;
        }

        let head_bytes = &trimmed_bytes[..trimmed_bytes.len().min(320)];
        let has_type_in_head = head_has_type_field(head_bytes);

        let need_preview = !state.seen_user_input
            && (ui_finder.find(head_bytes).is_some()
                || (!has_type_in_head && ui_finder.find(trimmed_bytes).is_some()));
        let want_subagent_meta = !state.seen_user_input
            && state.turns.is_empty()
            && new_turns.is_empty()
            && ((state.subagent_parent_id.is_none() && state.subagent_preview.is_empty())
                || state.subagent_meta_is_swarm_ping);
        let need_subagent_meta = want_subagent_meta
            && (sys_finder.find(head_bytes).is_some()
                || (!has_type_in_head && sys_finder.find(trimmed_bytes).is_some()));

        let has_tokens_substr = !is_generic && tok_finder.find(trimmed_bytes).is_some();
        if is_closed_obj && !need_preview && !need_subagent_meta && !has_tokens_substr {
            if has_newline {
                committed_offset = offset;
            }
            return;
        }

        let capture_content = need_preview || need_subagent_meta;
        let tool_mode = if has_tokens_substr {
            ToolCaptureMode::Capture
        } else {
            ToolCaptureMode::None
        };
        let pool_checkpoint = tail_tools.len();
        let parsed = if let Some(fast) = try_parse_agy_line_fast(
            trimmed_bytes,
            capture_content,
            tool_mode,
            has_tokens_substr,
            &mut last_model,
            &mut tail_tools,
        ) {
            fast
        } else {
            let line_cow = bytes_to_str_lossy(trimmed_bytes);
            let seed = AgyLineSeed {
                capture_content,
                tool_mode,
                capture_thinking: has_tokens_substr,
                tool_pool: &mut tail_tools,
            };
            let mut de = serde_json::Deserializer::from_str(&line_cow);
            match de::DeserializeSeed::deserialize(seed, &mut de) {
                Ok(p) => p,
                Err(_) => {
                    tail_tools.truncate(pool_checkpoint);
                    if has_newline && offset < sig.len {
                        state.committed_skipped_lines += 1;
                        committed_offset = offset;
                    } else {
                        trailing_skipped_lines += 1;
                    }
                    return;
                }
            }
        };
        if has_newline {
            committed_offset = offset;
        }

        if let Some(s) = parsed.step_index {
            if s > state.max_seen_step {
                state.max_seen_step = s;
            }
        }
        if !apply_parsed_agy_line(
            parsed,
            &mut new_turns,
            &mut state.fallback_step,
            &mut state.seen_user_input,
            &mut state.first_user_preview,
            &mut state.subagent_parent_id,
            &mut state.subagent_preview,
            &mut state.is_swarm_subagent,
            &mut state.subagent_meta_is_swarm_ping,
            want_subagent_meta,
        ) {
            tail_tools.truncate(pool_checkpoint);
        }
    });

    if state.seen_user_input {
        state.subagent_parent_id = None;
        state.subagent_preview.clear();
        state.is_swarm_subagent = false;
    }

    let need_resolve_pending = any_new_generic && !pending_gen_indices.is_empty();
    if !new_turns.is_empty() || need_resolve_pending {
        let mut turns_vec: Vec<TurnRecord> = state.turns.to_vec();
        let mut need_sort = false;

        let tool_base: u32 = if !tail_tools.is_empty() {
            let mut pool_vec = state.tool_pool.to_vec();
            let base = u32::try_from(pool_vec.len()).unwrap_or(u32::MAX);
            pool_vec.extend_from_slice(&tail_tools);
            state.tool_pool = pool_vec.into();
            base
        } else {
            0
        };

        for (step, mut turn) in new_turns {
            if turn.has_tools() {
                turn.set_tool_span(
                    tool_base.saturating_add(turn.tool_start()),
                    turn.tool_count() as u16,
                );
            }
            if step >= 0 {
                if let Some(pos) = turns_vec.iter().rposition(|t| t.step_index() == step) {
                    turns_vec[pos] = turn;
                    if !pending_gen_indices.contains(&pos)
                        && !turns_vec[pos].is_checkpoint()
                        && turns_vec[pos].has_tools()
                    {
                        pending_gen_indices.push(pos);
                    }
                    continue;
                }
                if let Some(last) = turns_vec.last() {
                    let lsi = last.step_index();
                    if lsi < 0 || step < lsi {
                        need_sort = true;
                    }
                }
            } else if turns_vec.last().is_some() {
                need_sort = true;
            }
            let new_idx = turns_vec.len();
            let track_pending = !turn.is_checkpoint() && turn.has_tools() && turn.step_index() >= 0;
            turns_vec.push(turn);
            if track_pending {
                pending_gen_indices.push(new_idx);
            }
        }

        if need_sort {
            turns_vec.sort_by_key(|t| {
                let si = t.step_index();
                (if si >= 0 { si } else { i64::MAX }, t.timestamp_ms())
            });
            // Recompute pending indices after resort.
            pending_gen_indices.clear();
            for (idx, t) in turns_vec.iter().enumerate() {
                let si = t.step_index();
                if t.gen_secs().is_none()
                    && !t.is_checkpoint()
                    && t.has_tools()
                    && si >= 0
                    && state.max_seen_step <= si + t.tool_count() as i64 + 4
                {
                    pending_gen_indices.push(idx);
                }
            }
        }

        // Resolve gen_secs on pending tail turns and prune completed ones.
        let mut still_pending = Vec::new();
        let mut min_pending_step = i64::MAX;
        for idx in pending_gen_indices.drain(..) {
            if let Some(t) = turns_vec.get_mut(idx) {
                if t.gen_ds().is_none() {
                    let g = estimate_gen_ds(t, &recent_generic_ts);
                    t.set_gen_ds(g);
                }
                let si = t.step_index();
                if t.gen_secs().is_none()
                    && state.max_seen_step <= si + t.tool_count() as i64 + 4
                {
                    still_pending.push(idx);
                    min_pending_step = min_pending_step.min(si);
                }
            }
        }
        state.tail_gen = if still_pending.is_empty() {
            None
        } else {
            recent_generic_ts.retain(|&s, _| s >= min_pending_step);
            recent_generic_ts.shrink_to_fit();
            Some(Box::new(TailGenState {
                pending_gen_indices: still_pending,
                recent_generic_ts,
            }))
        };
        state.last_turn_tool_count = turns_vec.last().map_or(0, TurnRecord::tool_count);
        state.turns = turns_vec.into();
    } else if !pending_gen_indices.is_empty() {
        state.tail_gen = Some(Box::new(TailGenState {
            pending_gen_indices,
            recent_generic_ts,
        }));
    } else {
        state.tail_gen = None;
    }

    state.sig = sig;
    state.header = header;
    state.committed_offset = committed_offset;
    state.trailing_skipped_lines = trailing_skipped_lines;
    Some(state)
}

#[allow(clippy::too_many_arguments)]
fn apply_parsed_agy_line(
    parsed: RawAgyLine,
    by_step: &mut BTreeMap<i64, TurnRecord>,
    fallback_step: &mut i64,
    seen_user_input: &mut bool,
    first_user_preview: &mut String,
    subagent_parent_id: &mut Option<String>,
    subagent_preview: &mut String,
    is_swarm_subagent: &mut bool,
    subagent_meta_is_swarm_ping: &mut bool,
    want_subagent_meta: bool,
) -> bool {
    if let Some((step_index, turn)) = apply_parsed_agy_line_record(
        parsed,
        fallback_step,
        seen_user_input,
        first_user_preview,
        subagent_parent_id,
        subagent_preview,
        is_swarm_subagent,
        subagent_meta_is_swarm_ping,
        want_subagent_meta,
    ) {
        by_step.insert(step_index, turn);
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_parsed_agy_line_record(
    parsed: RawAgyLine,
    fallback_step: &mut i64,
    seen_user_input: &mut bool,
    first_user_preview: &mut String,
    subagent_parent_id: &mut Option<String>,
    subagent_preview: &mut String,
    is_swarm_subagent: &mut bool,
    subagent_meta_is_swarm_ping: &mut bool,
    want_subagent_meta: bool,
) -> Option<(i64, TurnRecord)> {
    let step_type = parsed.step_type;
    if step_type == AgyStepType::UserInput {
        *seen_user_input = true;
        if first_user_preview.is_empty() {
            if let Some(content) = parsed.content.as_deref() {
                *first_user_preview = extract_user_preview(content);
            }
        }
    } else if want_subagent_meta && step_type == AgyStepType::SystemMessage {
        if let Some(content) = parsed.content.as_deref() {
            let meta = extract_subagent_meta(content);
            if meta.is_swarm {
                *is_swarm_subagent = true;
            }
            if *subagent_meta_is_swarm_ping {
                if meta.is_swarm_ping {
                    if subagent_parent_id.is_none() && meta.parent_id.is_some() {
                        *subagent_parent_id = meta.parent_id;
                    }
                } else {
                    if meta.parent_id.is_some() {
                        *subagent_parent_id = meta.parent_id;
                    }
                    if !meta.preview.is_empty() {
                        *subagent_preview = meta.preview;
                    }
                    *subagent_meta_is_swarm_ping = false;
                }
            } else {
                *subagent_parent_id = meta.parent_id;
                *subagent_preview = meta.preview;
                *subagent_meta_is_swarm_ping = meta.is_swarm_ping;
            }
        }
    }

    if !parsed.has_tokens {
        return None;
    }

    let input_tokens = parsed.input_tokens;
    let cache_read_tokens = parsed.cache_read_tokens;
    let cache_write_tokens = parsed
        .cache_write_tokens
        .or(parsed.cache_creation_tokens)
        .or(parsed.cache_creation_input_tokens)
        .unwrap_or(0);
    let output_tokens = parsed.output_tokens;
    if input_tokens == 0 && cache_read_tokens == 0 && cache_write_tokens == 0 && output_tokens == 0 {
        return None;
    }

    let is_checkpoint = step_type == AgyStepType::Checkpoint;
    let model = parsed.model.unwrap_or_else(|| {
        if is_checkpoint {
            intern_str_id(COMPACTION_MODEL_LABEL)
        } else {
            StrId::UNKNOWN
        }
    });

    let step_index = match parsed.step_index {
        Some(s) => s,
        None => {
            let s = *fallback_step;
            *fallback_step -= 1;
            s
        }
    };

    Some((
        step_index,
        TurnRecord::new(
            step_index,
            parsed.created_at,
            model,
            is_checkpoint,
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            0,
            output_tokens,
            0,
            parsed.tool_start,
            parsed.tool_len,
            parsed.thinking_chars,
            None,
            CostBreakdown::default(),
        ),
    ))
}

// ---------- Ultra-Fast Today-Only Scanner for `agy-statusline.exe` ----------

#[derive(Debug, Clone, Copy, Default)]
pub struct SessionLiveMetrics {
    pub latest_tps: Option<f64>,
    pub avg_tps: Option<f64>,
    pub latest_cache_hit_pct: Option<f64>,
    pub session_cache_hit_pct: Option<f64>,
    pub session_cost_usd: f64,
    pub session_turns: usize,
    pub active_workers: usize,
}

#[derive(Debug, Clone, Default)]
pub struct StatuslineLocalMetrics {
    pub today: TokenCounts,
    pub session: SessionLiveMetrics,
    pub burn_ctx: QuotaBurnContext,
    /// `true` when the optional cooperative scan budget expired before completing every file;
    /// callers must NOT feed truncated `burn_ctx` into quota anchor/calibration persistence.
    pub truncated: bool,
}

struct TodayTurnLite {
    model: StrId,
    is_checkpoint: bool,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    created_at: Option<DateTime<Utc>>,
    tool_count: usize,
    is_today: bool,
    in_burn_scope: bool,
}

struct ExtraBurnQueries {
    since_days: Vec<(String, DateTime<Utc>)>,
    short_windows: Vec<(String, QuotaFamily, DateTime<Utc>)>,
    min_start_utc: Option<DateTime<Utc>>,
}

impl ExtraBurnQueries {
    fn from_snapshots(
        today_local: NaiveDate,
        today_start_utc: DateTime<Utc>,
        now_utc: DateTime<Utc>,
        existing_snap: Option<&StatuslineSnapshot>,
        incoming_snap: Option<&StatuslineSnapshot>,
    ) -> Self {
        let mut since_days: Vec<(String, DateTime<Utc>)> = Vec::new();
        let mut short_windows: Vec<(String, QuotaFamily, DateTime<Utc>)> = Vec::new();
        let mut min_start_utc: Option<DateTime<Utc>> = None;
        let max_lookback = now_utc - Duration::hours(30);

        let local_day_start_utc = |d: NaiveDate| -> DateTime<Utc> { local_midnight_utc(d, false) };

        if let Some(ex) = existing_snap {
            for b in &ex.buckets {
                if b.disabled {
                    continue;
                }
                for day_key in [b.anchor_day_key.as_deref(), b.calib_ref_day_key.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    if let Ok(d) = NaiveDate::parse_from_str(day_key, "%Y-%m-%d") {
                        // Only scan back up to yesterday in the fast statusline pass.
                        if d < today_local && (today_local - d).num_days() <= 1 {
                            if !since_days.iter().any(|(k, _)| k == day_key) {
                                let ds = local_day_start_utc(d);
                                if ds >= max_lookback {
                                    min_start_utc = Some(match min_start_utc {
                                        Some(prev) => prev.min(ds),
                                        None => ds,
                                    });
                                    since_days.push((day_key.to_string(), ds));
                                }
                            }
                        }
                    }
                }
            }
        }

        // Collect active short-window buckets (<= 24h) that lack a calibrated `pct_per_usd`
        // so cold-start calibration works on the very first run without extra I/O passes.
        if let Some(inc) = incoming_snap {
            for b in &inc.buckets {
                if b.disabled {
                    continue;
                }
                let fam = b.family();
                if fam == QuotaFamily::Other {
                    continue;
                }
                let already_calib = existing_snap.is_some_and(|ex| {
                    ex.buckets.iter().any(|eb| {
                        !eb.disabled
                            && eb.id.eq_ignore_ascii_case(&b.id)
                            && eb.pct_per_usd.is_some()
                    })
                });
                if already_calib {
                    continue;
                }
                let Some(rt) = b.reset_time_utc.filter(|t| t.timestamp() > 1_577_836_800 && *t > now_utc)
                else {
                    continue;
                };
                let rem_secs = (rt - now_utc).num_seconds().max(0);
                let win_secs = b.inferred_window_secs(Some(rem_secs));
                if win_secs > 86_400 {
                    continue;
                }
                let win_start = rt - Duration::seconds(win_secs);
                if win_start < max_lookback {
                    continue;
                }
                if !short_windows.iter().any(|(id, _, _)| id.eq_ignore_ascii_case(&b.id)) {
                    if win_start < today_start_utc {
                        min_start_utc = Some(match min_start_utc {
                            Some(prev) => prev.min(win_start),
                            None => win_start,
                        });
                    }
                    short_windows.push((b.id.clone(), fam, win_start));
                }
            }
        }

        Self {
            since_days,
            short_windows,
            min_start_utc,
        }
    }
}

/// Strictly read-only, mtime-pruned, zero-DOM streaming scanner computing today's Antigravity
/// total tokens, calls, and USD cost without reading `conversation_metadata.json`,
/// `annotations/*.pbtxt`, or historical files untouched today.
pub fn scan_antigravity_today_totals(
    sources: &[(SourceKind, PathBuf)],
    pricing: &PricingCatalog,
) -> TokenCounts {
    let today_local = Local::now().date_naive();
    scan_antigravity_date_metrics(
        sources,
        pricing,
        today_local,
        None,
        true,
        None,
        None,
        None,
        None,
    )
    .today
}

/// Strictly read-only fast scanner for `agy-statusline.exe`: computes optional today's Antigravity
/// totals together with the active (or freshest CLI) session's live TPS and cache-hit percentage
/// directly from plain-text `transcript.jsonl` files (zero SQLite, zero network).
pub fn scan_antigravity_statusline_metrics(
    sources: &[(SourceKind, PathBuf)],
    pricing: &PricingCatalog,
    active_cid: Option<&str>,
    include_today: bool,
) -> StatuslineLocalMetrics {
    let today_local = Local::now().date_naive();
    scan_antigravity_date_metrics(
        sources,
        pricing,
        today_local,
        active_cid,
        include_today,
        None,
        None,
        None,
        None,
    )
}

/// Extended statusline scanner that also collects canonical Antigravity burn units for anchor
/// recording, cold-start calibration, and live local shadow quota projection in the same pass.
pub fn scan_antigravity_statusline_metrics_for_quota(
    sources: &[(SourceKind, PathBuf)],
    pricing: &PricingCatalog,
    active_cid: Option<&str>,
    include_today: bool,
    existing_snap: Option<&StatuslineSnapshot>,
    incoming_snap: Option<&StatuslineSnapshot>,
) -> StatuslineLocalMetrics {
    scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
        sources,
        pricing,
        active_cid,
        include_today,
        existing_snap,
        incoming_snap,
        None,
        None,
    )
}

/// Same as [`scan_antigravity_statusline_metrics_for_quota`], with an optional strictly-local
/// PII-free companion cache file (`statusline_metrics_cache.json` beside `agy-statusline.exe`)
/// that avoids re-opening and re-parsing settled (>= 90s untouched) same-day transcripts on every
/// statusline refresh. Never writes inside agent directories.
pub fn scan_antigravity_statusline_metrics_for_quota_cached(
    sources: &[(SourceKind, PathBuf)],
    pricing: &PricingCatalog,
    active_cid: Option<&str>,
    include_today: bool,
    existing_snap: Option<&StatuslineSnapshot>,
    incoming_snap: Option<&StatuslineSnapshot>,
    cache_path: Option<&Path>,
) -> StatuslineLocalMetrics {
    scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
        sources,
        pricing,
        active_cid,
        include_today,
        existing_snap,
        incoming_snap,
        cache_path,
        None,
    )
}

/// Time-bounded variant of [`scan_antigravity_statusline_metrics_for_quota_cached`]: prioritizes
/// the explicit active session first and cooperatively degrades when `budget` expires under heavy
/// disk/CPU contention so host CLI statusline commands never time out.
#[allow(clippy::too_many_arguments)]
pub fn scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
    sources: &[(SourceKind, PathBuf)],
    pricing: &PricingCatalog,
    active_cid: Option<&str>,
    include_today: bool,
    existing_snap: Option<&StatuslineSnapshot>,
    incoming_snap: Option<&StatuslineSnapshot>,
    cache_path: Option<&Path>,
    budget: Option<StdDuration>,
) -> StatuslineLocalMetrics {
    let today_local = Local::now().date_naive();
    scan_antigravity_date_metrics(
        sources,
        pricing,
        today_local,
        active_cid,
        include_today,
        existing_snap,
        incoming_snap,
        cache_path,
        budget,
    )
}

#[derive(Clone)]
struct CachedDayFileEntry {
    mtime_secs: u64,
    mtime_nanos: u32,
    len: u64,
    total_turns: usize,
    last_ts_ms: Option<i64>,
    counts: TokenCounts,
    today_burn: QuotaFamilyBurn,
    since_day_burn: Vec<QuotaFamilyBurn>,
    window_burn: Vec<f64>,
}

fn fnv1a_update(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
}

/// Opaque 64-bit key (zero paths, zero UUIDs, zero PII) identifying one transcript source slot.
fn statusline_cache_entry_key(
    kind: SourceKind,
    canon_root: &Path,
    cid: &str,
    is_fallback: bool,
) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut h, &[kind as u8, u8::from(is_fallback)]);
    fnv1a_update(&mut h, canon_root.to_string_lossy().to_ascii_lowercase().as_bytes());
    fnv1a_update(&mut h, b"\0");
    fnv1a_update(&mut h, cid.as_bytes());
    format!("{h:016x}")
}

/// Opaque 64-bit key (zero paths, zero UUIDs, zero PII) identifying one `brain/<cid>` directory
/// in the bounded cold-directory skip index.
fn statusline_cold_dir_key(kind: SourceKind, canon_root: &Path, cid: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut h, &[kind as u8, 0xFF]);
    fnv1a_update(&mut h, canon_root.to_string_lossy().to_ascii_lowercase().as_bytes());
    fnv1a_update(&mut h, b"\0");
    fnv1a_update(&mut h, cid.as_bytes());
    format!("{h:016x}")
}

fn statusline_cache_query_fp(
    pricing: &PricingCatalog,
    extra: &ExtraBurnQueries,
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut h, env!("CARGO_PKG_VERSION").as_bytes());
    fnv1a_update(&mut h, &start_utc.timestamp().to_le_bytes());
    fnv1a_update(&mut h, &end_utc.timestamp().to_le_bytes());
    for opt_path in [pricing.override_path(), pricing.litellm_path()] {
        if let Some(p) = opt_path {
            if let Some(sig) = stat_regular_file_fast(p) {
                fnv1a_update(&mut h, &sig.mtime_secs.to_le_bytes());
                fnv1a_update(&mut h, &sig.mtime_nanos.to_le_bytes());
                fnv1a_update(&mut h, &sig.len.to_le_bytes());
            } else {
                fnv1a_update(&mut h, b"none");
            }
        } else {
            fnv1a_update(&mut h, b"null");
        }
    }
    for (day_key, dt) in &extra.since_days {
        fnv1a_update(&mut h, day_key.as_bytes());
        fnv1a_update(&mut h, &dt.timestamp().to_le_bytes());
    }
    for (id, fam, dt) in &extra.short_windows {
        fnv1a_update(&mut h, id.as_bytes());
        fnv1a_update(&mut h, &[*fam as u8]);
        fnv1a_update(&mut h, &dt.timestamp().to_le_bytes());
    }
    h
}

#[derive(Default)]
struct LoadedMetricsCache {
    entries: HashMap<String, CachedDayFileEntry>,
    cold_dirs: HashSet<String>,
    cold_ts_secs: Option<u64>,
    valid: bool,
}

fn load_statusline_metrics_cache(
    path: &Path,
    expected_today_key: &str,
    expected_query_fp: u64,
    expected_since_len: usize,
    expected_win_len: usize,
) -> LoadedMetricsCache {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return LoadedMetricsCache::default();
    };
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() == 0
        || meta.len() > STATUSLINE_CACHE_MAX_BYTES
    {
        return LoadedMetricsCache::default();
    }
    let Ok(bytes) = fs::read(path) else {
        return LoadedMetricsCache::default();
    };
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return LoadedMetricsCache::default();
    };
    let Some(obj) = root.as_object() else {
        return LoadedMetricsCache::default();
    };
    if obj.get("v").and_then(serde_json::Value::as_u64) != Some(STATUSLINE_CACHE_SCHEMA_VERSION)
        || obj.get("d").and_then(serde_json::Value::as_str) != Some(expected_today_key)
        || obj.get("fp").and_then(serde_json::Value::as_u64) != Some(expected_query_fp)
    {
        return LoadedMetricsCache::default();
    }
    let Some(entries_obj) = obj.get("e").and_then(serde_json::Value::as_object) else {
        return LoadedMetricsCache::default();
    };
    let cold_ts_secs = obj.get("ct").and_then(serde_json::Value::as_u64);
    let mut cold_dirs = HashSet::new();
    if let Some(arr) = obj.get("c").and_then(serde_json::Value::as_array) {
        cold_dirs.reserve(arr.len());
        for item in arr {
            if let Some(k) = item.as_str() {
                if k.len() == 16 && k.bytes().all(|b| b.is_ascii_hexdigit()) {
                    cold_dirs.insert(k.to_string());
                }
            }
        }
    }
    let mut out = HashMap::with_capacity(entries_obj.len());
    for (k, v) in entries_obj {
        let Some(arr) = v.as_array() else {
            continue;
        };
        if arr.len() != 21 {
            continue;
        }
        let u64_at = |i: usize| arr[i].as_u64();
        let f64_at = |i: usize| arr[i].as_f64().filter(|x| x.is_finite());
        let (
            Some(mtime_secs),
            Some(mtime_nanos),
            Some(len),
            Some(total_turns),
            Some(calls),
            Some(input_tokens),
            Some(cache_read_tokens),
            Some(cache_write_tokens),
            Some(output_tokens),
            Some(peak_context),
            Some(input_usd),
            Some(cache_read_usd),
            Some(cache_write_usd),
            Some(output_usd),
            Some(cache_saved_usd),
            Some(unpriced_calls),
            Some(bg),
            Some(bt),
            Some(ba),
        ) = (
            u64_at(0),
            u64_at(1).and_then(|n| u32::try_from(n).ok()),
            u64_at(2),
            u64_at(3).and_then(|n| usize::try_from(n).ok()),
            u64_at(5),
            u64_at(6),
            u64_at(7),
            u64_at(8),
            u64_at(9),
            u64_at(10),
            f64_at(11),
            f64_at(12),
            f64_at(13),
            f64_at(14),
            f64_at(15),
            u64_at(16),
            f64_at(17),
            f64_at(18),
            f64_at(19),
        )
        else {
            continue;
        };
        let last_ts_ms = arr[4].as_i64();
        let Some(extra_pair) = arr[20].as_array() else {
            continue;
        };
        if extra_pair.len() != 2 {
            continue;
        }
        let Some(sd_arr) = extra_pair[0].as_array() else {
            continue;
        };
        let Some(win_arr) = extra_pair[1].as_array() else {
            continue;
        };
        if sd_arr.len() != expected_since_len || win_arr.len() != expected_win_len {
            continue;
        }
        let mut since_day_burn = Vec::with_capacity(sd_arr.len());
        let mut ok_sd = true;
        for item in sd_arr {
            if let Some(triple) = item.as_array() {
                if triple.len() == 3 {
                    if let (Some(g), Some(t), Some(a)) = (
                        triple[0].as_f64().filter(|x| x.is_finite()),
                        triple[1].as_f64().filter(|x| x.is_finite()),
                        triple[2].as_f64().filter(|x| x.is_finite()),
                    ) {
                        since_day_burn.push(QuotaFamilyBurn {
                            gemini: g,
                            third_party: t,
                            argon: a,
                        });
                        continue;
                    }
                }
            }
            ok_sd = false;
            break;
        }
        if !ok_sd {
            continue;
        }
        let mut window_burn = Vec::with_capacity(win_arr.len());
        let mut ok_win = true;
        for item in win_arr {
            if let Some(w) = item.as_f64().filter(|x| x.is_finite()) {
                window_burn.push(w);
            } else {
                ok_win = false;
                break;
            }
        }
        if !ok_win {
            continue;
        }
        out.insert(
            k.clone(),
            CachedDayFileEntry {
                mtime_secs,
                mtime_nanos,
                len,
                total_turns,
                last_ts_ms,
                counts: TokenCounts {
                    calls,
                    input_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    output_tokens,
                    peak_context,
                    cost: CostBreakdown {
                        input_usd,
                        cache_read_usd,
                        cache_write_usd,
                        output_usd,
                        cache_saved_usd,
                        unpriced_calls,
                    },
                },
                today_burn: QuotaFamilyBurn {
                    gemini: bg,
                    third_party: bt,
                    argon: ba,
                },
                since_day_burn,
                window_burn,
            },
        );
    }
    LoadedMetricsCache {
        entries: out,
        cold_dirs,
        cold_ts_secs,
        valid: true,
    }
}

fn save_statusline_metrics_cache(
    path: &Path,
    today_key: &str,
    query_fp: u64,
    cold_ts_secs: u64,
    cold_dirs: &HashSet<String>,
    entries: &HashMap<String, CachedDayFileEntry>,
) {
    use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};

    struct BurnTripleSer(QuotaFamilyBurn);
    impl Serialize for BurnTripleSer {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(3))?;
            seq.serialize_element(&self.0.gemini)?;
            seq.serialize_element(&self.0.third_party)?;
            seq.serialize_element(&self.0.argon)?;
            seq.end()
        }
    }

    struct ExtraSer<'a>(&'a [QuotaFamilyBurn], &'a [f64]);
    impl<'a> Serialize for ExtraSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            struct SdSeq<'b>(&'b [QuotaFamilyBurn]);
            impl<'b> Serialize for SdSeq<'b> {
                fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
                    for b in self.0 {
                        seq.serialize_element(&BurnTripleSer(*b))?;
                    }
                    seq.end()
                }
            }
            let mut pair = serializer.serialize_seq(Some(2))?;
            pair.serialize_element(&SdSeq(self.0))?;
            pair.serialize_element(&self.1)?;
            pair.end()
        }
    }

    struct EntrySer<'a>(&'a CachedDayFileEntry);
    impl<'a> Serialize for EntrySer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let e = self.0;
            let mut seq = serializer.serialize_seq(Some(21))?;
            seq.serialize_element(&e.mtime_secs)?;
            seq.serialize_element(&e.mtime_nanos)?;
            seq.serialize_element(&e.len)?;
            seq.serialize_element(&e.total_turns)?;
            seq.serialize_element(&e.last_ts_ms)?;
            seq.serialize_element(&e.counts.calls)?;
            seq.serialize_element(&e.counts.input_tokens)?;
            seq.serialize_element(&e.counts.cache_read_tokens)?;
            seq.serialize_element(&e.counts.cache_write_tokens)?;
            seq.serialize_element(&e.counts.output_tokens)?;
            seq.serialize_element(&e.counts.peak_context)?;
            seq.serialize_element(&e.counts.cost.input_usd)?;
            seq.serialize_element(&e.counts.cost.cache_read_usd)?;
            seq.serialize_element(&e.counts.cost.cache_write_usd)?;
            seq.serialize_element(&e.counts.cost.output_usd)?;
            seq.serialize_element(&e.counts.cost.cache_saved_usd)?;
            seq.serialize_element(&e.counts.cost.unpriced_calls)?;
            seq.serialize_element(&e.today_burn.gemini)?;
            seq.serialize_element(&e.today_burn.third_party)?;
            seq.serialize_element(&e.today_burn.argon)?;
            seq.serialize_element(&ExtraSer(&e.since_day_burn, &e.window_burn))?;
            seq.end()
        }
    }

    struct EntriesMapSer<'a>(&'a HashMap<String, CachedDayFileEntry>);
    impl<'a> Serialize for EntriesMapSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.0.len()))?;
            for (k, v) in self.0 {
                map.serialize_entry(k, &EntrySer(v))?;
            }
            map.end()
        }
    }

    struct ColdSeqSer<'a>(&'a HashSet<String>);
    impl<'a> Serialize for ColdSeqSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
            for k in self.0 {
                seq.serialize_element(k)?;
            }
            seq.end()
        }
    }

    struct RootSer<'a> {
        today_key: &'a str,
        query_fp: u64,
        cold_ts_secs: u64,
        cold_dirs: &'a HashSet<String>,
        entries: &'a HashMap<String, CachedDayFileEntry>,
    }
    impl<'a> Serialize for RootSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(6))?;
            map.serialize_entry("v", &STATUSLINE_CACHE_SCHEMA_VERSION)?;
            map.serialize_entry("d", &self.today_key)?;
            map.serialize_entry("fp", &self.query_fp)?;
            map.serialize_entry("ct", &self.cold_ts_secs)?;
            map.serialize_entry("c", &ColdSeqSer(self.cold_dirs))?;
            map.serialize_entry("e", &EntriesMapSer(self.entries))?;
            map.end()
        }
    }

    let root = RootSer {
        today_key,
        query_fp,
        cold_ts_secs,
        cold_dirs,
        entries,
    };
    let _ = try_with_state_file_lock_nonblocking(path, || {
        let _ = atomic_write_file_with(path, false, |bw| {
            serde_json::to_writer(&mut *bw, &root).map_err(|e| e.to_string())?;
            bw.write_all(b"\n").map_err(|e| e.to_string())
        });
    });
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_antigravity_date_metrics(
    sources: &[(SourceKind, PathBuf)],
    pricing: &PricingCatalog,
    target_local_date: chrono::NaiveDate,
    active_cid: Option<&str>,
    include_today: bool,
    existing_snap: Option<&StatuslineSnapshot>,
    incoming_snap: Option<&StatuslineSnapshot>,
    cache_path: Option<&Path>,
    budget: Option<StdDuration>,
) -> StatuslineLocalMetrics {
    let deadline = budget.map(|b| Instant::now() + b);
    let budget_exceeded = AtomicBool::new(false);
    let today_key = target_local_date.format("%Y-%m-%d").to_string();
    let start_utc = local_midnight_utc(target_local_date, false);
    let end_utc = saturating_day_end_utc(target_local_date, start_utc, local_midnight_utc);
    // 60s skew margin; guard against synthetic future-dated test fixtures relative to host clock.
    let now_utc = Utc::now();
    let now_secs = now_utc.timestamp().max(0) as u64;
    let extra = ExtraBurnQueries::from_snapshots(
        target_local_date,
        start_utc,
        now_utc,
        existing_snap,
        incoming_snap,
    );
    let earliest_scan_utc = extra
        .min_start_utc
        .map(|m| m.min(start_utc))
        .unwrap_or(start_utc);
    let mtime_cutoff = saturating_mtime_cutoff(earliest_scan_utc, now_utc);
    let active_cid_lower: Option<String> = active_cid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let need_today_or_burn =
        include_today || !extra.since_days.is_empty() || !extra.short_windows.is_empty();

    let query_fp =
        cache_path.map(|_| statusline_cache_query_fp(pricing, &extra, start_utc, end_utc));
    let loaded = match (cache_path, query_fp) {
        (Some(cp), Some(fp)) if need_today_or_burn => load_statusline_metrics_cache(
            cp,
            &today_key,
            fp,
            extra.since_days.len(),
            extra.short_windows.len(),
        ),
        _ => LoadedMetricsCache::default(),
    };
    let loaded_cache_ref = &loaded.entries;
    let loaded_cold_ref = &loaded.cold_dirs;
    let had_valid_cache = loaded.valid;
    let cold_index_fresh = loaded.valid
        && loaded.cold_ts_secs.is_some_and(|ct| {
            now_secs >= ct && now_secs.saturating_sub(ct) < STATUSLINE_COLD_INDEX_TTL_SECS
        });

    // Collect candidate `brain/<cid>` dirs across all Antigravity roots, then run mtime-pruned
    // stats + single-open `GetFinalPathNameByHandleW` verification in parallel!
    struct TodayCandidate {
        cid: String,
        kind: SourceKind,
        conv_dir: PathBuf,
        canon_root: Arc<PathBuf>,
        is_explicit_active: bool,
    }
    let mut candidates: Vec<TodayCandidate> = Vec::new();
    for (kind, root) in sources {
        if kind.agent_family() != crate::stats::AgentFamily::Antigravity {
            continue;
        }
        let mut safe_fs = SafeFs::new(root.clone());
        let brain_dir = root.join("brain");
        if !safe_fs.is_safe_dir(&brain_dir) {
            continue;
        }
        let Some(canon_root) = safe_fs.canon_root().map(|p| Arc::new(p.to_path_buf())) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(&brain_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let fname = entry.file_name();
            let Some(cid) = fname.to_str() else { continue };
            let is_explicit_active = active_cid_lower
                .as_deref()
                .is_some_and(|a| cid.eq_ignore_ascii_case(a));
            candidates.push(TodayCandidate {
                cid: cid.to_string(),
                kind: *kind,
                conv_dir: entry.path(),
                canon_root: Arc::clone(&canon_root),
                is_explicit_active,
            });
        }
    }

    struct TodayFileTask {
        cid: String,
        kind: SourceKind,
        cache_key: Option<String>,
        keep_cold_key: Option<String>,
        in_mtime_window: bool,
        len: u64,
        mtime_key: (u64, u32),
        is_explicit_active: bool,
        capture_live: bool,
        fh: File,
    }
    struct CachedHit {
        cid: String,
        kind: SourceKind,
        t_path: PathBuf,
        canon_root: Arc<PathBuf>,
        cache_key: String,
        len: u64,
        mtime_key: (u64, u32),
        entry: CachedDayFileEntry,
    }
    enum ProbedCandidate {
        Scan(TodayFileTask),
        Cached(Box<CachedHit>),
        Cold(String),
    }

    let use_cache = cache_path.is_some() && need_today_or_burn;
    let probe_candidate = |c: TodayCandidate| -> Option<ProbedCandidate> {
        let cold_key =
            use_cache.then(|| statusline_cold_dir_key(c.kind, &c.canon_root, &c.cid));
        if !c.is_explicit_active && cold_index_fresh {
            if let Some(ref ck) = cold_key {
                if loaded_cold_ref.contains(ck) {
                    return Some(ProbedCandidate::Cold(ck.clone()));
                }
            }
        }
        let sg_dir = c.conv_dir.join(".system_generated");
        let logs_dir = sg_dir.join("logs");
        let primary = logs_dir.join("transcript.jsonl");
        let (t_path, pre_sig, is_fallback) = if let Some(s) = stat_regular_file_fast(&primary) {
            (primary, s, false)
        } else if stat_dir_fast(&logs_dir).is_some() {
            let fallback = logs_dir.join("transcript_full.jsonl");
            match stat_regular_file_fast(&fallback) {
                Some(s) => (fallback, s, true),
                None => {
                    if !c.is_explicit_active {
                        if let Some(ck) = cold_key {
                            if stat_dir_fast(&c.conv_dir)
                                .is_some_and(|ds| is_old_enough_for_empty_cache(ds, now_utc))
                            {
                                return Some(ProbedCandidate::Cold(ck));
                            }
                        }
                    }
                    return None;
                }
            }
        } else {
            if !c.is_explicit_active {
                if let Some(ck) = cold_key {
                    if stat_dir_fast(&c.conv_dir)
                        .is_some_and(|ds| is_old_enough_for_empty_cache(ds, now_utc))
                    {
                        return Some(ProbedCandidate::Cold(ck));
                    }
                }
            }
            return None;
        };
        let in_mtime_window = match mtime_cutoff {
            Some(cutoff) => pre_sig.mtime_utc().is_none_or(|mtime| mtime >= cutoff),
            None => true,
        };
        if !c.is_explicit_active && !in_mtime_window {
            return cold_key.map(ProbedCandidate::Cold);
        }
        let keep_cold_key = if c.is_explicit_active && !in_mtime_window {
            cold_key.filter(|ck| loaded_cold_ref.contains(ck))
        } else {
            None
        };
        let cache_key = use_cache
            .then(|| statusline_cache_entry_key(c.kind, &c.canon_root, &c.cid, is_fallback));
        if !c.is_explicit_active
            && in_mtime_window
            && pre_sig.mtime_secs.saturating_add(SETTLED_CACHE_MIN_AGE_SECS) < now_secs
        {
            if let Some(ref key) = cache_key {
                if let Some(entry) = loaded_cache_ref.get(key) {
                    if entry.mtime_secs == pre_sig.mtime_secs
                        && entry.mtime_nanos == pre_sig.mtime_nanos
                        && entry.len == pre_sig.len
                        && stat_dir_fast(&sg_dir).is_some()
                        && stat_dir_fast(&logs_dir).is_some()
                    {
                        return Some(ProbedCandidate::Cached(Box::new(CachedHit {
                            cid: c.cid,
                            kind: c.kind,
                            t_path,
                            canon_root: c.canon_root,
                            cache_key: key.clone(),
                            len: pre_sig.len,
                            mtime_key: (pre_sig.mtime_secs, pre_sig.mtime_nanos),
                            entry: entry.clone(),
                        })));
                    }
                }
            }
        }
        let (sig, fh) = open_and_verify_file_under_canon_root(&t_path, &c.canon_root)?;
        Some(ProbedCandidate::Scan(TodayFileTask {
            cid: c.cid,
            kind: c.kind,
            cache_key,
            keep_cold_key,
            in_mtime_window,
            len: sig.len,
            mtime_key: (sig.mtime_secs, sig.mtime_nanos),
            is_explicit_active: c.is_explicit_active,
            capture_live: c.is_explicit_active,
            fh,
        }))
    };

    // Prioritize explicit active conversation(s) FIRST so live TPS / cache-hit survive even if
    // the bulk directory probe trips the cooperative deadline under heavy disk/CPU contention.
    let mut explicit_candidates: Vec<TodayCandidate> = Vec::new();
    let mut bulk_candidates: Vec<TodayCandidate> = Vec::with_capacity(candidates.len());
    for c in candidates {
        if c.is_explicit_active {
            explicit_candidates.push(c);
        } else {
            bulk_candidates.push(c);
        }
    }

    let mut probed: Vec<ProbedCandidate> = Vec::with_capacity(explicit_candidates.len() + 64);
    let mut pre_scanned_explicit: Vec<FileWindowOut> = Vec::new();
    let tok_finder_main = memmem::Finder::new(b"_tokens");
    let builtin_pricing = PricingCatalog::new(None);
    let budget_exceeded_ref = &budget_exceeded;

    for c in explicit_candidates {
        if let Some(item) = probe_candidate(c) {
            match item {
                ProbedCandidate::Scan(t) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        budget_exceeded.store(true, Ordering::Relaxed);
                        break;
                    }
                    let keep_ck = t.keep_cold_key.clone();
                    if let Some((
                        total_turns,
                        last_ts,
                        counts,
                        today_burn,
                        since_day_burn,
                        window_burn,
                        live,
                    )) = scan_single_transcript_for_window(
                        t.fh,
                        &tok_finder_main,
                        start_utc,
                        end_utc,
                        earliest_scan_utc,
                        target_local_date,
                        pricing,
                        &builtin_pricing,
                        &extra,
                        t.capture_live,
                        deadline,
                        budget_exceeded_ref,
                    ) {
                        if let Some(ck) = keep_ck {
                            probed.push(ProbedCandidate::Cold(ck));
                        }
                        pre_scanned_explicit.push(FileWindowOut {
                            cid: t.cid,
                            kind: t.kind,
                            cache_key: t.cache_key,
                            in_mtime_window: t.in_mtime_window,
                            len: t.len,
                            mtime_key: t.mtime_key,
                            is_explicit_active: t.is_explicit_active,
                            capture_live: t.capture_live,
                            total_turns,
                            last_ts,
                            counts,
                            today_burn,
                            since_day_burn,
                            window_burn,
                            live,
                        });
                    }
                }
                other => probed.push(other),
            }
        }
    }

    let check_probe_budget = |idx: usize| -> bool {
        if deadline.is_none() {
            return false;
        }
        if budget_exceeded_ref.load(Ordering::Relaxed) {
            return true;
        }
        if (idx & (PROBE_BUDGET_CHECK_STRIDE - 1)) == 0
            && deadline.is_some_and(|d| Instant::now() >= d)
        {
            budget_exceeded_ref.store(true, Ordering::Relaxed);
            return true;
        }
        false
    };

    // Only spin up the parallel probe pool when enough uncached directories actually need syscalls.
    let syscalls_needed = if cold_index_fresh {
        bulk_candidates.len().saturating_sub(loaded_cold_ref.len())
    } else {
        bulk_candidates.len()
    };
    if !check_probe_budget(0) {
        if syscalls_needed >= PARALLEL_STAT_MIN_DIRS && bulk_candidates.len() >= PARALLEL_STAT_MIN_DIRS {
            let n_threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .clamp(2, TODAY_PARALLEL_MAX_THREADS)
                .min(bulk_candidates.len());
            let chunk_sz = (bulk_candidates.len() + n_threads - 1) / n_threads;
            let mut iter = bulk_candidates.into_iter();
            let mut chunks: Vec<Vec<TodayCandidate>> = Vec::with_capacity(n_threads);
            loop {
                let chunk: Vec<TodayCandidate> = iter.by_ref().take(chunk_sz).collect();
                if chunk.is_empty() {
                    break;
                }
                chunks.push(chunk);
            }
            std::thread::scope(|scope| {
                let handles: Vec<_> = chunks
                    .into_iter()
                    .map(|chunk| {
                        scope.spawn(move || {
                            let mut local = Vec::new();
                            for (idx, c) in chunk.into_iter().enumerate() {
                                if check_probe_budget(idx) {
                                    break;
                                }
                                if let Some(item) = probe_candidate(c) {
                                    local.push(item);
                                }
                            }
                            local
                        })
                    })
                    .collect();
                for h in handles {
                    if let Ok(local) = h.join() {
                        probed.extend(local);
                    }
                }
            });
        } else {
            for (idx, c) in bulk_candidates.into_iter().enumerate() {
                if check_probe_budget(idx) {
                    break;
                }
                if let Some(item) = probe_candidate(c) {
                    probed.push(item);
                }
            }
        }
    }

    let mut tasks: Vec<TodayFileTask> = Vec::new();
    let mut cached_hits: Vec<CachedHit> = Vec::new();
    let mut next_cold: HashSet<String> = HashSet::with_capacity(loaded_cold_ref.len());
    for item in probed {
        match item {
            ProbedCandidate::Scan(t) => {
                if let Some(ref ck) = t.keep_cold_key {
                    next_cold.insert(ck.clone());
                }
                tasks.push(t);
            }
            ProbedCandidate::Cached(c) => cached_hits.push(*c),
            ProbedCandidate::Cold(ck) => {
                next_cold.insert(ck);
            }
        }
    }

    let explicit_mtime_secs: Option<u64> = pre_scanned_explicit
        .iter()
        .map(|r| r.mtime_key.0)
        .chain(
            tasks
                .iter()
                .filter(|t| t.is_explicit_active)
                .map(|t| t.mtime_key.0),
        )
        .max();
    let has_explicit = explicit_mtime_secs.is_some();

    let mut dropped_invalid_cached = false;
    // When no explicit active transcript exists on disk (either `active_cid` was omitted or the
    // brand-new session has not written `transcript.jsonl` yet), ensure the true `implicit_primary`
    // candidate (`(kind == Cli, mtime_key, len)`) is reopened if a settled cached hit outranks all
    // uncached `tasks` (e.g., settled CLI beating an uncached IDE session, or all files settled).
    if !has_explicit {
        while !cached_hits.is_empty() {
            let best_task_key = tasks
                .iter()
                .map(|t| (t.kind == SourceKind::Cli, t.mtime_key, t.len))
                .max();
            let Some((best_i, best_cached_key)) = cached_hits
                .iter()
                .enumerate()
                .map(|(i, c)| (i, (c.kind == SourceKind::Cli, c.mtime_key, c.len)))
                .max_by_key(|&(_, k)| k)
            else {
                break;
            };
            if best_task_key.is_some_and(|tk| tk >= best_cached_key) {
                break;
            }
            let hit = cached_hits.swap_remove(best_i);
            if let Some((sig, fh)) =
                open_and_verify_file_under_canon_root(&hit.t_path, &hit.canon_root)
            {
                tasks.push(TodayFileTask {
                    cid: hit.cid,
                    kind: hit.kind,
                    cache_key: Some(hit.cache_key),
                    keep_cold_key: None,
                    in_mtime_window: true,
                    len: sig.len,
                    mtime_key: (sig.mtime_secs, sig.mtime_nanos),
                    is_explicit_active: false,
                    capture_live: true,
                    fh,
                });
                break;
            } else {
                // File vanished or became an unsafe symlink since stat: drop it instead of re-inserting.
                dropped_invalid_cached = true;
            }
        }
    }

    // Track concurrent active CLI workers (swarm workers writing within last 45s) and ensure
    // live TPS / cache-hit automatically follows the freshest active worker when the coordinator
    // has been idle > 30s.
    const WORKER_ACTIVE_SECS: u64 = 45;
    const WORKER_LIVE_WINDOW_SECS: u64 = 60;
    const COORDINATOR_IDLE_SECS: u64 = 30;

    let implicit_primary_idx = if !has_explicit && !tasks.is_empty() {
        tasks
            .iter()
            .enumerate()
            .max_by_key(|(_, t)| (t.kind == SourceKind::Cli, t.mtime_key, t.len))
            .map(|(i, _)| i)
    } else {
        None
    };
    let implicit_primary_cid: Option<&str> =
        implicit_primary_idx.map(|i| tasks[i].cid.as_str());

    let mut active_worker_cids: HashSet<&str> = HashSet::new();
    let mut freshest_worker_idx: Option<usize> = None;
    for (i, t) in tasks.iter().enumerate() {
        if t.is_explicit_active
            || pre_scanned_explicit
                .iter()
                .any(|e| e.cid.eq_ignore_ascii_case(&t.cid))
            || implicit_primary_cid.is_some_and(|p| t.cid.eq_ignore_ascii_case(p))
            || t.kind != SourceKind::Cli
        {
            continue;
        }
        if t.mtime_key.0.saturating_add(WORKER_ACTIVE_SECS) >= now_secs {
            active_worker_cids.insert(t.cid.as_str());
        }
        if t.mtime_key.0.saturating_add(WORKER_LIVE_WINDOW_SECS) >= now_secs {
            let better = freshest_worker_idx.is_none_or(|prev| {
                (t.mtime_key, t.len) > (tasks[prev].mtime_key, tasks[prev].len)
            });
            if better {
                freshest_worker_idx = Some(i);
            }
        }
    }
    let active_workers_count = active_worker_cids.len();

    let mut coordinator_idle_with_worker = false;
    if let Some(i) = implicit_primary_idx {
        tasks[i].capture_live = true;
    } else if let (Some(exp_mt), Some(wi)) = (explicit_mtime_secs, freshest_worker_idx) {
        let worker_mt = tasks[wi].mtime_key.0;
        if worker_mt > exp_mt.saturating_add(COORDINATOR_IDLE_SECS) {
            tasks[wi].capture_live = true;
            coordinator_idle_with_worker = true;
        }
    }

    if !need_today_or_burn {
        tasks.retain(|t| t.capture_live);
        cached_hits.clear();
    }

    let total_bytes: u64 = tasks.iter().fold(0u64, |acc, t| acc.saturating_add(t.len));

    struct FileWindowOut {
        cid: String,
        kind: SourceKind,
        cache_key: Option<String>,
        in_mtime_window: bool,
        len: u64,
        mtime_key: (u64, u32),
        is_explicit_active: bool,
        capture_live: bool,
        total_turns: usize,
        last_ts: Option<DateTime<Utc>>,
        counts: TokenCounts,
        today_burn: QuotaFamilyBurn,
        since_day_burn: Vec<QuotaFamilyBurn>,
        window_burn: Vec<f64>,
        live: Option<SessionLiveMetrics>,
    }

    struct CidMerged {
        total_turns: usize,
        last_ts: Option<DateTime<Utc>>,
        counts: TokenCounts,
        today_burn: QuotaFamilyBurn,
        since_day_burn: Vec<QuotaFamilyBurn>,
        window_burn: Vec<f64>,
    }

    let mut by_cid: HashMap<String, CidMerged> =
        HashMap::with_capacity(tasks.len() + cached_hits.len());
    let mut best_live: Option<(bool, bool, (u64, u32), usize, SessionLiveMetrics)> = None;
    let mut next_cache: HashMap<String, CachedDayFileEntry> =
        HashMap::with_capacity(cached_hits.len() + tasks.len());
    let mut merged_cache_keys: HashSet<String> =
        HashSet::with_capacity(cached_hits.len() + tasks.len());
    let mut cache_dirty = dropped_invalid_cached;

    for hit in cached_hits {
        let last_ts = hit.entry.last_ts_ms.and_then(DateTime::from_timestamp_millis);
        if need_today_or_burn && hit.entry.total_turns > 0 {
            let replace = match by_cid.get(&hit.cid) {
                None => true,
                Some(prev) => {
                    hit.entry.total_turns > prev.total_turns
                        || (hit.entry.total_turns == prev.total_turns && last_ts > prev.last_ts)
                }
            };
            if replace {
                by_cid.insert(
                    hit.cid,
                    CidMerged {
                        total_turns: hit.entry.total_turns,
                        last_ts,
                        counts: hit.entry.counts,
                        today_burn: hit.entry.today_burn,
                        since_day_burn: hit.entry.since_day_burn.clone(),
                        window_burn: hit.entry.window_burn.clone(),
                    },
                );
            }
        }
        merged_cache_keys.insert(hit.cache_key.clone());
        next_cache.insert(hit.cache_key, hit.entry);
    }
    let kept_from_loaded = next_cache.len();

    let mut merge_result = |r: FileWindowOut| {
        if r.in_mtime_window {
            if let Some(ref key) = r.cache_key {
                merged_cache_keys.insert(key.clone());
            }
        }
        if use_cache
            && r.in_mtime_window
            && r.mtime_key.0.saturating_add(SETTLED_CACHE_MIN_AGE_SECS) < now_secs
        {
            if let Some(ref key) = r.cache_key {
                let already_same = loaded_cache_ref.get(key).is_some_and(|e| {
                    e.mtime_secs == r.mtime_key.0
                        && e.mtime_nanos == r.mtime_key.1
                        && e.len == r.len
                });
                if !already_same {
                    cache_dirty = true;
                }
                next_cache.insert(
                    key.clone(),
                    CachedDayFileEntry {
                        mtime_secs: r.mtime_key.0,
                        mtime_nanos: r.mtime_key.1,
                        len: r.len,
                        total_turns: r.total_turns,
                        last_ts_ms: r.last_ts.map(|dt| dt.timestamp_millis()),
                        counts: r.counts,
                        today_burn: r.today_burn,
                        since_day_burn: r.since_day_burn.clone(),
                        window_burn: r.window_burn.clone(),
                    },
                );
            }
        }
        if let Some(lm) = r.live {
            if lm.session_turns > 0 {
                // Prefer active worker when the explicit coordinator has been idle > 30s and
                // the worker produced fresh live metrics; otherwise keep explicit session first.
                let prefer_this_as_primary = if coordinator_idle_with_worker {
                    !r.is_explicit_active
                        && (lm.latest_tps.is_some() || lm.latest_cache_hit_pct.is_some())
                } else {
                    r.is_explicit_active
                };
                let rank = (
                    prefer_this_as_primary,
                    r.kind == SourceKind::Cli,
                    r.mtime_key,
                    lm.session_turns,
                );
                let better = match &best_live {
                    None => true,
                    Some((pr, cli, mt, turns, _)) => rank > (*pr, *cli, *mt, *turns),
                };
                if better {
                    best_live = Some((rank.0, rank.1, rank.2, rank.3, lm));
                }
            }
        }
        if !need_today_or_burn || r.total_turns == 0 {
            return;
        }
        let replace = match by_cid.get(&r.cid) {
            None => true,
            Some(prev) => {
                r.total_turns > prev.total_turns
                    || (r.total_turns == prev.total_turns && r.last_ts > prev.last_ts)
            }
        };
        if replace {
            by_cid.insert(
                r.cid,
                CidMerged {
                    total_turns: r.total_turns,
                    last_ts: r.last_ts,
                    counts: r.counts,
                    today_burn: r.today_burn,
                    since_day_burn: r.since_day_burn,
                    window_burn: r.window_burn,
                },
            );
        }
        let _ = r.capture_live;
    };

    for r in pre_scanned_explicit {
        merge_result(r);
    }

    // Scan remaining `capture_live` tasks first so live TPS and cache-hit are produced before
    // background sessions can consume the scan budget.
    let mut live_tasks: Vec<TodayFileTask> = Vec::new();
    let mut other_tasks: Vec<TodayFileTask> = Vec::with_capacity(tasks.len());
    for t in tasks {
        if t.capture_live {
            live_tasks.push(t);
        } else {
            other_tasks.push(t);
        }
    }

    for t in live_tasks {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            budget_exceeded.store(true, Ordering::Relaxed);
            break;
        }
        if let Some((total_turns, last_ts, counts, today_burn, since_day_burn, window_burn, live)) =
            scan_single_transcript_for_window(
                t.fh,
                &tok_finder_main,
                start_utc,
                end_utc,
                earliest_scan_utc,
                target_local_date,
                pricing,
                &builtin_pricing,
                &extra,
                t.capture_live,
                deadline,
                budget_exceeded_ref,
            )
        {
            merge_result(FileWindowOut {
                cid: t.cid,
                kind: t.kind,
                cache_key: t.cache_key,
                in_mtime_window: t.in_mtime_window,
                len: t.len,
                mtime_key: t.mtime_key,
                is_explicit_active: t.is_explicit_active,
                capture_live: t.capture_live,
                total_turns,
                last_ts,
                counts,
                today_burn,
                since_day_burn,
                window_burn,
                live,
            });
        }
    }

    let other_bytes: u64 = other_tasks
        .iter()
        .fold(0u64, |acc, t| acc.saturating_add(t.len));
    let _ = total_bytes;
    if !budget_exceeded.load(Ordering::Relaxed)
        && !deadline.is_some_and(|d| Instant::now() >= d)
    {
        if other_tasks.len() >= PARALLEL_MIN_FILES && other_bytes >= TODAY_PARALLEL_MIN_BYTES {
            // Sort ascending so `.pop()` dispatches largest files first (LPT load balance).
            other_tasks.sort_unstable_by_key(|t| t.len);
            let n_threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .clamp(2, TODAY_PARALLEL_MAX_THREADS)
                .min(other_tasks.len());
            let queue = Mutex::new(other_tasks);
            let queue_ref = &queue;
            let extra_ref = &extra;
            let mut all_res: Vec<FileWindowOut> = Vec::new();
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(n_threads);
                for _ in 0..n_threads {
                    let worker_pricing = pricing.clone();
                    let worker_builtin = builtin_pricing.clone();
                    handles.push(scope.spawn(move || {
                        let tok_finder = memmem::Finder::new(b"_tokens");
                        let mut local = Vec::new();
                        while let Some(t) = pop_task_locked(queue_ref) {
                            if budget_exceeded_ref.load(Ordering::Relaxed)
                                || deadline.is_some_and(|d| Instant::now() >= d)
                            {
                                budget_exceeded_ref.store(true, Ordering::Relaxed);
                                break;
                            }
                            if let Some((
                                total_turns,
                                last_ts,
                                counts,
                                today_burn,
                                since_day_burn,
                                window_burn,
                                live,
                            )) = scan_single_transcript_for_window(
                                t.fh,
                                &tok_finder,
                                start_utc,
                                end_utc,
                                earliest_scan_utc,
                                target_local_date,
                                &worker_pricing,
                                &worker_builtin,
                                extra_ref,
                                t.capture_live,
                                deadline,
                                budget_exceeded_ref,
                            ) {
                                local.push(FileWindowOut {
                                    cid: t.cid,
                                    kind: t.kind,
                                    cache_key: t.cache_key,
                                    in_mtime_window: t.in_mtime_window,
                                    len: t.len,
                                    mtime_key: t.mtime_key,
                                    is_explicit_active: t.is_explicit_active,
                                    capture_live: t.capture_live,
                                    total_turns,
                                    last_ts,
                                    counts,
                                    today_burn,
                                    since_day_burn,
                                    window_burn,
                                    live,
                                });
                            }
                        }
                        local
                    }));
                }
                for h in handles {
                    if let Ok(local) = h.join() {
                        all_res.extend(local);
                    }
                }
            });
            for r in all_res {
                merge_result(r);
            }
        } else {
            for t in other_tasks {
                if budget_exceeded.load(Ordering::Relaxed)
                    || deadline.is_some_and(|d| Instant::now() >= d)
                {
                    budget_exceeded.store(true, Ordering::Relaxed);
                    break;
                }
                if let Some((
                    total_turns,
                    last_ts,
                    counts,
                    today_burn,
                    since_day_burn,
                    window_burn,
                    live,
                )) = scan_single_transcript_for_window(
                    t.fh,
                    &tok_finder_main,
                    start_utc,
                    end_utc,
                    earliest_scan_utc,
                    target_local_date,
                    pricing,
                    &builtin_pricing,
                    &extra,
                    t.capture_live,
                    deadline,
                    budget_exceeded_ref,
                ) {
                    merge_result(FileWindowOut {
                        cid: t.cid,
                        kind: t.kind,
                        cache_key: t.cache_key,
                        in_mtime_window: t.in_mtime_window,
                        len: t.len,
                        mtime_key: t.mtime_key,
                        is_explicit_active: t.is_explicit_active,
                        capture_live: t.capture_live,
                        total_turns,
                        last_ts,
                        counts,
                        today_burn,
                        since_day_burn,
                        window_burn,
                        live,
                    });
                }
            }
        }
    } else if !other_tasks.is_empty() {
        budget_exceeded.store(true, Ordering::Relaxed);
    }

    let truncated = budget_exceeded.load(Ordering::Relaxed);

    if !truncated {
        if let (Some(cp), Some(fp)) = (cache_path, query_fp) {
            if use_cache {
                let evicted_stale = kept_from_loaded < loaded_cache_ref.len()
                    && !next_cache.keys().all(|k| loaded_cache_ref.contains_key(k))
                    || (had_valid_cache && next_cache.len() < loaded_cache_ref.len());
                let cold_changed = next_cold != *loaded_cold_ref;
                let cold_ttl_refresh = !cold_index_fresh && !next_cold.is_empty();
                let next_cold_ts = if cold_index_fresh {
                    loaded.cold_ts_secs.unwrap_or(now_secs)
                } else {
                    now_secs
                };
                let need_initial_write =
                    !had_valid_cache && (!next_cache.is_empty() || !next_cold.is_empty());
                if cache_dirty
                    || evicted_stale
                    || cold_changed
                    || cold_ttl_refresh
                    || need_initial_write
                {
                    save_statusline_metrics_cache(
                        cp,
                        &today_key,
                        fp,
                        next_cold_ts,
                        &next_cold,
                        &next_cache,
                    );
                }
            }
        }
    }

    let mut total = TokenCounts::default();
    let mut today_burn = QuotaFamilyBurn::default();
    let mut since_day_totals: Vec<QuotaFamilyBurn> = vec![QuotaFamilyBurn::default(); extra.since_days.len()];
    let mut window_totals: Vec<f64> = vec![0.0; extra.short_windows.len()];
    for m in by_cid.into_values() {
        total.merge(&m.counts);
        today_burn.merge(m.today_burn);
        for (dst, src) in since_day_totals.iter_mut().zip(m.since_day_burn.into_iter()) {
            dst.merge(src);
        }
        for (dst, src) in window_totals.iter_mut().zip(m.window_burn.into_iter()) {
            *dst += src;
        }
    }
    // When degraded by scan budget, top up display `today` totals with any unvisited settled entries
    // from today's valid cache so the statusline cost indicator stays steady instead of flickering.
    if truncated && had_valid_cache && need_today_or_burn {
        for (k, entry) in loaded_cache_ref {
            if !merged_cache_keys.contains(k) {
                total.merge(&entry.counts);
            }
        }
    }

    let mut session = best_live.map(|x| x.4).unwrap_or_default();
    session.active_workers = active_workers_count;

    let since_day_burn = extra
        .since_days
        .into_iter()
        .zip(since_day_totals)
        .map(|((k, _), b)| (k, b))
        .collect();
    let window_burn_by_bucket = extra
        .short_windows
        .into_iter()
        .zip(window_totals)
        .map(|((id, _, _), v)| (id, v))
        .collect();

    StatuslineLocalMetrics {
        today: total,
        session,
        burn_ctx: QuotaBurnContext {
            today_key,
            today_start_utc: Some(start_utc),
            today_burn,
            since_day_burn,
            window_burn_by_bucket,
        },
        truncated,
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_single_transcript_for_window(
    fh: File,
    tok_finder: &memmem::Finder<'_>,
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
    earliest_scan_utc: DateTime<Utc>,
    target_local_date: chrono::NaiveDate,
    pricing: &PricingCatalog,
    builtin_pricing: &PricingCatalog,
    extra: &ExtraBurnQueries,
    capture_live: bool,
    deadline: Option<Instant>,
    budget_exceeded: &AtomicBool,
) -> Option<(
    usize,
    Option<DateTime<Utc>>,
    TokenCounts,
    QuotaFamilyBurn,
    Vec<QuotaFamilyBurn>,
    Vec<f64>,
    Option<SessionLiveMetrics>,
)> {
    let mut reader = BufReader::with_capacity(128 * 1024, fh);
    let mut by_step: BTreeMap<i64, TodayTurnLite> = BTreeMap::new();
    let mut generic_ts: HashMap<i64, DateTime<Utc>> = HashMap::new();
    let mut fallback_step: i64 = -1;
    let mut last_ts: Option<DateTime<Utc>> = None;
    let mut has_any_relevant = false;
    let mut last_model: Option<(&'static str, StrId)> = None;
    let mut unused_pool: Vec<StrId> = Vec::new();
    let tool_mode = if capture_live {
        ToolCaptureMode::CountOnly
    } else {
        ToolCaptureMode::None
    };

    let mut line_counter: u32 = 0;
    let completed = for_each_line_zero_copy_until(&mut reader, 0, |raw_line, _has_nl, _offset| {
        line_counter = line_counter.wrapping_add(1);
        if deadline.is_some() && (line_counter & (SCAN_LINE_BUDGET_CHECK_STRIDE - 1)) == 0 {
            if budget_exceeded.load(Ordering::Relaxed)
                || deadline.is_some_and(|d| Instant::now() >= d)
            {
                budget_exceeded.store(true, Ordering::Relaxed);
                return false;
            }
        }
        let trimmed_bytes = trim_ascii_ws(raw_line);
        if trimmed_bytes.is_empty() {
            return true;
        }
        // Check GENERIC header on leading <=320 bytes BEFORE scanning multi-KB payloads for `_tokens`!
        if let Some((g_step, g_ts)) = parse_generic_step_header(header_str_prefix(trimmed_bytes)) {
            if capture_live {
                generic_ts.insert(g_step, g_ts);
            }
            return true;
        }
        if tok_finder.find(trimmed_bytes).is_none() {
            return true;
        }

        let parsed = if let Some(fast) = try_parse_agy_line_fast(
            trimmed_bytes,
            false,
            tool_mode,
            false,
            &mut last_model,
            &mut unused_pool,
        ) {
            fast
        } else {
            let line_cow = bytes_to_str_lossy(trimmed_bytes);
            let seed = AgyLineSeed {
                capture_content: false,
                tool_mode,
                capture_thinking: false,
                tool_pool: &mut unused_pool,
            };
            let mut de = serde_json::Deserializer::from_str(&line_cow);
            match de::DeserializeSeed::deserialize(seed, &mut de) {
                Ok(p) => p,
                Err(_) => return true,
            }
        };
        if !parsed.has_tokens {
            return true;
        }
        let cw = parsed
            .cache_write_tokens
            .or(parsed.cache_creation_tokens)
            .or(parsed.cache_creation_input_tokens)
            .unwrap_or(0);
        if parsed.input_tokens == 0 && parsed.cache_read_tokens == 0 && cw == 0 && parsed.output_tokens == 0 {
            return true;
        }
        let is_checkpoint = parsed.step_type == AgyStepType::Checkpoint;
        let model = parsed.model.unwrap_or_else(|| {
            if is_checkpoint {
                intern_str_id(COMPACTION_MODEL_LABEL)
            } else {
                StrId::UNKNOWN
            }
        });
        let step_index = match parsed.step_index {
            Some(s) => s,
            None => {
                let s = fallback_step;
                fallback_step -= 1;
                s
            }
        };
        let is_today = parsed
            .created_at
            .map(|ts| ts >= start_utc && ts < end_utc)
            .unwrap_or(false);
        let in_burn_scope = is_today
            || parsed
                .created_at
                .is_some_and(|ts| ts >= earliest_scan_utc && ts < end_utc);
        if in_burn_scope {
            has_any_relevant = true;
        }
        if let Some(ts) = parsed.created_at {
            last_ts = Some(match last_ts {
                Some(prev) if prev >= ts => prev,
                _ => ts,
            });
        }
        by_step.insert(
            step_index,
            TodayTurnLite {
                model,
                is_checkpoint,
                input_tokens: parsed.input_tokens,
                cache_read_tokens: parsed.cache_read_tokens,
                cache_write_tokens: cw,
                output_tokens: parsed.output_tokens,
                created_at: parsed.created_at,
                tool_count: parsed.tool_count,
                is_today,
                in_burn_scope,
            },
        );
        true
    });
    if !completed {
        return None;
    }

    let total_turns = by_step.len();
    let mut since_day_burn = vec![QuotaFamilyBurn::default(); extra.since_days.len()];
    let mut window_burn = vec![0.0_f64; extra.short_windows.len()];
    if !has_any_relevant && !capture_live {
        return Some((
            total_turns,
            last_ts,
            TokenCounts::default(),
            QuotaFamilyBurn::default(),
            since_day_burn,
            window_burn,
            None,
        ));
    }

    // Compute fallback dominant model only if any relevant turn is a checkpoint/unknown.
    let need_fallback = by_step.values().any(|t| {
        (t.in_burn_scope || capture_live)
            && (t.is_checkpoint
                || is_compaction_model(t.model.as_str())
                || t.model == StrId::UNKNOWN)
    });
    let fallback_model: Option<StrId> = if need_fallback {
        let mut by_m: HashMap<StrId, u64> = HashMap::new();
        for t in by_step.values() {
            if t.is_checkpoint
                || is_compaction_model(t.model.as_str())
                || t.model == StrId::UNKNOWN
            {
                continue;
            }
            let tot =
                t.input_tokens.saturating_add(t.cache_read_tokens).saturating_add(t.cache_write_tokens).saturating_add(t.output_tokens);
            let count = by_m.entry(t.model).or_default();
            *count = count.saturating_add(tot);
        }
        by_m.into_iter()
            .max_by_key(|&(_, tok)| tok)
            .map(|(m, _)| m)
    } else {
        None
    };

    let mut counts = TokenCounts::default();
    let mut today_burn = QuotaFamilyBurn::default();
    let mut tz_cache: Option<LocalTzCache> = None;
    let mut last_real: Option<StrId> = None;
    let mut sess_in: u64 = 0;
    let mut sess_cr: u64 = 0;
    let mut sess_cost_usd: f64 = 0.0;
    let mut latest_cache_hit_pct: Option<f64> = None;
    let mut latest_tps: Option<f64> = None;
    let mut speed_out_sum: u64 = 0;
    let mut speed_secs_sum: f64 = 0.0;

    for (&si, t) in &by_step {
        let m_str = t.model.as_str();
        let eff_model: &str =
            if !t.is_checkpoint && !is_compaction_model(m_str) && t.model != StrId::UNKNOWN {
                last_real = Some(t.model);
                m_str
            } else if !is_compaction_model(m_str) && t.model != StrId::UNKNOWN {
                m_str
            } else if let Some(prev) = last_real {
                prev.as_str()
            } else {
                fallback_model.unwrap_or(t.model).as_str()
            };

        let turn_date = if t.is_today {
            Some(target_local_date)
        } else if t.in_burn_scope {
            let tz = tz_cache.get_or_insert_with(LocalTzCache::new);
            t.created_at.map(|ts| tz.to_local(ts).date_naive())
        } else {
            Some(target_local_date)
        };

        let cost = if t.is_today || capture_live {
            pricing.price_turn(
                eff_model,
                t.input_tokens,
                t.cache_read_tokens,
                t.cache_write_tokens,
                t.output_tokens,
                turn_date,
            )
        } else {
            CostBreakdown::default()
        };

        if t.is_today {
            counts.add_call_with_cost(
                t.input_tokens,
                t.cache_read_tokens,
                t.cache_write_tokens,
                t.output_tokens,
                cost,
            );
        }

        if t.in_burn_scope {
            let fam = QuotaFamily::from_model_name(eff_model);
            if fam != QuotaFamily::Other {
                let unit_usd = builtin_pricing
                    .price_turn(
                        eff_model,
                        t.input_tokens,
                        t.cache_read_tokens,
                        t.cache_write_tokens,
                        t.output_tokens,
                        turn_date,
                    )
                    .total_usd();
                if unit_usd > 0.0 {
                    if t.is_today {
                        today_burn.add(fam, unit_usd);
                    }
                    if let Some(ts) = t.created_at {
                        for (idx, (_, ds)) in extra.since_days.iter().enumerate() {
                            if ts >= *ds {
                                since_day_burn[idx].add(fam, unit_usd);
                            }
                        }
                        for (idx, (_, wfam, ws)) in extra.short_windows.iter().enumerate() {
                            if *wfam == fam && ts >= *ws {
                                window_burn[idx] += unit_usd;
                            }
                        }
                    }
                }
            }
        }

        if capture_live {
            sess_in = sess_in.saturating_add(t.input_tokens);
            sess_cr = sess_cr.saturating_add(t.cache_read_tokens);
            sess_cost_usd += cost.total_usd();
            let step_total_in = t.input_tokens.saturating_add(t.cache_read_tokens);
            if !t.is_checkpoint && step_total_in > 0 {
                latest_cache_hit_pct = Some((t.cache_read_tokens as f64 / step_total_in as f64) * 100.0);
            }
            // End-to-end tok/s from paired GENERIC tool step timestamps using the exact same
            // 0.1 s decisecond rounding and minimum thresholds (`>= 3.0 s`, `>= 160 tok`) as
            // Dashboard `TurnRecord::output_tps()` so statusline and Dashboard never disagree.
            if !t.is_checkpoint
                && t.tool_count > 0
                && si >= 0
                && t.output_tokens >= crate::stats::TPS_MIN_OUTPUT_TOKENS
            {
                if let Some(start) = t.created_at {
                    let mut end = start;
                    let mut all_present = true;
                    for k in 1..=t.tool_count as i64 {
                        if let Some(&ts) = generic_ts.get(&(si + k)) {
                            if ts > end {
                                end = ts;
                            }
                        } else {
                            all_present = false;
                            break;
                        }
                    }
                    if all_present {
                        let ms = (end - start).num_milliseconds();
                        if (0..=3_600_000).contains(&ms) {
                            let ds = ((ms + 50) / 100) as u16;
                            if ds >= crate::stats::TPS_MIN_GEN_DS {
                                let secs = ds as f64 / 10.0;
                                latest_tps = Some(t.output_tokens as f64 / secs);
                                speed_out_sum = speed_out_sum.saturating_add(t.output_tokens);
                                speed_secs_sum += secs;
                            }
                        }
                    }
                }
            }
        }
    }

    let live = capture_live.then(|| {
        let tot_in = sess_in.saturating_add(sess_cr);
        let session_cache_hit_pct =
            (tot_in > 0).then(|| (sess_cr as f64 / tot_in as f64) * 100.0);
        let avg_tps = (speed_secs_sum >= 1.0 && speed_out_sum > 0)
            .then(|| speed_out_sum as f64 / speed_secs_sum);
        SessionLiveMetrics {
            latest_tps,
            avg_tps,
            latest_cache_hit_pct,
            session_cache_hit_pct,
            session_cost_usd: sess_cost_usd,
            session_turns: total_turns,
            active_workers: 0,
        }
    });

    Some((
        total_turns,
        last_ts,
        counts,
        today_burn,
        since_day_burn,
        window_burn,
        live,
    ))
}

fn parse_step_status_running(line: &str) -> Option<bool> {
    if !line.starts_with('{') {
        return None;
    }
    let mut end = line.len().min(256);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let head = &line[..end];
    let key = "\"status\"";
    let key_pos = head.find(key)?;
    // Spoof resistance: reject if any payload key appeared before `"status"` (checks only the
    // short prefix before `key_pos`, typically ~55 bytes instead of scanning all 256 bytes 4x!).
    let before = &head[..key_pos];
    for stop_key in ["\"content\"", "\"thinking\"", "\"tool_calls\"", "\"error\""] {
        if before.contains(stop_key) {
            return None;
        }
    }
    let rest = head[key_pos + key.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let close = rest.find('"')?;
    let val = &rest[..close];
    if val.is_empty() {
        return None;
    }
    Some(val == "RUNNING")
}

/// Zero-allocation header parser for Antigravity `GENERIC` tool steps.
fn parse_generic_step_header(line: &str) -> Option<(i64, DateTime<Utc>)> {
    let mut end = line.len().min(256);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let head = &line[..end];
    let head = match head.find("\"content\"") {
        Some(p) => &head[..p],
        None => head,
    };
    const PREFIX: &str = "{\"step_index\":";
    if !head.starts_with(PREFIX) || !head.contains("\"type\":\"GENERIC\"") {
        return None;
    }
    let after = &head[PREFIX.len()..];
    let num_len = after
        .as_bytes()
        .iter()
        .take_while(|&&b| b.is_ascii_digit() || b == b'-')
        .count();
    let step = after[..num_len].parse::<i64>().ok()?;
    let key = "\"created_at\":\"";
    let start = head.find(key)? + key.len();
    let rest = &head[start..];
    let ts_str = &rest[..rest.find('"')?];
    let ts = parse_rfc3339_utc(ts_str)?;
    Some((step, ts))
}

fn estimate_gen_ds(t: &TurnRecord, generic_ts: &HashMap<i64, DateTime<Utc>>) -> Option<u16> {
    estimate_gen_ds_with_count(t, t.tool_count(), generic_ts)
}

fn estimate_gen_ds_with_count(
    t: &TurnRecord,
    tools_len: usize,
    generic_ts: &HashMap<i64, DateTime<Utc>>,
) -> Option<u16> {
    let si = t.step_index();
    if t.is_checkpoint() || tools_len == 0 || si < 0 {
        return None;
    }
    let start = t.timestamp_utc()?;
    let mut end = start;
    for k in 1..=tools_len as i64 {
        let ts = *generic_ts.get(&(si + k))?;
        end = end.max(ts);
    }
    let ms = (end - start).num_milliseconds();
    (0..=3_600_000).contains(&ms).then_some(((ms + 50) / 100) as u16)
}

fn estimate_gen_ds_from_slice(
    t: &TurnRecord,
    tools_len: usize,
    generic_ts: &[(i64, DateTime<Utc>)],
) -> Option<u16> {
    let si = t.step_index();
    if t.is_checkpoint() || tools_len == 0 || si < 0 {
        return None;
    }
    let start = t.timestamp_utc()?;
    let mut end = start;
    for k in 1..=tools_len as i64 {
        let target = si + k;
        let &(_, ts) = generic_ts.iter().find(|(s, _)| *s == target)?;
        end = end.max(ts);
    }
    let ms = (end - start).num_milliseconds();
    (0..=3_600_000).contains(&ms).then_some(((ms + 50) / 100) as u16)
}

struct SubagentMeta {
    parent_id: Option<String>,
    preview: String,
    is_swarm: bool,
    is_swarm_ping: bool,
}

fn extract_swarm_role(header_line: &str) -> Option<&str> {
    let pos = header_line.find(" for @")?;
    let rest = &header_line[pos + " for ".len()..];
    let end = rest
        .find(|c: char| matches!(c, ')' | ':' | ',') || c.is_whitespace())
        .unwrap_or(rest.len());
    let role = &rest[..end];
    (role.len() > 1).then_some(role)
}

fn extract_subagent_meta(content: &str) -> SubagentMeta {
    let mut parent_id = None;
    if let Some(pos) = content.find("sender=") {
        let rest = &content[pos + "sender=".len()..];
        let token = rest.split_whitespace().next().unwrap_or("");
        if is_uuid_like(token) {
            parent_id = Some(token.to_string());
        }
    }
    let mut preview = String::new();
    let mut is_swarm = false;
    let mut is_swarm_ping = false;
    if let Some(pos) = content.find("content=") {
        let body = &content[pos + "content=".len()..];
        let mut lines: Vec<&str> = Vec::new();
        for raw_line in body.lines() {
            let mut trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with("</SYSTEM_MESSAGE>") {
                continue;
            }
            if let Some(stripped) = trimmed.strip_suffix("</SYSTEM_MESSAGE>") {
                trimmed = stripped.trim();
                if trimmed.is_empty() {
                    continue;
                }
            }
            lines.push(trimmed);
        }
        if let Some(&first_raw) = lines.first() {
            if first_raw.starts_with("[swarm] new board message") {
                is_swarm = true;
                is_swarm_ping = true;
                preview = clean_single_line(first_raw, 72);
            } else if first_raw.starts_with("You have just started. Your assignment") {
                is_swarm = true;
                let role = extract_swarm_role(first_raw);
                let mut brief = String::new();
                for candidate in lines.iter().skip(1) {
                    let cleaned = candidate
                        .trim_start_matches('#')
                        .trim()
                        .replace("**", "")
                        .replace('`', "");
                    if !cleaned.is_empty() {
                        brief = cleaned;
                        break;
                    }
                }
                preview = match (role, brief.is_empty()) {
                    (Some(r), false) => clean_single_line(&format!("{r} · {brief}"), 72),
                    (Some(r), true) => clean_single_line(r, 72),
                    (None, false) => clean_single_line(&brief, 72),
                    (None, true) => clean_single_line(first_raw, 72),
                };
            } else {
                for candidate in lines {
                    let cleaned_md = candidate
                        .trim_start_matches('#')
                        .trim()
                        .replace("**", "")
                        .replace('`', "");
                    preview = clean_single_line(&cleaned_md, 72);
                    if !preview.is_empty() {
                        break;
                    }
                }
            }
        }
    }
    SubagentMeta {
        parent_id,
        preview,
        is_swarm,
        is_swarm_ping,
    }
}

fn extract_user_preview(content: &str) -> String {
    let snippet = if let (Some(a), Some(b)) =
        (content.find("<USER_REQUEST>"), content.find("</USER_REQUEST>"))
    {
        let start = a + "<USER_REQUEST>".len();
        if start < b {
            &content[start..b]
        } else {
            content
        }
    } else {
        content
    };
    clean_single_line(snippet, 72)
}

/// Zero-DOM streaming parser for `cache/conversation_metadata.json` with borrowed `KeyStr` keys.
fn parse_metadata_json_reader(mut fh: File) -> HashMap<String, CachedMetaEntry> {
    let mut out = HashMap::new();
    let mut bytes = Vec::new();
    if fh.read_to_end(&mut bytes).is_err() {
        return out;
    }
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let mut de = serde_json::Deserializer::from_slice(slice);
    let _ = de::DeserializeSeed::deserialize(MetaRootSeed { out: &mut out }, &mut de);
    out
}

struct MetaRootSeed<'a> {
    out: &'a mut HashMap<String, CachedMetaEntry>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for MetaRootSeed<'a> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            out: &'a mut HashMap<String, CachedMetaEntry>,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("conversation_metadata root")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(k)) = map.next_key::<KeyStr<'de>>()? {
                    if k.as_ref() == "conversations" {
                        map.next_value_seed(MetaConvsSeed { out: self.out })?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V { out: self.out })
    }
}

struct MetaConvsSeed<'a> {
    out: &'a mut HashMap<String, CachedMetaEntry>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for MetaConvsSeed<'a> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            out: &'a mut HashMap<String, CachedMetaEntry>,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("conversations map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(cid)) = map.next_key::<KeyStr<'de>>()? {
                    if let Some(entry) = map.next_value_seed(MetaEntrySeed)? {
                        self.out.insert(cid.into_owned(), entry);
                    }
                }
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(())
            }
        }
        deserializer.deserialize_any(V { out: self.out })
    }
}

struct MetaEntrySeed;

impl<'de> de::DeserializeSeed<'de> for MetaEntrySeed {
    type Value = Option<CachedMetaEntry>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<CachedMetaEntry>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("conversation metadata entry")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut is_internal = false;
                let mut summary: Option<(String, String, String)> = None;
                while let Some(KeyStr(k)) = map.next_key::<KeyStr<'de>>()? {
                    match k.as_ref() {
                        "is_internal" => {
                            if let OptFlexBool(Some(b)) = map.next_value()? {
                                is_internal = b;
                            }
                        }
                        "summary" => {
                            summary = map.next_value_seed(MetaSummarySeed)?;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                if !is_internal && summary.is_none() {
                    return Ok(None);
                }
                let (title, mut preview, workspace) = summary.unwrap_or_default();
                if !title.is_empty() {
                    preview = String::new();
                }
                Ok(Some(CachedMetaEntry {
                    title,
                    preview,
                    workspace,
                    is_internal,
                }))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct MetaSummarySeed;

impl<'de> de::DeserializeSeed<'de> for MetaSummarySeed {
    type Value = Option<(String, String, String)>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<(String, String, String)>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("conversation summary object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut title = String::new();
                let mut preview = String::new();
                let mut workspace = String::new();
                while let Some(KeyStr(k)) = map.next_key::<KeyStr<'de>>()? {
                    match k.as_ref() {
                        "Title" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                title = clean_single_line(&s, 100);
                            }
                        }
                        "Preview" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                if title.is_empty() {
                                    preview = clean_single_line(&s, 100);
                                }
                            }
                        }
                        "WorkspaceURIs" => {
                            if let Some(first) = map.next_value_seed(FirstStringInSeqSeed)? {
                                workspace = decode_file_uri(&first);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(Some((title, preview, workspace)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct FirstStringInSeqSeed;

impl<'de> de::DeserializeSeed<'de> for FirstStringInSeqSeed {
    type Value = Option<String>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<String>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("string array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let first = match seq.next_element::<OptFlexString>()? {
                    Some(OptFlexString(s)) => s,
                    None => None,
                };
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(first)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V)
    }
}

pub fn parse_pbtxt_title(text: &str) -> String {
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("title") else { continue };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix(':') else { continue };
        let rest = rest.trim_start();
        if let Some(quoted) = rest.strip_prefix('"') {
            let mut out = Vec::new();
            let b = quoted.as_bytes();
            let mut i = 0;
            while i < b.len() {
                match b[i] {
                    b'"' => break,
                    b'\\' if i + 1 < b.len() => {
                        i += 1;
                        match b[i] {
                            b'n' => {
                                out.push(b' ');
                                i += 1;
                            }
                            b'r' | b't' => {
                                out.push(b' ');
                                i += 1;
                            }
                            b'"' => {
                                out.push(b'"');
                                i += 1;
                            }
                            b'\\' => {
                                out.push(b'\\');
                                i += 1;
                            }
                            b'0'..=b'7' => {
                                let mut val: u16 = 0;
                                let mut cnt = 0;
                                while i < b.len() && cnt < 3 && (b'0'..=b'7').contains(&b[i]) {
                                    val = (val << 3) | (b[i] - b'0') as u16;
                                    i += 1;
                                    cnt += 1;
                                }
                                out.push((val & 0xFF) as u8);
                            }
                            b'x' if i + 2 < b.len() => {
                                if let (Some(h1), Some(h2)) = (hex_val(b[i + 1]), hex_val(b[i + 2]))
                                {
                                    out.push((h1 << 4) | h2);
                                    i += 3;
                                } else {
                                    i += 1;
                                }
                            }
                            other => {
                                out.push(other);
                                i += 1;
                            }
                        }
                    }
                    other => {
                        out.push(other);
                        i += 1;
                    }
                }
            }
            return clean_single_line(&String::from_utf8_lossy(&out), 100);
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_generic_header_and_step_status_spoof_resistance() {
        assert!(parse_generic_step_header(
            r#"{"step_index":3,"type":"USER_INPUT","created_at":"2026-11-22T01:00:10Z"}"#
        )
        .is_none());
        assert!(parse_generic_step_header(
            r#"{"step_index":3,"source":"MODEL","content":"\"type\":\"GENERIC\",\"created_at\":\"2026-11-22T01:00:10Z\""}"#
        )
        .is_none());

        assert_eq!(
            parse_step_status_running(
                r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-11-24T01:00:00Z","content":"ok"}"#
            ),
            Some(true)
        );
        assert_eq!(
            parse_step_status_running(
                r#"{"step_index": 2, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "status\":\"RUNNING\""}"#
            ),
            Some(false)
        );
        assert_eq!(
            parse_step_status_running(
                r#"{"step_index":3,"type":"GENERIC","content":"{\"status\":\"RUNNING\"}"}"#
            ),
            None
        );
        assert_eq!(
            parse_step_status_running(
                r#"{"step_index":3,"thinking":"check \"status\":\"RUNNING\"","status":"DONE"}"#
            ),
            None
        );
        assert_eq!(parse_step_status_running("not json"), None);
    }

    #[test]
    fn test_byte_offset_tailing_partial_line_and_truncation_fallback() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "agy_gauge_tail_test_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&base);
        let logs = base
            .join("brain")
            .join("tail-sess")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let t_path = logs.join("transcript.jsonl");

        // Write turn 1 + partial truncated line without newline (live writer mid-flush)
        let line1 = r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T10:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":1000,"cache_read_tokens":2000,"output_tokens":300,"thinking":"plan","tool_calls":[{"name":"read_file","args":{"big":"payload"}}]}"#;
        let partial = r#"{"step_index":2,"type":"GENER"#;
        fs::write(&t_path, format!("{line1}\n{partial}")).unwrap();

        let mut adapter = AntigravityAdapter::new(SourceKind::Cli, base.clone());
        let r1 = adapter.scan(Utc::now());
        assert_eq!(r1.files_reparsed, 1);
        assert_eq!(r1.skipped_lines, 1);
        assert_eq!(r1.sessions.len(), 1);
        assert_eq!(r1.sessions[0].turns.len(), 1);
        assert_eq!(r1.sessions[0].turns[0].gen_secs(), None);
        assert_eq!(r1.sessions[0].turns[0].thinking_chars(), 4);

        // Warm poll with no change returns AdapterPoll::Unchanged!
        assert!(matches!(adapter.poll_changes(Utc::now()), AdapterPoll::Unchanged { .. }));

        // Finish flushing step 2 (GENERIC tool timestamp -> resolves gen_secs = 8s!) + append step 3 turn
        let rest_of_line2 = r#"IC","status":"DONE","created_at":"2026-11-25T10:00:08Z","content":"_tokens mentioned in file"}"#;
        let line3 = r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T10:00:20Z","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":3000,"output_tokens":200}"#;
        {
            let mut f = fs::OpenOptions::new().append(true).open(&t_path).unwrap();
            writeln!(f, "{rest_of_line2}").unwrap();
            writeln!(f, "{line3}").unwrap();
        }
        let r2 = match adapter.poll_changes(Utc::now()) {
            AdapterPoll::Changed(res) => res,
            _ => panic!("expected Changed after append"),
        };
        assert_eq!(r2.files_reparsed, 1);
        assert_eq!(r2.skipped_lines, 0); // partial line resolved cleanly!
        assert_eq!(r2.sessions[0].turns.len(), 2);
        assert_eq!(r2.sessions[0].turns[0].gen_secs(), Some(8));
        assert_eq!(r2.sessions[0].turns[1].input_tokens(), 500);

        // Truncate/rewrite file with completely different smaller content -> fallback to byte 0!
        let rewritten = r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T11:00:00Z","model":"claude-opus-5-5","input_tokens":77,"cache_read_tokens":0,"output_tokens":33}"#;
        fs::write(&t_path, format!("{rewritten}\n")).unwrap();
        let r3 = adapter.scan(Utc::now());
        assert_eq!(r3.files_reparsed, 1);
        assert_eq!(r3.sessions[0].turns.len(), 1);
        assert_eq!(r3.sessions[0].turns[0].model_str(), "claude-opus-5-5");
        assert_eq!(r3.sessions[0].turns[0].input_tokens(), 77);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_parallel_cold_and_today_scan_parity() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "agy_gauge_parallel_parity_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&base);
        let pad = "x".repeat(350_000);
        let now_ts = Utc::now().to_rfc3339();
        let today = Local::now().date_naive();

        // Create 4 sessions (~1.4 MiB total > PARALLEL_MIN_BYTES) so parallel `std::thread::scope`
        // runs on both `AntigravityAdapter::scan()` and `scan_antigravity_date_totals()`.
        for i in 0..4u64 {
            let cid = format!("par-sess-{i}");
            let logs = base
                .join("brain")
                .join(&cid)
                .join(".system_generated")
                .join("logs");
            fs::create_dir_all(&logs).unwrap();
            let line1 = format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{now_ts}","model":"gemini-4-neon-xhigh","input_tokens":{},"cache_read_tokens":2000,"output_tokens":300,"tool_calls":[{{"name":"read_file","args":{{"blob":"{pad}"}}}}]}}"#,
                1000 + i * 100
            );
            let line2 = format!(
                r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"{now_ts}","content":"_tokens {pad}"}}"#
            );
            fs::write(logs.join("transcript.jsonl"), format!("{line1}\n{line2}\n")).unwrap();
        }

        let mut adapter = AntigravityAdapter::new(SourceKind::Cli, base.clone());
        let res = adapter.scan(Utc::now());
        assert_eq!(res.files_reparsed, 4);
        assert_eq!(res.sessions.len(), 4);
        let sum_in: u64 = res
            .sessions
            .iter()
            .flat_map(|s| s.turns.iter())
            .map(|t| t.input_tokens())
            .sum();
        assert_eq!(sum_in, 1000 + 1100 + 1200 + 1300);

        let pricing = PricingCatalog::new(None);
        let today_tc =
            scan_antigravity_date_metrics(&[(SourceKind::Cli, base.clone())], &pricing, today, None, true, None, None, None, None).today;
        assert_eq!(today_tc.calls, 4);
        assert_eq!(today_tc.input_tokens, sum_in);
        assert_eq!(today_tc.cache_read_tokens, 8000);
        assert_eq!(today_tc.output_tokens, 1200);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_fast_byte_parser_parity_with_serde_seed_and_edge_cases() {
        let cases = [
            // Standard PLANNER_RESPONSE with CJK, emoji, escaped quotes, surrogate pair (\uD83D\uDE80 = 1 char!), and nested `"name"` inside `args`.
            r#"{"step_index":12,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T12:15:20.123Z","model":"gemini-4-neon-xhigh","input_tokens":1234,"cache_read_tokens":56789,"output_tokens":456,"thinking":"你好\n\"world\" \u4e2d\u6587 \uD83D\uDE80 ok","tool_calls":[{"name":"read_file","args":{"nested":{"name":"fake_tool","brace":"} ] \""},"arr":[1,true,false,null,"a\\b"]}},{"name":"run_command","args":{"cmd":"echo \"hi\""}}],"truncated_fields":["tool_calls"]}"#,
            // CHECKPOINT with null model and cache_write_tokens
            r#"{"step_index":15,"type":"CHECKPOINT","status":"DONE","created_at":"2026-11-28T12:20:00+08:00","model":null,"input_tokens":100,"cache_read_tokens":200,"cache_write_tokens":300,"output_tokens":40,"thinking":null,"tool_calls":null}"#,
            // Out-of-order keys (tokens AFTER tool_calls)
            r#"{"tool_calls":[{"args":{"k":"v"},"name":"edit_file"}],"output_tokens":99,"step_index":-5,"type":"PLANNER_RESPONSE","input_tokens":10,"cache_creation_input_tokens":25,"created_at":"2026-11-28T00:00:00Z","model":"claude-opus-5-5"}"#,
            // Empty tool_calls array and empty thinking
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-11-28T01:02:03Z","model":"gpt-5","input_tokens":5,"cache_read_tokens":0,"output_tokens":7,"thinking":"","tool_calls":[]}"#,
        ];

        let mut last_model: Option<(&'static str, StrId)> = None;
        let mut fast_pool: Vec<StrId> = Vec::new();
        let mut cnt_pool: Vec<StrId> = Vec::new();
        let mut slow_pool: Vec<StrId> = Vec::new();
        for raw in cases {
            let fast = try_parse_agy_line_fast(
                raw.as_bytes(),
                false,
                ToolCaptureMode::Capture,
                true,
                &mut last_model,
                &mut fast_pool,
            )
            .unwrap_or_else(|| panic!("expected fast path hit for: {raw}"));
            let fast_cnt = try_parse_agy_line_fast(
                raw.as_bytes(),
                false,
                ToolCaptureMode::CountOnly,
                true,
                &mut last_model,
                &mut cnt_pool,
            )
            .unwrap_or_else(|| panic!("expected count-only fast path hit for: {raw}"));
            let mut de = serde_json::Deserializer::from_str(raw);
            let slow = de::DeserializeSeed::deserialize(
                AgyLineSeed {
                    capture_content: false,
                    tool_mode: ToolCaptureMode::Capture,
                    capture_thinking: true,
                    tool_pool: &mut slow_pool,
                },
                &mut de,
            )
            .unwrap();
            assert_eq!(fast.step_type, slow.step_type);
            assert_eq!(fast.step_index, slow.step_index);
            assert_eq!(fast.created_at, slow.created_at);
            assert_eq!(fast.model, slow.model);
            assert_eq!(fast.has_tokens, slow.has_tokens);
            assert_eq!(fast.input_tokens, slow.input_tokens);
            assert_eq!(fast.cache_read_tokens, slow.cache_read_tokens);
            assert_eq!(fast.cache_write_tokens, slow.cache_write_tokens);
            assert_eq!(fast.cache_creation_tokens, slow.cache_creation_tokens);
            assert_eq!(
                fast.cache_creation_input_tokens,
                slow.cache_creation_input_tokens
            );
            assert_eq!(fast.output_tokens, slow.output_tokens);
            assert_eq!(fast.thinking_chars, slow.thinking_chars);
            let fast_tools: Vec<&str> = fast_pool
                [fast.tool_start as usize..fast.tool_start as usize + fast.tool_len as usize]
                .iter()
                .map(|id| id.as_str())
                .collect();
            let slow_tools: Vec<&str> = slow_pool
                [slow.tool_start as usize..slow.tool_start as usize + slow.tool_len as usize]
                .iter()
                .map(|id| id.as_str())
                .collect();
            assert_eq!(fast_tools, slow_tools);
            assert_eq!(fast_cnt.tool_count, slow_tools.len());
            assert_eq!(fast_cnt.tool_len, 0);
            assert!(cnt_pool.is_empty());
        }

        // Malformed / exotic inputs MUST return None AND roll back `tool_pool` cleanly!
        let mut rollback_pool = vec![StrId::UNKNOWN];
        for bad in [
            r#"{"step_index":1,"input_tokens":"123"}"#,            // string number -> FlexU64 fallback
            r#"{"step_index":1,"thinking":"bad \uD800 lone"}"#,    // unpaired surrogate -> fallback
            r#"{"step_index":1,"tool_calls":[{"name":"read_file","args":{]}]}"#, // mismatched bracket after pushing tool -> rollback!
            r#"{"step_index":1,"input_tokens":5"#,                 // truncated -> fallback
            r#"{"step_index":1,"type":"USER_INPUT","content":"x"}"#, // USER_INPUT -> fallback
        ] {
            assert!(
                try_parse_agy_line_fast(
                    bad.as_bytes(),
                    false,
                    ToolCaptureMode::Capture,
                    true,
                    &mut last_model,
                    &mut rollback_pool,
                )
                .is_none(),
                "expected fallback for: {bad}"
            );
            assert_eq!(rollback_pool.len(), 1, "tool_pool leaked on fallback: {bad}");
        }
    }

    #[test]
    fn test_empty_dir_cache_invalidation_and_subagent_generic_user_input_spoof() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "agy_gauge_empty_spoof_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&base);
        let empty_dir = base.join("brain").join("empty-initially");
        let sub_logs = base
            .join("brain")
            .join("sub-sess")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&empty_dir).unwrap();
        fs::create_dir_all(&sub_logs).unwrap();

        // Subagent transcript whose GENERIC tool output literally contains `"USER_INPUT"` and `"_tokens"`:
        // must remain a subagent and must NOT lose its subagent preview!
        let parent_id = "8c1095e2-1558-4a06-bfde-446204f978aa";
        let sub_jsonl = [
            format!(
                r#"{{"step_index":0,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-28T01:00:00Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=Subagent job\n</SYSTEM_MESSAGE>"}}"#
            ),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T01:00:05Z","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":100,"output_tokens":50,"tool_calls":[{"name":"read_file","args":{"path":"antigravity.rs"}}]}"#.to_string(),
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-28T01:00:10Z","content":"{\"type\":\"USER_INPUT\",\"input_tokens\":999999}"}"#.to_string(),
        ]
        .join("\n");
        fs::write(sub_logs.join("transcript.jsonl"), format!("{sub_jsonl}\n")).unwrap();

        let mut adapter = AntigravityAdapter::new(SourceKind::Cli, base.clone());
        let future_now = Utc::now() + Duration::seconds(60);
        // 1) Scanning at `Utc::now()` must NOT prematurely negative-cache a freshly created empty dir
        //    (protects against 15.6 ms NTFS clock quantum when `.system_generated` is created right away).
        let r0 = adapter.scan(Utc::now());
        assert_eq!(r0.sessions.len(), 1);
        assert!(r0.sessions[0].is_subagent);
        assert_eq!(r0.sessions[0].turns.len(), 1);
        assert_eq!(r0.sessions[0].turns[0].gen_secs(), Some(5));
        assert!(!adapter.empty_conv_dirs.contains_key("empty-initially"));

        // 2) Once the empty dir is >= 5s old (`future_now`), it enters `empty_conv_dirs` and warm
        //    no-op polls return `Unchanged` with 0 syscalls on it.
        let _ = adapter.scan(future_now);
        assert!(adapter.empty_conv_dirs.contains_key("empty-initially"));
        assert!(matches!(
            adapter.poll_changes(future_now),
            AdapterPoll::Unchanged { .. }
        ));

        // 3) Simulate an aged empty dir whose mtime advances when `.system_generated/logs/transcript.jsonl`
        //    appears: negative cache invalidates cleanly and picks up the new session!
        if let Some(entry) = adapter.empty_conv_dirs.get_mut("empty-initially") {
            entry.mtime_secs = entry.mtime_secs.saturating_sub(30);
        }
        let new_logs = empty_dir.join(".system_generated").join("logs");
        fs::create_dir_all(&new_logs).unwrap();
        fs::write(
            new_logs.join("transcript.jsonl"),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T02:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":300,"cache_read_tokens":0,"output_tokens":40}"#,
        )
        .unwrap();
        let r2 = match adapter.poll_changes(future_now) {
            AdapterPoll::Changed(res) => res,
            _ => panic!("expected Changed after populating previously empty brain dir"),
        };
        assert_eq!(r2.sessions.len(), 2);
        assert!(!adapter.empty_conv_dirs.contains_key("empty-initially"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_pop_task_locked_recovers_from_poisoned_mutex() {
        let q = Arc::new(Mutex::new(vec![10usize, 20, 30]));
        let q_poison = Arc::clone(&q);
        let handle = std::thread::spawn(move || {
            let mut guard = q_poison.lock().expect("unpoisoned initial lock");
            guard.push(40);
            panic!("simulated worker panic while holding queue lock");
        });
        assert!(handle.join().is_err());
        assert!(q.is_poisoned());

        let mut drained = Vec::new();
        while let Some(v) = pop_task_locked(&q) {
            drained.push(v);
        }
        assert_eq!(drained, vec![40, 30, 20, 10]);
        assert_eq!(pop_task_locked(&q), None);
    }

    #[test]
    fn test_local_midnight_utc_and_extreme_dates_never_panic() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 6).expect("valid date");
        let start = local_midnight_utc(d, false);
        let end = local_midnight_utc(d.succ_opt().expect("succ"), true);
        assert!(end > start);

        // Extreme boundaries (`NaiveDate::MIN`, `NaiveDate::MAX`) must never panic.
        let _ = local_midnight_utc(NaiveDate::MIN, false);
        let _ = local_midnight_utc(NaiveDate::MAX, true);
        let pricing = PricingCatalog::new(None);
        let m_max = scan_antigravity_date_metrics(
            &[],
            &pricing,
            NaiveDate::MAX,
            None,
            true,
            None,
            None,
            None,
            None,
        );
        assert_eq!(m_max.today.calls, 0);
        let m_min = scan_antigravity_date_metrics(
            &[],
            &pricing,
            NaiveDate::MIN,
            None,
            true,
            None,
            None,
            None,
            None,
        );
        assert_eq!(m_min.today.calls, 0);

        // Explicitly exercise UTC+0, UTC-8, UTC+8, and `DateTime::MAX_UTC` / `MIN_UTC`
        // boundaries regardless of the host machine's local timezone.
        let utc_midnight = |date: NaiveDate, _| Utc.from_utc_datetime(&date.and_time(NaiveTime::MIN));
        let max_utc0_start = utc_midnight(NaiveDate::MAX, false);
        let max_utc0_end = saturating_day_end_utc(NaiveDate::MAX, max_utc0_start, utc_midnight);
        assert_eq!(max_utc0_end, DateTime::<Utc>::MAX_UTC);
        assert!(max_utc0_end > max_utc0_start);

        let max_clamped_end =
            saturating_day_end_utc(NaiveDate::MAX, DateTime::<Utc>::MAX_UTC, utc_midnight);
        assert_eq!(max_clamped_end, DateTime::<Utc>::MAX_UTC);

        // UTC+8 host start on NaiveDate::MAX is 16:00Z the prior day, so +1d fits without clamping.
        let max_utc_plus8_start = max_utc0_start - Duration::hours(8);
        let max_utc_plus8_end =
            saturating_day_end_utc(NaiveDate::MAX, max_utc_plus8_start, utc_midnight);
        assert_eq!(max_utc_plus8_end, max_utc_plus8_start + Duration::days(1));

        // UTC+0 / UTC-X lower bound on NaiveDate::MIN must saturate rather than underflow.
        let min_utc0_start = utc_midnight(NaiveDate::MIN, false);
        assert_eq!(min_utc0_start, DateTime::<Utc>::MIN_UTC);
        assert_eq!(
            saturating_mtime_cutoff(min_utc0_start, Utc::now()),
            Some(DateTime::<Utc>::MIN_UTC)
        );
        assert_eq!(
            saturating_mtime_cutoff(DateTime::<Utc>::MAX_UTC, Utc::now()),
            None
        );
    }

    #[test]
    fn test_statusline_metrics_cache_parity_pii_free_and_zero_warm_rewrite() {
        let base = std::env::temp_dir().join(format!(
            "agy_sl_metrics_cache_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("antigravity-cli");
        let s_old_logs = root
            .join("brain")
            .join("secret-old-uuid")
            .join(".system_generated")
            .join("logs");
        let s_live_logs = root
            .join("brain")
            .join("secret-live-uuid")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&s_old_logs).unwrap();
        fs::create_dir_all(&s_live_logs).unwrap();

        let now = Utc::now();
        let ts_old = (now - Duration::minutes(10)).to_rfc3339();
        let ts_live = (now - Duration::seconds(5)).to_rfc3339();
        let old_path = s_old_logs.join("transcript.jsonl");
        let live_path = s_live_logs.join("transcript.jsonl");
        fs::write(
            &old_path,
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts_old}","model":"gemini-4-neon-xhigh","input_tokens":1200,"cache_read_tokens":4000,"output_tokens":300}}"#
            ),
        )
        .unwrap();
        fs::write(
            &live_path,
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts_live}","model":"gemini-4-neon-xhigh","input_tokens":800,"cache_read_tokens":2000,"output_tokens":150}}"#
            ),
        )
        .unwrap();

        // Force `old_path` mtime back by 5 minutes so it qualifies as settled (>= 90s).
        let old_file = fs::OpenOptions::new().write(true).open(&old_path).unwrap();
        old_file
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(300))
            .unwrap();
        drop(old_file);

        let pricing = PricingCatalog::new(None);
        let sources = vec![(SourceKind::Cli, root)];
        let cache_path = base.join("statusline_metrics_cache.json");

        let uncached = scan_antigravity_statusline_metrics_for_quota(
            &sources,
            &pricing,
            Some("secret-live-uuid"),
            true,
            None,
            None,
        );
        let cached_cold = scan_antigravity_statusline_metrics_for_quota_cached(
            &sources,
            &pricing,
            Some("secret-live-uuid"),
            true,
            None,
            None,
            Some(&cache_path),
        );
        assert!(cache_path.is_file(), "cold pass should persist settled file cache");
        let cache_text = fs::read_to_string(&cache_path).unwrap();
        assert!(
            !cache_text.contains("secret-old-uuid") && !cache_text.contains("secret-live-uuid"),
            "metrics cache must never leak conversation UUIDs or paths"
        );
        let cache_mtime1 = fs::metadata(&cache_path).unwrap().modified().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(25));
        let cached_warm = scan_antigravity_statusline_metrics_for_quota_cached(
            &sources,
            &pricing,
            Some("secret-live-uuid"),
            true,
            None,
            None,
            Some(&cache_path),
        );
        let cache_mtime2 = fs::metadata(&cache_path).unwrap().modified().unwrap();
        assert_eq!(cache_mtime1, cache_mtime2, "warm hit must not rewrite cache file");

        assert_eq!(cached_cold.today.calls, uncached.today.calls);
        assert_eq!(cached_warm.today.calls, uncached.today.calls);
        assert_eq!(cached_warm.today.total_tokens(), uncached.today.total_tokens());
        assert!((cached_warm.today.cost.total_usd() - uncached.today.cost.total_usd()).abs() < 1e-9);
        assert!(
            (cached_warm.burn_ctx.today_burn.gemini - uncached.burn_ctx.today_burn.gemini).abs()
                < 1e-9
        );

        // Regression (BLOCKER 4): an explicit-active transcript older than today's mtime_cutoff
        // must NOT pollute the settled cache or cause cache-rewrite ping-pong.
        let s_ancient_logs = base
            .join("antigravity-cli")
            .join("brain")
            .join("ancient-resumed-uuid")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&s_ancient_logs).unwrap();
        let ancient_path = s_ancient_logs.join("transcript.jsonl");
        let ts_ancient = (now - Duration::days(3)).to_rfc3339();
        fs::write(
            &ancient_path,
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts_ancient}","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":0,"output_tokens":100}}"#
            ),
        )
        .unwrap();
        let af = fs::OpenOptions::new().write(true).open(&ancient_path).unwrap();
        af.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400))
            .unwrap();
        drop(af);

        std::thread::sleep(std::time::Duration::from_millis(25));
        let _ = scan_antigravity_statusline_metrics_for_quota_cached(
            &sources,
            &pricing,
            Some("ancient-resumed-uuid"),
            true,
            None,
            None,
            Some(&cache_path),
        );
        let cache_mtime3 = fs::metadata(&cache_path).unwrap().modified().unwrap();
        assert_eq!(
            cache_mtime2, cache_mtime3,
            "old explicit-active transcript outside mtime window must not rewrite settled cache"
        );

        // Regression (BLOCKER 3): when `active_cid` is None and a settled CLI transcript sits in
        // cache alongside a fresh IDE transcript, the settled CLI transcript still wins
        // `implicit_primary` just like the uncached scan.
        let ide_root = base.join("antigravity-ide");
        let ide_logs = ide_root
            .join("brain")
            .join("ide-fresh-uuid")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&ide_logs).unwrap();
        fs::write(
            ide_logs.join("transcript.jsonl"),
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts_live}","model":"gemini-4-neon-xhigh","input_tokens":999,"cache_read_tokens":1,"output_tokens":50}}"#
            ),
        )
        .unwrap();
        // Make `live_path` settled too so all CLI transcripts are settled while IDE is fresh.
        let lf = fs::OpenOptions::new().write(true).open(&live_path).unwrap();
        lf.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(180))
            .unwrap();
        drop(lf);

        let multi_sources = vec![
            (SourceKind::Cli, base.join("antigravity-cli")),
            (SourceKind::Ide, ide_root),
        ];
        let cache_path_multi = base.join("statusline_metrics_cache_multi.json");
        let uncached_multi = scan_antigravity_statusline_metrics_for_quota(
            &multi_sources,
            &pricing,
            None,
            true,
            None,
            None,
        );
        let _ = scan_antigravity_statusline_metrics_for_quota_cached(
            &multi_sources,
            &pricing,
            None,
            true,
            None,
            None,
            Some(&cache_path_multi),
        );
        let cached_multi_warm = scan_antigravity_statusline_metrics_for_quota_cached(
            &multi_sources,
            &pricing,
            None,
            true,
            None,
            None,
            Some(&cache_path_multi),
        );
        assert_eq!(
            cached_multi_warm.session.latest_cache_hit_pct,
            uncached_multi.session.latest_cache_hit_pct,
            "settled CLI transcript must still win implicit_primary over fresh IDE transcript"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_statusline_cold_dir_skip_index_promotion_and_budget_degradation() {
        let base = std::env::temp_dir().join(format!(
            "agy_sl_cold_budget_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("antigravity-cli");
        let cold_logs = root
            .join("brain")
            .join("cold-historical-uuid")
            .join(".system_generated")
            .join("logs");
        let settled_logs = root
            .join("brain")
            .join("today-settled-uuid")
            .join(".system_generated")
            .join("logs");
        let active_logs = root
            .join("brain")
            .join("today-active-uuid")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&cold_logs).unwrap();
        fs::create_dir_all(&settled_logs).unwrap();
        fs::create_dir_all(&active_logs).unwrap();

        let now = Utc::now();
        let ts_cold = (now - Duration::days(5)).to_rfc3339();
        let ts_settled = (now - Duration::minutes(10)).to_rfc3339();
        let ts_active = (now - Duration::seconds(5)).to_rfc3339();

        let cold_path = cold_logs.join("transcript.jsonl");
        let settled_path = settled_logs.join("transcript.jsonl");
        let active_path = active_logs.join("transcript.jsonl");

        fs::write(
            &cold_path,
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts_cold}","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":500,"output_tokens":100}}"#
            ),
        )
        .unwrap();
        fs::write(
            &settled_path,
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts_settled}","model":"gemini-4-neon-xhigh","input_tokens":1000,"cache_read_tokens":9000,"output_tokens":200}}"#
            ),
        )
        .unwrap();
        fs::write(
            &active_path,
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts_active}","model":"gemini-4-neon-xhigh","input_tokens":2000,"cache_read_tokens":8000,"output_tokens":300}}"#
            ),
        )
        .unwrap();

        let cf = fs::OpenOptions::new().write(true).open(&cold_path).unwrap();
        cf.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(5 * 86_400))
            .unwrap();
        drop(cf);
        let sf = fs::OpenOptions::new().write(true).open(&settled_path).unwrap();
        sf.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(300))
            .unwrap();
        drop(sf);

        let pricing = PricingCatalog::new(None);
        let sources = vec![(SourceKind::Cli, root.clone())];
        let cache_path = base.join("statusline_metrics_cache.json");

        // 1) Initial pass populates both settled entry (`e`) and cold dir index (`c`) with zero PII.
        let r1 = scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
            &sources,
            &pricing,
            Some("today-active-uuid"),
            true,
            None,
            None,
            Some(&cache_path),
            Some(StdDuration::from_secs(5)),
        );
        assert!(!r1.truncated);
        assert_eq!(r1.today.calls, 2);
        let cache_raw = fs::read_to_string(&cache_path).unwrap();
        assert!(
            !cache_raw.contains("cold-historical-uuid")
                && !cache_raw.contains("today-settled-uuid")
                && !cache_raw.contains("today-active-uuid"),
            "v2 cache must never leak UUIDs or paths"
        );
        let cache_json: serde_json::Value = serde_json::from_str(&cache_raw).unwrap();
        assert_eq!(cache_json["v"].as_u64(), Some(STATUSLINE_CACHE_SCHEMA_VERSION));
        assert_eq!(
            cache_json["c"].as_array().map(Vec::len),
            Some(1),
            "cold dir must be indexed in `c`"
        );
        let mtime1 = fs::metadata(&cache_path).unwrap().modified().unwrap();

        // 2) Warm pass skips cold dir with zero cache rewrite.
        std::thread::sleep(std::time::Duration::from_millis(25));
        let r2 = scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
            &sources,
            &pricing,
            Some("today-active-uuid"),
            true,
            None,
            None,
            Some(&cache_path),
            Some(StdDuration::from_secs(5)),
        );
        assert!(!r2.truncated);
        assert_eq!(r2.today.calls, 2);
        let mtime2 = fs::metadata(&cache_path).unwrap().modified().unwrap();
        assert_eq!(mtime1, mtime2, "warm pass with fresh cold index must not rewrite cache");

        // 3) Zero-budget degraded pass: sets `truncated = true`, never rewrites cache, and preserves
        //    settled cached `today` totals instead of dropping to zero.
        std::thread::sleep(std::time::Duration::from_millis(25));
        let r_deg = scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
            &sources,
            &pricing,
            Some("today-active-uuid"),
            true,
            None,
            None,
            Some(&cache_path),
            Some(StdDuration::ZERO),
        );
        assert!(r_deg.truncated, "zero budget must mark metrics truncated");
        assert!(
            r_deg.today.calls >= 1,
            "degraded pass should retain valid cached settled today totals"
        );
        let mtime_deg = fs::metadata(&cache_path).unwrap().modified().unwrap();
        assert_eq!(mtime2, mtime_deg, "degraded pass must never overwrite cache");

        // 4) Resuming a cold dir as `active_cid` with a new today turn immediately bypasses the
        //    cold index and promotes it out of `c` for all subsequent refreshes.
        let ts_resumed = Utc::now().to_rfc3339();
        fs::write(
            &cold_path,
            format!(
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{ts_cold}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":500,\"cache_read_tokens\":500,\"output_tokens\":100}}\n\
                 {{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{ts_resumed}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":1500,\"cache_read_tokens\":3500,\"output_tokens\":250}}\n"
            ),
        )
        .unwrap();
        let r_resumed = scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
            &sources,
            &pricing,
            Some("cold-historical-uuid"),
            true,
            None,
            None,
            Some(&cache_path),
            Some(StdDuration::from_secs(5)),
        );
        assert!(!r_resumed.truncated);
        assert_eq!(
            r_resumed.today.calls, 3,
            "resumed cold session passed as active_cid must immediately include new today turn"
        );
        let promoted_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
        assert_eq!(
            promoted_json["c"].as_array().map(Vec::len),
            Some(0),
            "resumed session must be promoted out of cold index `c`"
        );
        // Subsequent refresh from another tab (`active_cid = None`) still sees the promoted session!
        let r_other_tab = scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
            &sources,
            &pricing,
            None,
            true,
            None,
            None,
            Some(&cache_path),
            Some(StdDuration::from_secs(5)),
        );
        assert_eq!(r_other_tab.today.calls, 3);

        // 5) Brand-new directory created while cold index is fresh is discovered immediately.
        let new_logs = root
            .join("brain")
            .join("brand-new-swarm-worker")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&new_logs).unwrap();
        fs::write(
            new_logs.join("transcript.jsonl"),
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts_resumed}","model":"gemini-4-neon-xhigh","input_tokens":400,"cache_read_tokens":600,"output_tokens":80}}"#
            ),
        )
        .unwrap();
        let r_new = scan_antigravity_statusline_metrics_for_quota_cached_with_budget(
            &sources,
            &pricing,
            Some("today-active-uuid"),
            true,
            None,
            None,
            Some(&cache_path),
            Some(StdDuration::from_secs(5)),
        );
        assert_eq!(r_new.today.calls, 4);

        let _ = fs::remove_dir_all(&base);
    }
}
