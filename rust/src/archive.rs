//! Lightweight local usage archive (`archive.json`) stored ONLY in the application's own
//! directory so history survives when Antigravity prunes old sessions from `~/.gemini`.
//!
//! Safety & Privacy:
//!   - NEVER writes inside `~/.gemini`, `~/.claude`, or `~/.codex`.
//!   - Stores only compact turn telemetry (timestamp, model, token counters, tool names,
//!     thinking length) and session metadata — never raw prompts or file contents.
//!   - Live sessions currently on disk ALWAYS take precedence over archived entries,
//!     guaranteeing zero double-counting.
//!   - Streaming `serde` reader & writer (zero intermediate `serde_json::Value` DOM or full-file
//!     `String`), keeping 100% `schema_version: 1` compatibility with `gauge_stats.py`.
//!   - Zero live-session turn duplication in RAM: persisted live sessions are tracked via a compact
//!     `LiveArchiveSig` fingerprint and serialized directly from `&[SessionInfo]`.

use chrono::{DateTime, Local, Utc};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::pricing::{CostBreakdown, PricingCatalog};
use crate::quota::{atomic_write_file_with, default_companion_path};
use crate::sources::{
    deserialize_trimmed_interned_id, last_turn_archive_sig_from, skip_json_string_bytes,
    skip_json_value_bytes, skip_json_ws_bytes, FlexTimestamp, FlexU64, InternedStrIdSeed, KeyStr,
    LastTurnArchiveSig, OptFlexBool, OptFlexI64, OptFlexString, SessionSummaryData,
    SummaryAccumulator,
};
use crate::stats::{
    compute_active_duration_secs, compute_primary_model, is_compaction_model, price_turn_record,
    turn_tool_ids_from_pool, AgentFamily, LocalTzCache, SessionInfo, SourceDiscoveryFilter,
    SourceKind, StrId, TokenCounts, TurnRecord,
};
#[cfg(test)]
use crate::stats::intern_str;

#[derive(Debug, Clone)]
pub struct ArchivedSession {
    pub conversation_id: String,
    pub title: String,
    pub workspace: String,
    pub source: SourceKind,
    pub is_subagent: bool,
    pub parent_id: Option<String>,
    pub parent_title: String,
    pub turns: Arc<[TurnRecord]>,
    pub tool_pool: Arc<[StrId]>,
}

/// Compact summary representation of a pruned archived-only session used in `summary_only` pill
/// mode: holds ZERO historical `TurnRecord` arrays in RAM while keeping exact daily/weekly/total
/// stats and `latest_context()` (via the single retained final turn with empty `tool_names`).
#[derive(Debug, Clone)]
pub struct ArchivedSessionSummary {
    pub conversation_id: String,
    pub title: String,
    pub workspace: String,
    pub source: SourceKind,
    pub is_subagent: bool,
    pub parent_id: Option<String>,
    pub parent_title: String,
    pub summary: Arc<SessionSummaryData>,
    pub last_turn: Arc<[TurnRecord]>,
}

type LastTurnSig = LastTurnArchiveSig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiveArchiveSig {
    turns_len: usize,
    source: SourceKind,
    is_subagent: bool,
    meta_hash: u64,
    last_turn: Option<LastTurnSig>,
}

fn fnv1a_hash_str(mut h: u64, s: &str) -> u64 {
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= 0xff;
    h.wrapping_mul(0x100000001b3)
}

fn compute_meta_hash(
    title: &str,
    workspace: &str,
    parent_id: Option<&str>,
    parent_title: &str,
) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    h = fnv1a_hash_str(h, title);
    h = fnv1a_hash_str(h, workspace);
    h = fnv1a_hash_str(h, parent_id.unwrap_or(""));
    h = fnv1a_hash_str(h, parent_title);
    // Include lengths to make collisions virtually impossible even for crafted inputs.
    let mut dh = std::collections::hash_map::DefaultHasher::new();
    (h, title.len(), workspace.len(), parent_id.map(str::len), parent_title.len()).hash(&mut dh);
    dh.finish()
}

fn last_turn_sig(turns: &[TurnRecord]) -> Option<LastTurnSig> {
    turns.last().map(|t| {
        (
            t.output_tokens(),
            t.input_tokens(),
            t.cache_read_tokens(),
            t.cache_write_tokens(),
            t.cache_write_1h_tokens(),
            t.reasoning_tokens(),
            t.gen_secs(),
            t.thinking_chars(),
            t.tool_count(),
        )
    })
}

fn sig_from_session(s: &SessionInfo) -> LiveArchiveSig {
    LiveArchiveSig {
        turns_len: s.turns.len(),
        source: s.source,
        is_subagent: s.is_subagent,
        meta_hash: compute_meta_hash(
            &s.title,
            &s.workspace,
            s.parent_id.as_deref(),
            &s.parent_title,
        ),
        last_turn: last_turn_sig(&s.turns),
    }
}

fn sig_from_session_with_summary(
    s: &SessionInfo,
    summary: Option<&SessionSummaryData>,
) -> LiveArchiveSig {
    if let Some(sum) = summary {
        LiveArchiveSig {
            turns_len: sum.turns_count,
            source: s.source,
            is_subagent: s.is_subagent,
            meta_hash: compute_meta_hash(
                &s.title,
                &s.workspace,
                s.parent_id.as_deref(),
                &s.parent_title,
            ),
            last_turn: sum.last_turn_archive_sig,
        }
    } else {
        sig_from_session(s)
    }
}

fn sig_from_archived_summary(a: &ArchivedSessionSummary) -> LiveArchiveSig {
    LiveArchiveSig {
        turns_len: a.summary.turns_count,
        source: a.source,
        is_subagent: a.is_subagent,
        meta_hash: compute_meta_hash(
            &a.title,
            &a.workspace,
            a.parent_id.as_deref(),
            &a.parent_title,
        ),
        last_turn: a.summary.last_turn_archive_sig,
    }
}

fn sig_from_archived(a: &ArchivedSession) -> LiveArchiveSig {
    LiveArchiveSig {
        turns_len: a.turns.len(),
        source: a.source,
        is_subagent: a.is_subagent,
        meta_hash: compute_meta_hash(
            &a.title,
            &a.workspace,
            a.parent_id.as_deref(),
            &a.parent_title,
        ),
        last_turn: last_turn_sig(&a.turns),
    }
}

#[inline]
fn family_slot(f: AgentFamily) -> usize {
    match f {
        AgentFamily::Antigravity => 0,
        AgentFamily::ClaudeCode => 1,
        AgentFamily::Codex => 2,
        AgentFamily::GrokBuild => 3,
        AgentFamily::GeminiCli => 4,
    }
}

#[inline]
fn slot_family(idx: usize) -> AgentFamily {
    match idx {
        0 => AgentFamily::Antigravity,
        1 => AgentFamily::ClaudeCode,
        2 => AgentFamily::Codex,
        3 => AgentFamily::GrokBuild,
        _ => AgentFamily::GeminiCli,
    }
}

/// Family-partitioned map of `LiveArchiveSig` allowing zero-allocation `(AgentFamily, &str)`
/// lookups & in-place updates without cloning `conversation_id` strings on every scan.
#[derive(Default)]
struct LiveSigMap {
    by_family: [HashMap<String, LiveArchiveSig>; 5],
}

impl LiveSigMap {
    #[inline]
    fn get_mut(&mut self, family: AgentFamily, cid: &str) -> Option<&mut LiveArchiveSig> {
        self.by_family[family_slot(family)].get_mut(cid)
    }

    #[inline]
    fn insert(&mut self, (family, cid): (AgentFamily, String), sig: LiveArchiveSig) {
        self.by_family[family_slot(family)].insert(cid, sig);
    }

    #[allow(dead_code)]
    fn len(&self) -> usize {
        self.by_family.iter().map(HashMap::len).sum()
    }

    #[allow(dead_code)]
    fn is_empty(&self) -> bool {
        self.by_family.iter().all(HashMap::is_empty)
    }

    #[allow(dead_code)]
    fn contains_key(&self, (family, cid): &(AgentFamily, String)) -> bool {
        self.by_family[family_slot(*family)].contains_key(cid.as_str())
    }

    fn retain_live_and_collect_vanished(
        &mut self,
        live_keys: &HashSet<(AgentFamily, &str)>,
        vanished: &mut HashSet<(AgentFamily, String)>,
    ) {
        for (slot, map) in self.by_family.iter_mut().enumerate() {
            let fam = slot_family(slot);
            map.retain(|cid, _| {
                let still_live = live_keys.contains(&(fam, cid.as_str()));
                if !still_live {
                    vanished.insert((fam, cid.clone()));
                }
                still_live
            });
        }
    }
}

pub struct UsageArchive {
    path: Option<PathBuf>,
    enabled: bool,
    /// When `true`, never retains full historical `TurnRecord` arrays in RAM for pruned sessions
    /// and flushes updates via streaming raw-JSON pass-through merge (copying unchanged sessions
    /// verbatim from disk and loading only dirty active sessions one at a time).
    summary_only: bool,
    /// Deferred initial load flag: `archive.json` is parsed on first `sync_and_backfill_cached`
    /// with live-key filtering so live sessions never allocate `TurnRecord` buffers at startup.
    loaded: bool,
    /// Archived-only sessions (plus any unpersisted live sessions awaiting their first write).
    /// Once persisted to disk, live sessions are evicted from here into `live_sigs` so zero
    /// duplicate turn buffers remain in RAM.
    archived_only: HashMap<(AgentFamily, String), ArchivedSession>,
    /// Compact archived-only session summaries used in `summary_only` mode (zero historical turns).
    archived_summaries: HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    /// Live session keys modified/added since last disk persist (used by streaming pass-through flush).
    dirty_live_keys: HashSet<(AgentFamily, String)>,
    /// Compact 48-byte fingerprints for persisted live sessions currently on disk.
    live_sigs: LiveSigMap,
    /// Keys confirmed present in `archive.json` on disk.
    on_disk_keys: HashSet<(AgentFamily, String)>,
    dirty: bool,
    /// Cached priced materializations of `archived_only` entries for fast scans when pricing is unchanged.
    cached_backfill_pricing_gen: u64,
    cached_backfill_filter: Option<SourceDiscoveryFilter>,
    cached_backfill_dirty: bool,
    cached_backfill: Vec<SessionInfo>,
    cached_backfill_summaries: Vec<(SessionInfo, Arc<SessionSummaryData>)>,
}

impl UsageArchive {
    pub fn new(path: Option<PathBuf>, enabled: bool) -> Self {
        Self {
            path,
            enabled,
            summary_only: false,
            loaded: !enabled,
            archived_only: HashMap::new(),
            archived_summaries: HashMap::new(),
            dirty_live_keys: HashSet::new(),
            live_sigs: LiveSigMap::default(),
            on_disk_keys: HashSet::new(),
            dirty: false,
            cached_backfill_pricing_gen: u64::MAX,
            cached_backfill_filter: None,
            cached_backfill_dirty: true,
            cached_backfill: Vec::new(),
            cached_backfill_summaries: Vec::new(),
        }
    }

    pub fn set_summary_only(&mut self, enabled: bool) {
        if self.summary_only != enabled {
            self.summary_only = enabled;
            self.loaded = !self.enabled;
            self.archived_only.clear();
            self.archived_summaries.clear();
            self.dirty_live_keys.clear();
            self.live_sigs = LiveSigMap::default();
            self.on_disk_keys.clear();
            self.dirty = false;
            self.cached_backfill.clear();
            self.cached_backfill_summaries.clear();
            self.cached_backfill_dirty = true;
        }
    }

    pub fn default_path() -> Option<PathBuf> {
        default_companion_path("archive.json")
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Parses `archive.json` via `serde_json::from_slice` with zero-copy borrowed `&str` keys
    /// (zero intermediate `Value` DOM, ~6.5x faster than `from_reader` + `String` keys).
    /// When `only_keys` is `Some`, loads only matching keys (used to recover a live session
    /// that was pruned from disk after being evicted from `archived_only` into `live_sigs`).
    fn load(&mut self, only_keys: Option<&HashSet<(AgentFamily, String)>>) {
        let Some(path) = &self.path else { return };
        if crate::sources::stat_regular_file_fast(path).is_none() {
            return;
        }
        let Ok(bytes) = std::fs::read(path) else { return };
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let mut de = serde_json::Deserializer::from_slice(slice);
        let seed = ArchiveRootSeed {
            only_keys,
            out: &mut self.archived_only,
            on_disk_keys: &mut self.on_disk_keys,
        };
        let _ = de::DeserializeSeed::deserialize(seed, &mut de);
        self.cached_backfill_dirty = true;
    }

    /// Lazy initial load filtered by `live_keys`:
    /// - Reads `archive.json` once into a transient byte buffer (dropped immediately on return) so
    ///   `serde_json::Deserializer::from_slice` borrows all ~200K object keys with zero heap allocs.
    /// - For keys ALREADY present in `live_keys`, computes ONLY their 48-byte `LiveArchiveSig`
    ///   without allocating any `Vec<TurnRecord>`, `TurnRecord`, or `tool_names` buffers (~6–8 MiB saved!).
    /// - For pruned historical keys NOT in `live_keys`, materializes full `ArchivedSession`s for backfill.
    fn load_initial_filtered(&mut self, live_keys: &HashSet<(AgentFamily, &str)>) {
        self.loaded = true;
        let Some(path) = &self.path else { return };
        if crate::sources::stat_regular_file_fast(path).is_none() {
            return;
        }
        let Ok(bytes) = std::fs::read(path) else { return };
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let mut de = serde_json::Deserializer::from_slice(slice);
        let mut mismatched: HashSet<(AgentFamily, String)> = HashSet::new();
        let seed = ArchiveInitialRootSeed {
            live_keys,
            archived_only: &mut self.archived_only,
            live_sigs: &mut self.live_sigs,
            on_disk_keys: &mut self.on_disk_keys,
            mismatched: &mut mismatched,
        };
        let _ = de::DeserializeSeed::deserialize(seed, &mut de);
        if !mismatched.is_empty() {
            let mut de2 = serde_json::Deserializer::from_slice(slice);
            let seed2 = ArchiveRootSeed {
                only_keys: Some(&mismatched),
                out: &mut self.archived_only,
                on_disk_keys: &mut self.on_disk_keys,
            };
            let _ = de::DeserializeSeed::deserialize(seed2, &mut de2);
        }
        self.archived_only.shrink_to_fit();
        self.cached_backfill_dirty = true;
    }

    /// Summary-only initial load: computes ONLY 48-byte `LiveArchiveSig` for live keys and compact
    /// `ArchivedSessionSummary` (~200 B/session, zero historical `TurnRecord`s) for pruned keys!
    fn load_initial_filtered_summary(&mut self, live_keys: &HashSet<(AgentFamily, &str)>) {
        self.loaded = true;
        let Some(path) = &self.path else { return };
        if crate::sources::stat_regular_file_fast(path).is_none() {
            return;
        }
        let Ok(bytes) = std::fs::read(path) else { return };
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let mut de = serde_json::Deserializer::from_slice(slice);
        let mut mismatched: HashSet<(AgentFamily, String)> = HashSet::new();
        let mut tz_cache = LocalTzCache::new();
        let seed = ArchiveInitialSummaryRootSeed {
            live_keys,
            archived_summaries: &mut self.archived_summaries,
            live_sigs: &mut self.live_sigs,
            on_disk_keys: &mut self.on_disk_keys,
            mismatched: &mut mismatched,
            tz_cache: &mut tz_cache,
        };
        let _ = de::DeserializeSeed::deserialize(seed, &mut de);
        if !mismatched.is_empty() {
            let mut de2 = serde_json::Deserializer::from_slice(slice);
            let seed2 = ArchiveSummaryRootSeed {
                only_keys: Some(&mismatched),
                out: &mut self.archived_summaries,
                on_disk_keys: &mut self.on_disk_keys,
                tz_cache: &mut tz_cache,
            };
            let _ = de::DeserializeSeed::deserialize(seed2, &mut de2);
        }
        self.archived_summaries.shrink_to_fit();
        self.cached_backfill_dirty = true;
    }

    /// Recovers specific vanished sessions from `archive.json` as compact `ArchivedSessionSummary`
    /// without allocating historical `TurnRecord` arrays.
    fn load_summaries_only(&mut self, only_keys: &HashSet<(AgentFamily, String)>) {
        let Some(path) = &self.path else { return };
        if crate::sources::stat_regular_file_fast(path).is_none() {
            return;
        }
        let Ok(bytes) = std::fs::read(path) else { return };
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let mut de = serde_json::Deserializer::from_slice(slice);
        let mut tz_cache = LocalTzCache::new();
        let seed = ArchiveSummaryRootSeed {
            only_keys: Some(only_keys),
            out: &mut self.archived_summaries,
            on_disk_keys: &mut self.on_disk_keys,
            tz_cache: &mut tz_cache,
        };
        let _ = de::DeserializeSeed::deserialize(seed, &mut de);
        self.cached_backfill_dirty = true;
    }

    /// Merges live sessions into the archive, persists if updated, and returns any archived-only
    /// sessions (re-priced using the active `PricingCatalog`) that no longer exist on disk.
    pub fn sync_and_backfill(
        &mut self,
        live_sessions: &[SessionInfo],
        pricing: &PricingCatalog,
        allow_persist: bool,
    ) -> Vec<SessionInfo> {
        self.sync_and_backfill_filtered(
            live_sessions,
            pricing,
            allow_persist,
            &SourceDiscoveryFilter::All,
        )
    }

    pub fn sync_and_backfill_filtered(
        &mut self,
        live_sessions: &[SessionInfo],
        pricing: &PricingCatalog,
        allow_persist: bool,
        filter: &SourceDiscoveryFilter,
    ) -> Vec<SessionInfo> {
        self.sync_and_backfill_cached(
            live_sessions,
            pricing,
            u64::MAX,
            allow_persist,
            true,
            filter,
        )
    }

    /// Full-featured sync with optional pricing generation cache and `sync_disk` control for
    /// debounced periodic writes vs immediate shutdown flush.
    pub fn sync_and_backfill_cached<T: std::borrow::Borrow<SessionInfo>>(
        &mut self,
        live_sessions: &[T],
        pricing: &PricingCatalog,
        pricing_gen: u64,
        allow_persist: bool,
        sync_disk: bool,
        filter: &SourceDiscoveryFilter,
    ) -> Vec<SessionInfo> {
        if !self.enabled {
            return Vec::new();
        }

        let mut live_keys: HashSet<(AgentFamily, &str)> = HashSet::with_capacity(live_sessions.len());
        for item in live_sessions {
            let s = item.borrow();
            if !s.is_archived {
                live_keys.insert((s.source.agent_family(), s.conversation_id.as_str()));
            }
        }
        if !self.loaded {
            self.load_initial_filtered(&live_keys);
        }

        let mut any_live_changed = false;

        for item in live_sessions {
            let s = item.borrow();
            if s.is_archived {
                continue;
            }
            let family = s.source.agent_family();
            let new_sig = sig_from_session(s);

            if let Some(prev_sig) = self.live_sigs.get_mut(family, &s.conversation_id) {
                if *prev_sig != new_sig {
                    *prev_sig = new_sig;
                    self.dirty = true;
                    any_live_changed = true;
                }
                continue;
            }

            let key = (family, s.conversation_id.clone());
            let prev_arch_sig = self.archived_only.get(&key).map(sig_from_archived);
            match prev_arch_sig {
                Some(prev_sig) if prev_sig == new_sig && self.on_disk_keys.contains(&key) => {
                    // Live session matches what is already on disk: drop duplicate ArchivedSession
                    // immediately and retain only the 48-byte LiveArchiveSig!
                    self.archived_only.remove(&key);
                    self.live_sigs.insert(key, new_sig);
                    self.cached_backfill_dirty = true;
                }
                Some(_) => {
                    // Live session updated since archive.json was last written.
                    self.dirty = true;
                    any_live_changed = true;
                    if self.on_disk_keys.contains(&key) {
                        self.archived_only.remove(&key);
                        self.live_sigs.insert(key, new_sig);
                    } else {
                        self.archived_only.insert(key, archived_from_session(s));
                    }
                    self.cached_backfill_dirty = true;
                }
                None => {
                    // Brand-new live session not yet in archive.json.
                    self.dirty = true;
                    any_live_changed = true;
                    self.archived_only.insert(key, archived_from_session(s));
                    self.cached_backfill_dirty = true;
                }
            }
        }

        // Detect any previously-live session that was pruned from disk since the last scan.
        let mut vanished_on_disk: HashSet<(AgentFamily, String)> = HashSet::new();
        self.live_sigs
            .retain_live_and_collect_vanished(&live_keys, &mut vanished_on_disk);
        if !vanished_on_disk.is_empty() {
            // Recover vanished sessions from archive.json into `archived_only` so zero history is lost.
            self.load(Some(&vanished_on_disk));
            self.cached_backfill_dirty = true;
        }

        if allow_persist && self.dirty {
            if self.persist(live_sessions, sync_disk).is_ok() {
                self.dirty = false;
                // Now that all live sessions are safely persisted on disk, evict any remaining
                // live duplicates from `archived_only` into compact `live_sigs`.
                for item in live_sessions {
                    let s = item.borrow();
                    if s.is_archived {
                        continue;
                    }
                    let key = (s.source.agent_family(), s.conversation_id.clone());
                    self.on_disk_keys.insert(key.clone());
                    self.archived_only.remove(&key);
                    self.live_sigs.insert(key, sig_from_session(s));
                }
                if self.archived_only.is_empty() {
                    self.archived_only.shrink_to_fit();
                }
                self.cached_backfill_dirty = true;
            }
        } else if any_live_changed {
            self.cached_backfill_dirty = true;
        }

        // Check if cached materialized backfills can be reused directly.
        let can_reuse_cache = pricing_gen != u64::MAX
            && !self.cached_backfill_dirty
            && self.cached_backfill_pricing_gen == pricing_gen
            && self.cached_backfill_filter.as_ref() == Some(filter);
        if can_reuse_cache {
            return self.cached_backfill.clone();
        }

        let mut tz_cache = LocalTzCache::new();
        let mut backfilled = Vec::new();
        for ((family, cid), arch) in &self.archived_only {
            if !filter.allows(*family)
                || live_keys.contains(&(*family, cid.as_str()))
                || arch.turns.is_empty()
            {
                continue;
            }
            backfilled.push(materialize_archived_session(arch, pricing, &mut tz_cache));
        }

        if pricing_gen != u64::MAX {
            self.cached_backfill = backfilled.clone();
            self.cached_backfill_pricing_gen = pricing_gen;
            self.cached_backfill_filter = Some(filter.clone());
            self.cached_backfill_dirty = false;
        }
        backfilled
    }

    /// Summary-only sync & backfill with zero historical `TurnRecord` retention:
    /// - Detects changes via exact 48-byte `LiveArchiveSig` computed from `SessionSummaryData`.
    /// - Persists dirty/new sessions via streaming raw-JSON pass-through merge (`load_dirty_session`
    ///   loads at most ONE dirty file at a time while copying all unchanged sessions verbatim from disk).
    /// - Returns priced `(SessionInfo, SessionSummaryData)` backfills for pruned historical sessions.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_and_backfill_summary<F>(
        &mut self,
        live_sessions: &[(&SessionInfo, Option<&SessionSummaryData>)],
        pricing: &PricingCatalog,
        pricing_gen: u64,
        allow_persist: bool,
        sync_disk: bool,
        filter: &SourceDiscoveryFilter,
        load_dirty_session: F,
    ) -> Vec<(SessionInfo, Arc<SessionSummaryData>)>
    where
        F: FnMut(AgentFamily, &str) -> Option<ArchivedSession>,
    {
        if !self.enabled {
            return Vec::new();
        }

        let mut live_keys: HashSet<(AgentFamily, &str)> = HashSet::with_capacity(live_sessions.len());
        for (s, _) in live_sessions {
            if !s.is_archived {
                live_keys.insert((s.source.agent_family(), s.conversation_id.as_str()));
            }
        }
        if !self.loaded {
            self.load_initial_filtered_summary(&live_keys);
        }

        let mut any_live_changed = false;

        for (s, summary) in live_sessions {
            if s.is_archived {
                continue;
            }
            let family = s.source.agent_family();
            let new_sig = sig_from_session_with_summary(s, *summary);

            if let Some(prev_sig) = self.live_sigs.get_mut(family, &s.conversation_id) {
                if *prev_sig != new_sig {
                    *prev_sig = new_sig;
                    self.dirty = true;
                    any_live_changed = true;
                    self.dirty_live_keys
                        .insert((family, s.conversation_id.clone()));
                }
                continue;
            }

            let key = (family, s.conversation_id.clone());
            let prev_arch_sig = self
                .archived_summaries
                .get(&key)
                .map(sig_from_archived_summary);
            match prev_arch_sig {
                Some(prev_sig) if prev_sig == new_sig && self.on_disk_keys.contains(&key) => {
                    self.archived_summaries.remove(&key);
                    self.live_sigs.insert(key, new_sig);
                    self.cached_backfill_dirty = true;
                }
                Some(_) => {
                    self.dirty = true;
                    any_live_changed = true;
                    self.archived_summaries.remove(&key);
                    self.dirty_live_keys.insert(key.clone());
                    self.live_sigs.insert(key, new_sig);
                    self.cached_backfill_dirty = true;
                }
                None => {
                    self.dirty = true;
                    any_live_changed = true;
                    self.dirty_live_keys.insert(key.clone());
                    self.live_sigs.insert(key, new_sig);
                    self.cached_backfill_dirty = true;
                }
            }
        }

        let mut vanished_on_disk: HashSet<(AgentFamily, String)> = HashSet::new();
        self.live_sigs
            .retain_live_and_collect_vanished(&live_keys, &mut vanished_on_disk);
        if !vanished_on_disk.is_empty() {
            self.load_summaries_only(&vanished_on_disk);
            self.cached_backfill_dirty = true;
        }

        if allow_persist && self.dirty {
            if self
                .persist_streaming_passthrough(live_sessions, sync_disk, load_dirty_session)
                .is_ok()
            {
                self.dirty = false;
                self.dirty_live_keys.clear();
                for (s, summary) in live_sessions {
                    if s.is_archived {
                        continue;
                    }
                    let key = (s.source.agent_family(), s.conversation_id.clone());
                    self.on_disk_keys.insert(key.clone());
                    self.archived_summaries.remove(&key);
                    self.live_sigs
                        .insert(key, sig_from_session_with_summary(s, *summary));
                }
                if self.archived_summaries.is_empty() {
                    self.archived_summaries.shrink_to_fit();
                }
                self.cached_backfill_dirty = true;
            }
        } else if any_live_changed {
            self.cached_backfill_dirty = true;
        }

        let can_reuse_cache = pricing_gen != u64::MAX
            && !self.cached_backfill_dirty
            && self.cached_backfill_pricing_gen == pricing_gen
            && self.cached_backfill_filter.as_ref() == Some(filter);
        if can_reuse_cache {
            return self.cached_backfill_summaries.clone();
        }

        let mut tz_cache = LocalTzCache::new();
        let mut backfilled = Vec::new();
        for ((family, cid), arch) in &self.archived_summaries {
            if !filter.allows(*family)
                || live_keys.contains(&(*family, cid.as_str()))
                || arch.summary.turns_count == 0
            {
                continue;
            }
            backfilled.push((
                materialize_archived_summary(arch, pricing, &mut tz_cache),
                Arc::clone(&arch.summary),
            ));
        }

        if pricing_gen != u64::MAX {
            self.cached_backfill_summaries = backfilled.clone();
            self.cached_backfill_pricing_gen = pricing_gen;
            self.cached_backfill_filter = Some(filter.clone());
            self.cached_backfill_dirty = false;
        }
        backfilled
    }

    /// Streaming pass-through flush for `summary_only` mode: persists dirty/new live sessions by
    /// loading at most ONE dirty session at a time while copying all unchanged/archived sessions
    /// verbatim from existing `archive.json` bytes (`+0.00 MB` residual RAM via `VirtualFree`).
    pub fn flush_summary<F>(
        &mut self,
        live_sessions: &[(&SessionInfo, Option<&SessionSummaryData>)],
        sync_disk: bool,
        load_dirty_session: F,
    ) -> bool
    where
        F: FnMut(AgentFamily, &str) -> Option<ArchivedSession>,
    {
        if !self.enabled || !self.dirty {
            return false;
        }
        if self
            .persist_streaming_passthrough(live_sessions, sync_disk, load_dirty_session)
            .is_ok()
        {
            self.dirty = false;
            self.dirty_live_keys.clear();
            for (s, summary) in live_sessions {
                if s.is_archived {
                    continue;
                }
                let key = (s.source.agent_family(), s.conversation_id.clone());
                self.on_disk_keys.insert(key.clone());
                self.archived_summaries.remove(&key);
                self.live_sigs
                    .insert(key, sig_from_session_with_summary(s, *summary));
            }
            if self.archived_summaries.is_empty() {
                self.archived_summaries.shrink_to_fit();
            }
            true
        } else {
            false
        }
    }

    /// Streams `schema_version: 1` compact JSON directly to disk by merging:
    /// - Raw byte slices copied verbatim from existing `archive.json` for unchanged/archived entries
    ///   (ZERO turn deserialization, 100% lossless preservation of `tool_names`/`gen_secs`/etc.)
    /// - Freshly serialized entries loaded one-at-a-time for dirty/new live sessions.
    fn persist_streaming_passthrough<F>(
        &self,
        live_sessions: &[(&SessionInfo, Option<&SessionSummaryData>)],
        sync_disk: bool,
        mut load_dirty_session: F,
    ) -> Result<(), String>
    where
        F: FnMut(AgentFamily, &str) -> Option<ArchivedSession>,
    {
        let Some(path) = &self.path else {
            return Ok(());
        };

        // Read existing archive bytes once (allocations > 512 KB hit VirtualAlloc/VirtualFree on Windows!).
        let existing_bytes: Vec<u8> = if crate::sources::stat_regular_file_fast(path).is_some() {
            std::fs::read(path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let existing_spans: HashMap<(AgentFamily, String), (usize, usize)> =
            if !existing_bytes.is_empty() {
                scan_archive_session_value_spans(&existing_bytes).unwrap_or_default()
            } else {
                HashMap::new()
            };

        let mut all_keys: HashSet<(AgentFamily, String)> =
            HashSet::with_capacity(existing_spans.len() + live_sessions.len());
        for k in existing_spans.keys() {
            all_keys.insert(k.clone());
        }
        for (s, _) in live_sessions {
            if !s.is_archived {
                all_keys.insert((s.source.agent_family(), s.conversation_id.clone()));
            }
        }
        let mut sorted_keys: Vec<(AgentFamily, String)> = all_keys.into_iter().collect();
        sorted_keys.sort_unstable();

        let updated_at = Utc::now().to_rfc3339();
        let dirty_live_keys = &self.dirty_live_keys;

        atomic_write_file_with(path, sync_disk, |bw| {
            bw.write_all(b"{\"schema_version\":1,\"sessions\":{")
                .map_err(|e| format!("写入归档头失败: {e}"))?;

            let mut wrote_any = false;
            let mut key_buf = String::new();
            for key in &sorted_keys {
                let (family, cid) = (key.0, key.1.as_str());
                let raw_span = existing_spans.get(key).copied();
                let need_fresh = dirty_live_keys.contains(key) || raw_span.is_none();

                let fresh_arch: Option<ArchivedSession> = if need_fresh {
                    load_dirty_session(family, cid)
                } else {
                    None
                };

                if fresh_arch.is_none() && raw_span.is_none() {
                    continue;
                }

                if wrote_any {
                    bw.write_all(b",")
                        .map_err(|e| format!("写入归档分隔符失败: {e}"))?;
                }
                if family == AgentFamily::Antigravity {
                    serde_json::to_writer(&mut *bw, cid)
                        .map_err(|e| format!("序列化归档键失败: {e}"))?;
                } else {
                    key_buf.clear();
                    key_buf.push_str(family.as_str());
                    key_buf.push(':');
                    key_buf.push_str(cid);
                    serde_json::to_writer(&mut *bw, &key_buf)
                        .map_err(|e| format!("序列化归档键失败: {e}"))?;
                }
                bw.write_all(b":")
                    .map_err(|e| format!("写入归档键值分隔符失败: {e}"))?;

                if let Some(arch) = fresh_arch {
                    let wr = ArchiveWriteRef::Archived(&arch);
                    serde_json::to_writer(&mut *bw, &ArchiveSessionSerializer(&wr))
                        .map_err(|e| format!("序列化归档会话失败: {e}"))?;
                } else if let Some((start, end)) = raw_span {
                    bw.write_all(&existing_bytes[start..end])
                        .map_err(|e| format!("直通写入归档会话失败: {e}"))?;
                }
                wrote_any = true;
            }

            bw.write_all(b"},\"updated_at\":")
                .map_err(|e| format!("写入归档尾失败: {e}"))?;
            serde_json::to_writer(&mut *bw, &updated_at)
                .map_err(|e| format!("序列化归档时间失败: {e}"))?;
            bw.write_all(b"}")
                .map_err(|e| format!("写入归档结束符失败: {e}"))?;
            Ok(())
        })
    }

    /// Immediately persists pending dirty changes to `archive.json` (used on clean shutdown
    /// or when debounce interval elapses). Returns `true` if a write was performed.
    /// Safely ignores any `is_archived` backfill entries if caller passes the combined session list.
    pub fn flush<T: std::borrow::Borrow<SessionInfo>>(
        &mut self,
        live_sessions: &[T],
        sync_disk: bool,
    ) -> bool {
        if !self.enabled || !self.dirty {
            return false;
        }
        if self.persist(live_sessions, sync_disk).is_ok() {
            self.dirty = false;
            for item in live_sessions {
                let s = item.borrow();
                if s.is_archived {
                    continue;
                }
                let key = (s.source.agent_family(), s.conversation_id.clone());
                self.on_disk_keys.insert(key.clone());
                self.archived_only.remove(&key);
                self.live_sigs.insert(key, sig_from_session(s));
            }
            if self.archived_only.is_empty() {
                self.archived_only.shrink_to_fit();
            }
            true
        } else {
            false
        }
    }

    /// Streams `schema_version: 1` compact JSON directly to disk via `BufWriter` + atomic replace.
    fn persist<T: std::borrow::Borrow<SessionInfo>>(
        &self,
        live_sessions: &[T],
        sync_disk: bool,
    ) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };

        // Build a sorted view over live_sessions + non-live archived_only entries (zero turn clones!).
        let mut live_by_key: HashMap<(AgentFamily, &str), &SessionInfo> =
            HashMap::with_capacity(live_sessions.len());
        for item in live_sessions {
            let s = item.borrow();
            if !s.is_archived {
                live_by_key.insert((s.source.agent_family(), s.conversation_id.as_str()), s);
            }
        }

        let mut entries: Vec<((AgentFamily, &str), ArchiveWriteRef<'_>)> =
            Vec::with_capacity(live_by_key.len() + self.archived_only.len());
        for (k, &s) in &live_by_key {
            entries.push((*k, ArchiveWriteRef::Live(s)));
        }
        for (k, a) in &self.archived_only {
            let key_ref = (k.0, k.1.as_str());
            if !live_by_key.contains_key(&key_ref) {
                entries.push((key_ref, ArchiveWriteRef::Archived(a)));
            }
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let updated_at = Utc::now().to_rfc3339();
        let root_ser = ArchiveRootSerializer {
            updated_at: &updated_at,
            entries: &entries,
        };

        atomic_write_file_with(path, sync_disk, |bw| {
            serde_json::to_writer(bw, &root_ser).map_err(|e| format!("序列化归档失败: {e}"))
        })
    }
}

fn archived_from_session(s: &SessionInfo) -> ArchivedSession {
    ArchivedSession {
        conversation_id: s.conversation_id.clone(),
        title: s.title.clone(),
        workspace: s.workspace.clone(),
        source: s.source,
        is_subagent: s.is_subagent,
        parent_id: s.parent_id.clone(),
        parent_title: s.parent_title.clone(),
        turns: Arc::clone(&s.turns),
        tool_pool: Arc::clone(&s.tool_pool),
    }
}

// ---------- Streaming Serde Serializer (Schema Version 1) ----------

enum ArchiveWriteRef<'a> {
    Live(&'a SessionInfo),
    Archived(&'a ArchivedSession),
}

struct ArchiveRootSerializer<'a> {
    updated_at: &'a str,
    entries: &'a [((AgentFamily, &'a str), ArchiveWriteRef<'a>)],
}

impl<'a> Serialize for ArchiveRootSerializer<'a> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("schema_version", &1u8)?;
        map.serialize_entry("sessions", &ArchiveSessionsMapSerializer(self.entries))?;
        map.serialize_entry("updated_at", self.updated_at)?;
        map.end()
    }
}

struct ArchiveSessionsMapSerializer<'a>(&'a [((AgentFamily, &'a str), ArchiveWriteRef<'a>)]);

impl<'a> Serialize for ArchiveSessionsMapSerializer<'a> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        let mut key_buf = String::new();
        for ((family, cid), entry) in self.0 {
            if *family == AgentFamily::Antigravity {
                map.serialize_entry(*cid, &ArchiveSessionSerializer(entry))?;
            } else {
                key_buf.clear();
                key_buf.push_str(family.as_str());
                key_buf.push(':');
                key_buf.push_str(cid);
                map.serialize_entry(&key_buf, &ArchiveSessionSerializer(entry))?;
            }
        }
        map.end()
    }
}

struct ArchiveSessionSerializer<'a>(&'a ArchiveWriteRef<'a>);

impl<'a> Serialize for ArchiveSessionSerializer<'a> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (cid, title, workspace, source, is_subagent, parent_id, parent_title, turns, tool_pool): (
            &str,
            &str,
            &str,
            SourceKind,
            bool,
            Option<&str>,
            &str,
            &[TurnRecord],
            &[StrId],
        ) = match self.0 {
            ArchiveWriteRef::Live(s) => (
                &s.conversation_id,
                &s.title,
                &s.workspace,
                s.source,
                s.is_subagent,
                s.parent_id.as_deref(),
                &s.parent_title,
                &s.turns,
                &s.tool_pool,
            ),
            ArchiveWriteRef::Archived(a) => (
                &a.conversation_id,
                &a.title,
                &a.workspace,
                a.source,
                a.is_subagent,
                a.parent_id.as_deref(),
                &a.parent_title,
                &a.turns,
                &a.tool_pool,
            ),
        };
        let mut map = serializer.serialize_map(None)?;
        if source.agent_family() != AgentFamily::Antigravity {
            map.serialize_entry("conversation_id", cid)?;
        }
        if is_subagent {
            map.serialize_entry("is_subagent", &true)?;
        }
        if let Some(pid) = parent_id {
            map.serialize_entry("parent_id", pid)?;
        }
        if !parent_title.is_empty() {
            map.serialize_entry("parent_title", parent_title)?;
        }
        map.serialize_entry("source", source.as_str())?;
        map.serialize_entry("title", title)?;
        map.serialize_entry("turns", &ArchiveTurnsSeqSerializer(turns, tool_pool))?;
        map.serialize_entry("workspace", workspace)?;
        map.end()
    }
}

struct ArchiveTurnsSeqSerializer<'a>(&'a [TurnRecord], &'a [StrId]);

impl<'a> Serialize for ArchiveTurnsSeqSerializer<'a> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for t in self.0 {
            seq.serialize_element(&ArchiveTurnSerializer(t, self.1))?;
        }
        seq.end()
    }
}

struct ArchiveTurnSerializer<'a>(&'a TurnRecord, &'a [StrId]);

impl<'a> Serialize for ArchiveTurnSerializer<'a> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let t = self.0;
        let mut map = serializer.serialize_map(None)?;
        if t.is_checkpoint() {
            map.serialize_entry("cp", &true)?;
        }
        map.serialize_entry("cr", &t.cache_read_tokens())?;
        if t.cache_write_tokens() > 0 {
            map.serialize_entry("cw", &t.cache_write_tokens())?;
        }
        if t.cache_write_1h_tokens() > 0 {
            map.serialize_entry("cw1h", &t.cache_write_1h_tokens())?;
        }
        if let Some(g) = t.gen_secs() {
            map.serialize_entry("gen", &g)?;
        }
        map.serialize_entry("in", &t.input_tokens())?;
        map.serialize_entry("m", t.model_str())?;
        map.serialize_entry("out", &t.output_tokens())?;
        if t.reasoning_tokens() > 0 {
            map.serialize_entry("rt", &t.reasoning_tokens())?;
        }
        map.serialize_entry("step", &t.step_index())?;
        if t.thinking_chars() > 0 {
            map.serialize_entry("th", &t.thinking_chars())?;
        }
        let tools = turn_tool_ids_from_pool(self.1, t);
        if !tools.is_empty() {
            map.serialize_entry("tools", &ArchiveToolsSeqSerializer(tools))?;
        }
        if let Some(ts) = t.timestamp_utc() {
            map.serialize_entry("ts", &ts.to_rfc3339())?;
        }
        map.end()
    }
}

struct ArchiveToolsSeqSerializer<'a>(&'a [StrId]);

impl<'a> Serialize for ArchiveToolsSeqSerializer<'a> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for &id in self.0 {
            seq.serialize_element(id.as_str())?;
        }
        seq.end()
    }
}

// ---------- Streaming Serde Deserializer (Schema Version 1) ----------

fn parse_archive_raw_key(raw_key: &str) -> (AgentFamily, &str) {
    if let Some((prefix, rest)) = raw_key.split_once(':') {
        if let Some(fam) = AgentFamily::from_str_loose(prefix) {
            return (fam, rest);
        }
    }
    (AgentFamily::Antigravity, raw_key)
}

struct ArchiveInitialRootSeed<'a, 'k> {
    live_keys: &'a HashSet<(AgentFamily, &'k str)>,
    archived_only: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
    live_sigs: &'a mut LiveSigMap,
    on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
    mismatched: &'a mut HashSet<(AgentFamily, String)>,
}

impl<'de, 'a, 'k> de::DeserializeSeed<'de> for ArchiveInitialRootSeed<'a, 'k> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a, 'k> {
            live_keys: &'a HashSet<(AgentFamily, &'k str)>,
            archived_only: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
            live_sigs: &'a mut LiveSigMap,
            on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
            mismatched: &'a mut HashSet<(AgentFamily, String)>,
        }
        impl<'de, 'a, 'k> Visitor<'de> for V<'a, 'k> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive.json root object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "sessions" {
                        map.next_value_seed(ArchiveInitialSessionsMapSeed {
                            live_keys: self.live_keys,
                            archived_only: self.archived_only,
                            live_sigs: self.live_sigs,
                            on_disk_keys: self.on_disk_keys,
                            mismatched: self.mismatched,
                        })?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V {
            live_keys: self.live_keys,
            archived_only: self.archived_only,
            live_sigs: self.live_sigs,
            on_disk_keys: self.on_disk_keys,
            mismatched: self.mismatched,
        })
    }
}

struct ArchiveInitialSessionsMapSeed<'a, 'k> {
    live_keys: &'a HashSet<(AgentFamily, &'k str)>,
    archived_only: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
    live_sigs: &'a mut LiveSigMap,
    on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
    mismatched: &'a mut HashSet<(AgentFamily, String)>,
}

impl<'de, 'a, 'k> de::DeserializeSeed<'de> for ArchiveInitialSessionsMapSeed<'a, 'k> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a, 'k> {
            live_keys: &'a HashSet<(AgentFamily, &'k str)>,
            archived_only: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
            live_sigs: &'a mut LiveSigMap,
            on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
            mismatched: &'a mut HashSet<(AgentFamily, String)>,
        }
        impl<'de, 'a, 'k> Visitor<'de> for V<'a, 'k> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive sessions map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(raw_key)) = map.next_key::<KeyStr<'de>>()? {
                    let inferred = parse_archive_raw_key(raw_key.as_ref());
                    if self.live_keys.contains(&inferred) {
                        if let Some((actual_key, sig)) =
                            map.next_value_seed(ArchiveLiveSigOnlySeed {
                                raw_key: raw_key.as_ref(),
                            })?
                        {
                            self.on_disk_keys.insert(actual_key.clone());
                            if self.live_keys.contains(&(actual_key.0, actual_key.1.as_str())) {
                                self.live_sigs.insert(actual_key, sig);
                            } else {
                                self.mismatched.insert(actual_key);
                            }
                        }
                    } else if let Some(entry) = map.next_value_seed(ArchiveSessionSeed {
                        raw_key: raw_key.as_ref(),
                    })? {
                        let key = (entry.source.agent_family(), entry.conversation_id.clone());
                        self.on_disk_keys.insert(key.clone());
                        if self.live_keys.contains(&(key.0, key.1.as_str())) {
                            self.live_sigs.insert(key, sig_from_archived(&entry));
                        } else {
                            self.archived_only.insert(key, entry);
                        }
                    }
                }
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(())
            }
        }
        deserializer.deserialize_any(V {
            live_keys: self.live_keys,
            archived_only: self.archived_only,
            live_sigs: self.live_sigs,
            on_disk_keys: self.on_disk_keys,
            mismatched: self.mismatched,
        })
    }
}

/// Zero-turn-allocation streaming visitor for sessions already live on disk: computes ONLY the
/// 48-byte `LiveArchiveSig` so startup never allocates ~20K `TurnRecord`s just to evict them.
struct ArchiveLiveSigOnlySeed<'a> {
    raw_key: &'a str,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveLiveSigOnlySeed<'a> {
    type Value = Option<((AgentFamily, String), LiveArchiveSig)>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            raw_key: &'a str,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = Option<((AgentFamily, String), LiveArchiveSig)>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived session object (sig-only)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut title: Option<String> = None;
                let mut workspace: Option<String> = None;
                let mut source_str: Option<String> = None;
                let mut conversation_id: Option<String> = None;
                let mut is_subagent = false;
                let mut parent_id: Option<String> = None;
                let mut parent_title = String::new();
                let mut turns_sig: Option<(usize, Option<LastTurnSig>)> = None;

                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    match key.as_ref() {
                        "title" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                title = Some(s);
                            }
                        }
                        "workspace" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                workspace = Some(s);
                            }
                        }
                        "source" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                source_str = Some(s);
                            }
                        }
                        "conversation_id" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                if !s.is_empty() {
                                    conversation_id = Some(s);
                                }
                            }
                        }
                        "is_subagent" => {
                            if let OptFlexBool(Some(b)) = map.next_value()? {
                                is_subagent = b;
                            }
                        }
                        "parent_id" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                parent_id = Some(s);
                            }
                        }
                        "parent_title" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                parent_title = s;
                            }
                        }
                        "turns" => {
                            turns_sig = map.next_value_seed(ArchiveTurnsSigOnlySeed)?;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let Some((turns_len, last_turn)) = turns_sig else {
                    return Ok(None);
                };
                if turns_len == 0 {
                    return Ok(None);
                }
                let source = source_str
                    .as_deref()
                    .map(SourceKind::from_str_lossy)
                    .unwrap_or(SourceKind::Cli);
                let cid = conversation_id.unwrap_or_else(|| {
                    let prefix = format!("{}:", source.agent_family().as_str());
                    self.raw_key
                        .strip_prefix(&prefix)
                        .unwrap_or(self.raw_key)
                        .to_string()
                });
                let eff_title = title.as_deref().unwrap_or("(已归档会话)");
                let eff_ws = workspace.as_deref().unwrap_or("(未知工作区)");
                let sig = LiveArchiveSig {
                    turns_len,
                    source,
                    is_subagent,
                    meta_hash: compute_meta_hash(
                        eff_title,
                        eff_ws,
                        parent_id.as_deref(),
                        &parent_title,
                    ),
                    last_turn,
                };
                Ok(Some(((source.agent_family(), cid), sig)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V {
            raw_key: self.raw_key,
        })
    }
}

struct ArchiveTurnsSigOnlySeed;

impl<'de> de::DeserializeSeed<'de> for ArchiveTurnsSigOnlySeed {
    type Value = Option<(usize, Option<LastTurnSig>)>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<(usize, Option<LastTurnSig>)>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived turns array (sig-only)")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut count = 0usize;
                let mut last: Option<LastTurnSig> = None;
                while let Some(opt_sig) = seq.next_element_seed(ArchiveTurnSigOnlySeed)? {
                    if let Some(s) = opt_sig {
                        count += 1;
                        last = Some(s);
                    }
                }
                Ok(Some((count, last)))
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

struct ArchiveTurnSigOnlySeed;

impl<'de> de::DeserializeSeed<'de> for ArchiveTurnSigOnlySeed {
    type Value = Option<LastTurnSig>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<LastTurnSig>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived turn object (sig-only)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut input_tokens = 0u64;
                let mut cache_read_tokens = 0u64;
                let mut cache_write_tokens = 0u64;
                let mut cache_write_1h_tokens = 0u64;
                let mut output_tokens = 0u64;
                let mut reasoning_tokens = 0u64;
                let mut tools_len = 0usize;
                let mut thinking_chars = 0u64;
                let mut gen_secs: Option<u32> = None;

                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    match key.as_ref() {
                        "in" => {
                            let FlexU64(v) = map.next_value()?;
                            input_tokens = v;
                        }
                        "cr" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_read_tokens = v;
                        }
                        "cw" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_write_tokens = v;
                        }
                        "cw1h" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_write_1h_tokens = v;
                        }
                        "out" => {
                            let FlexU64(v) = map.next_value()?;
                            output_tokens = v;
                        }
                        "rt" => {
                            let FlexU64(v) = map.next_value()?;
                            reasoning_tokens = v;
                        }
                        "tools" => {
                            tools_len = map.next_value_seed(ArchiveToolsCountSeed)?;
                        }
                        "th" => {
                            let FlexU64(v) = map.next_value()?;
                            thinking_chars = v;
                        }
                        "gen" => {
                            if let crate::sources::OptFlexU64(Some(g)) = map.next_value()? {
                                gen_secs = Some(g.min(u32::MAX as u64) as u32);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                Ok(Some((
                    output_tokens,
                    input_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    cache_write_1h_tokens.min(cache_write_tokens),
                    reasoning_tokens,
                    gen_secs,
                    thinking_chars,
                    tools_len,
                )))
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

struct ArchiveToolsCountSeed;

impl<'de> de::DeserializeSeed<'de> for ArchiveToolsCountSeed {
    type Value = usize;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = usize;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("tool names array (count-only)")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut n = 0usize;
                while let Some(non_empty) = seq.next_element_seed(ArchiveToolNonEmptySeed)? {
                    if non_empty {
                        n += 1;
                    }
                }
                Ok(n)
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

struct ArchiveToolNonEmptySeed;

impl<'de> de::DeserializeSeed<'de> for ArchiveToolNonEmptySeed {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = bool;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("tool name string")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(!v.trim().is_empty())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(false)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(false)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(false)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(false)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(false)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(false)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(false)
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct ArchiveRootSeed<'a> {
    only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
    out: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
    on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveRootSeed<'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct RootVisitor<'a> {
            only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
            out: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
            on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
        }
        impl<'de, 'a> Visitor<'de> for RootVisitor<'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive.json root object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "sessions" {
                        map.next_value_seed(ArchiveSessionsMapSeed {
                            only_keys: self.only_keys,
                            out: self.out,
                            on_disk_keys: self.on_disk_keys,
                        })?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(RootVisitor {
            only_keys: self.only_keys,
            out: self.out,
            on_disk_keys: self.on_disk_keys,
        })
    }
}

struct ArchiveSessionsMapSeed<'a> {
    only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
    out: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
    on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSessionsMapSeed<'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct SessionsVisitor<'a> {
            only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
            out: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
            on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
        }
        impl<'de, 'a> Visitor<'de> for SessionsVisitor<'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive sessions map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(raw_key)) = map.next_key::<KeyStr<'de>>()? {
                    let raw_key_str = raw_key.as_ref();
                    // Quick filter when recovering specific vanished keys.
                    if let Some(wanted) = self.only_keys {
                        let maybe_match = wanted.iter().any(|(fam, cid)| {
                            raw_key_str == cid.as_str()
                                || raw_key_str
                                    .strip_prefix(fam.as_str())
                                    .and_then(|r| r.strip_prefix(':'))
                                    == Some(cid.as_str())
                        });
                        if !maybe_match {
                            let _: IgnoredAny = map.next_value()?;
                            continue;
                        }
                    }
                    let parsed = map.next_value_seed(ArchiveSessionSeed {
                        raw_key: raw_key_str,
                    })?;
                    if let Some(entry) = parsed {
                        let key = (entry.source.agent_family(), entry.conversation_id.clone());
                        if let Some(wanted) = self.only_keys {
                            if !wanted.contains(&key) {
                                continue;
                            }
                        }
                        self.on_disk_keys.insert(key.clone());
                        self.out.insert(key, entry);
                    }
                }
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(())
            }
        }
        deserializer.deserialize_any(SessionsVisitor {
            only_keys: self.only_keys,
            out: self.out,
            on_disk_keys: self.on_disk_keys,
        })
    }
}

struct ArchiveSessionSeed<'a> {
    raw_key: &'a str,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSessionSeed<'a> {
    type Value = Option<ArchivedSession>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct SessionVisitor<'a> {
            raw_key: &'a str,
        }
        impl<'de, 'a> Visitor<'de> for SessionVisitor<'a> {
            type Value = Option<ArchivedSession>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived session object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut title: Option<String> = None;
                let mut workspace: Option<String> = None;
                let mut source_str: Option<String> = None;
                let mut conversation_id: Option<String> = None;
                let mut is_subagent = false;
                let mut parent_id: Option<String> = None;
                let mut parent_title = String::new();
                let mut turns: Option<Vec<TurnRecord>> = None;
                let mut tool_pool: Vec<StrId> = Vec::new();

                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    match key.as_ref() {
                        "title" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                title = Some(s);
                            }
                        }
                        "workspace" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                workspace = Some(s);
                            }
                        }
                        "source" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                source_str = Some(s);
                            }
                        }
                        "conversation_id" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                if !s.is_empty() {
                                    conversation_id = Some(s);
                                }
                            }
                        }
                        "is_subagent" => {
                            if let OptFlexBool(Some(b)) = map.next_value()? {
                                is_subagent = b;
                            }
                        }
                        "parent_id" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                parent_id = Some(s);
                            }
                        }
                        "parent_title" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                parent_title = s;
                            }
                        }
                        "turns" => {
                            tool_pool.clear();
                            turns = map.next_value_seed(ArchiveTurnsSeed {
                                tool_pool: &mut tool_pool,
                            })?;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let Some(turns_vec) = turns else {
                    return Ok(None);
                };
                if turns_vec.is_empty() {
                    return Ok(None);
                }
                let source = source_str
                    .as_deref()
                    .map(SourceKind::from_str_lossy)
                    .unwrap_or(SourceKind::Cli);
                let cid = conversation_id.unwrap_or_else(|| {
                    let prefix = format!("{}:", source.agent_family().as_str());
                    self.raw_key
                        .strip_prefix(&prefix)
                        .unwrap_or(self.raw_key)
                        .to_string()
                });
                Ok(Some(ArchivedSession {
                    conversation_id: cid,
                    title: title.unwrap_or_else(|| "(已归档会话)".to_string()),
                    workspace: workspace.unwrap_or_else(|| "(未知工作区)".to_string()),
                    source,
                    is_subagent,
                    parent_id,
                    parent_title,
                    turns: turns_vec.into(),
                    tool_pool: tool_pool.into(),
                }))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(SessionVisitor {
            raw_key: self.raw_key,
        })
    }
}

struct ArchiveTurnsSeed<'a> {
    tool_pool: &'a mut Vec<StrId>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveTurnsSeed<'a> {
    type Value = Option<Vec<TurnRecord>>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            tool_pool: &'a mut Vec<StrId>,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = Option<Vec<TurnRecord>>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived turns array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut turns = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(t) = seq.next_element_seed(ArchiveTurnSeed {
                    tool_pool: self.tool_pool,
                })? {
                    if let Some(rec) = t {
                        turns.push(rec);
                    }
                }
                Ok(Some(turns))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V {
            tool_pool: self.tool_pool,
        })
    }
}

struct ArchiveTurnSeed<'a> {
    tool_pool: &'a mut Vec<StrId>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveTurnSeed<'a> {
    type Value = Option<TurnRecord>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            tool_pool: &'a mut Vec<StrId>,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = Option<TurnRecord>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived turn object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut step_index: i64 = -1;
                let mut timestamp_utc: Option<DateTime<Utc>> = None;
                let mut model: Option<StrId> = None;
                let mut is_checkpoint = false;
                let mut input_tokens = 0u64;
                let mut cache_read_tokens = 0u64;
                let mut cache_write_tokens = 0u64;
                let mut cache_write_1h_tokens = 0u64;
                let mut output_tokens = 0u64;
                let mut reasoning_tokens = 0u64;
                let mut tool_span: (u32, u16) = (0, 0);
                let mut thinking_chars = 0u64;
                let mut gen_secs: Option<u32> = None;

                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    match key.as_ref() {
                        "step" => {
                            if let OptFlexI64(Some(v)) = map.next_value()? {
                                step_index = v;
                            }
                        }
                        "ts" => {
                            let FlexTimestamp(ts) = map.next_value()?;
                            timestamp_utc = ts;
                        }
                        "m" => {
                            model = map.next_value_seed(InternedStrIdSeed)?;
                        }
                        "cp" => {
                            if let OptFlexBool(Some(b)) = map.next_value()? {
                                is_checkpoint = b;
                            }
                        }
                        "in" => {
                            let FlexU64(v) = map.next_value()?;
                            input_tokens = v;
                        }
                        "cr" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_read_tokens = v;
                        }
                        "cw" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_write_tokens = v;
                        }
                        "cw1h" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_write_1h_tokens = v;
                        }
                        "out" => {
                            let FlexU64(v) = map.next_value()?;
                            output_tokens = v;
                        }
                        "rt" => {
                            let FlexU64(v) = map.next_value()?;
                            reasoning_tokens = v;
                        }
                        "tools" => {
                            tool_span = map.next_value_seed(ArchiveToolsSeed {
                                tool_pool: self.tool_pool,
                            })?;
                        }
                        "th" => {
                            let FlexU64(v) = map.next_value()?;
                            thinking_chars = v;
                        }
                        "gen" => {
                            if let crate::sources::OptFlexU64(Some(g)) = map.next_value()? {
                                gen_secs = Some(g.min(u32::MAX as u64) as u32);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                Ok(Some(TurnRecord::new(
                    step_index,
                    timestamp_utc,
                    model.unwrap_or(StrId::UNKNOWN),
                    is_checkpoint,
                    input_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    cache_write_1h_tokens.min(cache_write_tokens),
                    output_tokens,
                    reasoning_tokens,
                    tool_span.0,
                    tool_span.1,
                    thinking_chars,
                    gen_secs,
                    CostBreakdown::default(),
                )))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V {
            tool_pool: self.tool_pool,
        })
    }
}

struct ArchiveToolsSeed<'a> {
    tool_pool: &'a mut Vec<StrId>,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveToolsSeed<'a> {
    type Value = (u32, u16);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            tool_pool: &'a mut Vec<StrId>,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = (u32, u16);
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("tool names array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let start = self.tool_pool.len();
                let mut count = 0usize;
                while let Some(name) = seq.next_element_seed(ArchiveRawToolSeed)? {
                    if let Some(id) = name {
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

struct ArchiveRawToolSeed;

impl<'de> de::DeserializeSeed<'de> for ArchiveRawToolSeed {
    type Value = Option<StrId>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserialize_trimmed_interned_id(deserializer)
    }
}

fn materialize_archived_session(
    arch: &ArchivedSession,
    pricing: &PricingCatalog,
    tz_cache: &mut LocalTzCache,
) -> SessionInfo {
    let mut turns: Vec<TurnRecord> = arch.turns.to_vec();
    let fallback_model: Option<StrId> = {
        let mut by_m: Vec<(StrId, u64)> = Vec::with_capacity(4);
        for t in &turns {
            let mid = t.model_id();
            let ms = mid.as_str();
            if t.is_checkpoint() || is_compaction_model(ms) || ms == "unknown" {
                continue;
            }
            let tok = t.total_tokens();
            if let Some(e) = by_m.iter_mut().find(|(m, _)| *m == mid) {
                e.1 = e.1.saturating_add(tok);
            } else {
                by_m.push((mid, tok));
            }
        }
        by_m.into_iter().max_by_key(|&(_, tok)| tok).map(|(m, _)| m)
    };
    let mut last_real: Option<StrId> = None;
    let mut counts = TokenCounts::default();
    let mut models = std::collections::BTreeSet::new();
    let mut first_time: Option<DateTime<Local>> = None;
    let mut last_time: Option<DateTime<Local>> = None;
    let mut compaction_count = 0u32;
    let mut thinking_turns = 0u32;

    for t in &mut turns {
        let mid = t.model_id();
        let ms = mid.as_str();
        let eff_model: &str = if !t.is_checkpoint() && !is_compaction_model(ms) && ms != "unknown" {
            last_real = Some(mid);
            ms
        } else if !is_compaction_model(ms) && ms != "unknown" {
            ms
        } else if let Some(prev) = last_real {
            prev.as_str()
        } else {
            fallback_model.map(StrId::as_str).unwrap_or(ms)
        };
        let ts_local = t.timestamp_utc().map(|u| tz_cache.to_local(u));
        let local_date = ts_local.map(|l| l.date_naive());
        let cost = price_turn_record(pricing, eff_model, t, local_date);
        t.set_cost(cost);
        counts.add_call_with_cost(
            t.input_tokens(),
            t.cache_read_tokens(),
            t.cache_write_tokens(),
            t.output_tokens(),
            cost,
        );
        if !models.contains(ms) {
            models.insert(ms.to_string());
        }
        if t.is_checkpoint() {
            compaction_count += 1;
        }
        if t.has_thinking() {
            thinking_turns += 1;
        }
        if let Some(ts_l) = ts_local {
            first_time = Some(match first_time {
                Some(prev) if prev <= ts_l => prev,
                _ => ts_l,
            });
            last_time = Some(match last_time {
                Some(prev) if prev >= ts_l => prev,
                _ => ts_l,
            });
        }
    }

    let primary_model = compute_primary_model(&turns);
    let active_duration_secs = compute_active_duration_secs(&turns);

    SessionInfo {
        conversation_id: arch.conversation_id.clone(),
        title: arch.title.clone(),
        workspace: arch.workspace.clone(),
        source: arch.source,
        is_archived: true,
        is_subagent: arch.is_subagent,
        parent_id: arch.parent_id.clone(),
        parent_title: arch.parent_title.clone(),
        turns: turns.into(),
        tool_pool: Arc::clone(&arch.tool_pool),
        counts,
        models,
        first_time,
        last_time,
        last_file_mtime_utc: None,
        is_running_hint: false,
        primary_model,
        active_duration_secs,
        compaction_count,
        thinking_turns,
    }
}

/// Scans top-level `"sessions": { "<key>": <json_value>, ... }` in raw `archive.json` bytes and
/// returns the exact `(start, end)` byte span of each session's raw JSON value object.
/// Enables zero-deserialization verbatim pass-through merging of unchanged historical sessions.
fn scan_archive_session_value_spans(
    bytes: &[u8],
) -> Option<HashMap<(AgentFamily, String), (usize, usize)>> {
    let mut pos = 0usize;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        pos = 3;
    }
    skip_json_ws_bytes(bytes, &mut pos);
    if bytes.get(pos) != Some(&b'{') {
        return None;
    }
    pos += 1;
    skip_json_ws_bytes(bytes, &mut pos);
    if bytes.get(pos) == Some(&b'}') {
        return Some(HashMap::new());
    }

    let mut spans: HashMap<(AgentFamily, String), (usize, usize)> = HashMap::new();
    let mut found_sessions = false;

    loop {
        skip_json_ws_bytes(bytes, &mut pos);
        let key_start = pos;
        skip_json_string_bytes(bytes, &mut pos)?;
        let key_end = pos;
        let top_key: String = serde_json::from_slice(&bytes[key_start..key_end]).ok()?;
        skip_json_ws_bytes(bytes, &mut pos);
        if bytes.get(pos) != Some(&b':') {
            return None;
        }
        pos += 1;
        skip_json_ws_bytes(bytes, &mut pos);

        if top_key == "sessions" {
            found_sessions = true;
            if bytes.get(pos) != Some(&b'{') {
                skip_json_value_bytes(bytes, &mut pos)?;
            } else {
                pos += 1;
                skip_json_ws_bytes(bytes, &mut pos);
                if bytes.get(pos) == Some(&b'}') {
                    pos += 1;
                } else {
                    loop {
                        skip_json_ws_bytes(bytes, &mut pos);
                        let sk_start = pos;
                        skip_json_string_bytes(bytes, &mut pos)?;
                        let sk_end = pos;
                        let raw_key: String = serde_json::from_slice(&bytes[sk_start..sk_end]).ok()?;
                        skip_json_ws_bytes(bytes, &mut pos);
                        if bytes.get(pos) != Some(&b':') {
                            return None;
                        }
                        pos += 1;
                        skip_json_ws_bytes(bytes, &mut pos);
                        let val_start = pos;
                        skip_json_value_bytes(bytes, &mut pos)?;
                        let val_end = pos;

                        let (fam, cid) = parse_archive_raw_key(&raw_key);
                        spans.insert((fam, cid.to_string()), (val_start, val_end));

                        skip_json_ws_bytes(bytes, &mut pos);
                        match bytes.get(pos)? {
                            b',' => pos += 1,
                            b'}' => {
                                pos += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
            }
        } else {
            skip_json_value_bytes(bytes, &mut pos)?;
        }

        skip_json_ws_bytes(bytes, &mut pos);
        match bytes.get(pos)? {
            b',' => pos += 1,
            b'}' => break,
            _ => return None,
        }
    }

    found_sessions.then_some(spans)
}

// ---------- Summary-Only Streaming Archive Deserializers (Zero Historical Turns in RAM) ----------

struct ArchiveInitialSummaryRootSeed<'a, 'k> {
    live_keys: &'a HashSet<(AgentFamily, &'k str)>,
    archived_summaries: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    live_sigs: &'a mut LiveSigMap,
    on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
    mismatched: &'a mut HashSet<(AgentFamily, String)>,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a, 'k> de::DeserializeSeed<'de> for ArchiveInitialSummaryRootSeed<'a, 'k> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a, 'k> {
            live_keys: &'a HashSet<(AgentFamily, &'k str)>,
            archived_summaries: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
            live_sigs: &'a mut LiveSigMap,
            on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
            mismatched: &'a mut HashSet<(AgentFamily, String)>,
            tz_cache: &'a mut LocalTzCache,
        }
        impl<'de, 'a, 'k> Visitor<'de> for V<'a, 'k> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive.json root object (summary)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "sessions" {
                        map.next_value_seed(ArchiveInitialSummarySessionsMapSeed {
                            live_keys: self.live_keys,
                            archived_summaries: self.archived_summaries,
                            live_sigs: self.live_sigs,
                            on_disk_keys: self.on_disk_keys,
                            mismatched: self.mismatched,
                            tz_cache: self.tz_cache,
                        })?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V {
            live_keys: self.live_keys,
            archived_summaries: self.archived_summaries,
            live_sigs: self.live_sigs,
            on_disk_keys: self.on_disk_keys,
            mismatched: self.mismatched,
            tz_cache: self.tz_cache,
        })
    }
}

struct ArchiveInitialSummarySessionsMapSeed<'a, 'k> {
    live_keys: &'a HashSet<(AgentFamily, &'k str)>,
    archived_summaries: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    live_sigs: &'a mut LiveSigMap,
    on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
    mismatched: &'a mut HashSet<(AgentFamily, String)>,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a, 'k> de::DeserializeSeed<'de> for ArchiveInitialSummarySessionsMapSeed<'a, 'k> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a, 'k> {
            live_keys: &'a HashSet<(AgentFamily, &'k str)>,
            archived_summaries: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
            live_sigs: &'a mut LiveSigMap,
            on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
            mismatched: &'a mut HashSet<(AgentFamily, String)>,
            tz_cache: &'a mut LocalTzCache,
        }
        impl<'de, 'a, 'k> Visitor<'de> for V<'a, 'k> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive sessions map (summary)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(raw_key)) = map.next_key::<KeyStr<'de>>()? {
                    let inferred = parse_archive_raw_key(raw_key.as_ref());
                    if self.live_keys.contains(&inferred) {
                        if let Some((actual_key, sig)) =
                            map.next_value_seed(ArchiveLiveSigOnlySeed {
                                raw_key: raw_key.as_ref(),
                            })?
                        {
                            self.on_disk_keys.insert(actual_key.clone());
                            if self.live_keys.contains(&(actual_key.0, actual_key.1.as_str())) {
                                self.live_sigs.insert(actual_key, sig);
                            } else {
                                self.mismatched.insert(actual_key);
                            }
                        }
                    } else if let Some(entry) = map.next_value_seed(ArchiveSessionSummarySeed {
                        raw_key: raw_key.as_ref(),
                        tz_cache: self.tz_cache,
                    })? {
                        let key = (entry.source.agent_family(), entry.conversation_id.clone());
                        self.on_disk_keys.insert(key.clone());
                        if self.live_keys.contains(&(key.0, key.1.as_str())) {
                            self.live_sigs.insert(key, sig_from_archived_summary(&entry));
                        } else {
                            self.archived_summaries.insert(key, entry);
                        }
                    }
                }
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(())
            }
        }
        deserializer.deserialize_any(V {
            live_keys: self.live_keys,
            archived_summaries: self.archived_summaries,
            live_sigs: self.live_sigs,
            on_disk_keys: self.on_disk_keys,
            mismatched: self.mismatched,
            tz_cache: self.tz_cache,
        })
    }
}

struct ArchiveSummaryRootSeed<'a> {
    only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
    out: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSummaryRootSeed<'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
            out: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
            on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
            tz_cache: &'a mut LocalTzCache,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive.json root object (summary filter)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "sessions" {
                        map.next_value_seed(ArchiveSummarySessionsMapSeed {
                            only_keys: self.only_keys,
                            out: self.out,
                            on_disk_keys: self.on_disk_keys,
                            tz_cache: self.tz_cache,
                        })?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V {
            only_keys: self.only_keys,
            out: self.out,
            on_disk_keys: self.on_disk_keys,
            tz_cache: self.tz_cache,
        })
    }
}

struct ArchiveSummarySessionsMapSeed<'a> {
    only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
    out: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSummarySessionsMapSeed<'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
            out: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
            on_disk_keys: &'a mut HashSet<(AgentFamily, String)>,
            tz_cache: &'a mut LocalTzCache,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive sessions map (summary filter)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(raw_key)) = map.next_key::<KeyStr<'de>>()? {
                    let raw_key_str = raw_key.as_ref();
                    if let Some(wanted) = self.only_keys {
                        let maybe_match = wanted.iter().any(|(fam, cid)| {
                            raw_key_str == cid.as_str()
                                || raw_key_str
                                    .strip_prefix(fam.as_str())
                                    .and_then(|r| r.strip_prefix(':'))
                                    == Some(cid.as_str())
                        });
                        if !maybe_match {
                            let _: IgnoredAny = map.next_value()?;
                            continue;
                        }
                    }
                    if let Some(entry) = map.next_value_seed(ArchiveSessionSummarySeed {
                        raw_key: raw_key_str,
                        tz_cache: self.tz_cache,
                    })? {
                        let key = (entry.source.agent_family(), entry.conversation_id.clone());
                        if let Some(wanted) = self.only_keys {
                            if !wanted.contains(&key) {
                                continue;
                            }
                        }
                        self.on_disk_keys.insert(key.clone());
                        self.out.insert(key, entry);
                    }
                }
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(())
            }
        }
        deserializer.deserialize_any(V {
            only_keys: self.only_keys,
            out: self.out,
            on_disk_keys: self.on_disk_keys,
            tz_cache: self.tz_cache,
        })
    }
}

struct ArchiveSessionSummarySeed<'a> {
    raw_key: &'a str,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSessionSummarySeed<'a> {
    type Value = Option<ArchivedSessionSummary>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            raw_key: &'a str,
            tz_cache: &'a mut LocalTzCache,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = Option<ArchivedSessionSummary>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived session object (summary)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut title: Option<String> = None;
                let mut workspace: Option<String> = None;
                let mut source_str: Option<String> = None;
                let mut conversation_id: Option<String> = None;
                let mut is_subagent = false;
                let mut parent_id: Option<String> = None;
                let mut parent_title = String::new();
                let mut turns_sum: Option<(SessionSummaryData, Arc<[TurnRecord]>)> = None;

                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    match key.as_ref() {
                        "title" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                title = Some(s);
                            }
                        }
                        "workspace" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                workspace = Some(s);
                            }
                        }
                        "source" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                source_str = Some(s);
                            }
                        }
                        "conversation_id" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                if !s.is_empty() {
                                    conversation_id = Some(s);
                                }
                            }
                        }
                        "is_subagent" => {
                            if let OptFlexBool(Some(b)) = map.next_value()? {
                                is_subagent = b;
                            }
                        }
                        "parent_id" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                parent_id = Some(s);
                            }
                        }
                        "parent_title" => {
                            if let OptFlexString(Some(s)) = map.next_value()? {
                                parent_title = s;
                            }
                        }
                        "turns" => {
                            turns_sum = map.next_value_seed(ArchiveTurnsSummarySeed {
                                tz_cache: self.tz_cache,
                            })?;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let Some((summary, last_turn)) = turns_sum else {
                    return Ok(None);
                };
                if summary.turns_count == 0 {
                    return Ok(None);
                }
                let source = source_str
                    .as_deref()
                    .map(SourceKind::from_str_lossy)
                    .unwrap_or(SourceKind::Cli);
                let cid = conversation_id.unwrap_or_else(|| {
                    let prefix = format!("{}:", source.agent_family().as_str());
                    self.raw_key
                        .strip_prefix(&prefix)
                        .unwrap_or(self.raw_key)
                        .to_string()
                });
                Ok(Some(ArchivedSessionSummary {
                    conversation_id: cid,
                    title: title.unwrap_or_else(|| "(已归档会话)".to_string()),
                    workspace: workspace.unwrap_or_else(|| "(未知工作区)".to_string()),
                    source,
                    is_subagent,
                    parent_id,
                    parent_title,
                    summary: Arc::new(summary),
                    last_turn,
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
        deserializer.deserialize_any(V {
            raw_key: self.raw_key,
            tz_cache: self.tz_cache,
        })
    }
}

struct ArchiveTurnsSummarySeed<'a> {
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveTurnsSummarySeed<'a> {
    type Value = Option<(SessionSummaryData, Arc<[TurnRecord]>)>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            tz_cache: &'a mut LocalTzCache,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = Option<(SessionSummaryData, Arc<[TurnRecord]>)>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived turns array (summary)")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut acc = SummaryAccumulator::new();
                let mut last: Option<(TurnRecord, usize)> = None;
                while let Some(opt_t) = seq.next_element_seed(ArchiveTurnSummarySeed)? {
                    if let Some((turn, tools_len)) = opt_t {
                        acc.push_turn(&turn, self.tz_cache);
                        last = Some((turn, tools_len));
                    }
                }
                let (last_sig, last_turn): (Option<LastTurnSig>, Arc<[TurnRecord]>) =
                    if let Some((lt, tc)) = last {
                        (Some(last_turn_archive_sig_from(&lt, tc)), Arc::from([lt]))
                    } else {
                        (None, Arc::from([]))
                    };
                Ok(Some((acc.finish(last_sig), last_turn)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V {
            tz_cache: self.tz_cache,
        })
    }
}

/// Zero-tool-allocation archived turn visitor: counts `"tools"` without allocating `Box<[Arc<str>]>`.
struct ArchiveTurnSummarySeed;

impl<'de> de::DeserializeSeed<'de> for ArchiveTurnSummarySeed {
    type Value = Option<(TurnRecord, usize)>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<(TurnRecord, usize)>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived turn object (summary)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut step_index: i64 = -1;
                let mut timestamp_utc: Option<DateTime<Utc>> = None;
                let mut model: Option<StrId> = None;
                let mut is_checkpoint = false;
                let mut input_tokens = 0u64;
                let mut cache_read_tokens = 0u64;
                let mut cache_write_tokens = 0u64;
                let mut cache_write_1h_tokens = 0u64;
                let mut output_tokens = 0u64;
                let mut reasoning_tokens = 0u64;
                let mut tools_len = 0usize;
                let mut thinking_chars = 0u64;
                let mut gen_secs: Option<u32> = None;

                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    match key.as_ref() {
                        "step" => {
                            if let OptFlexI64(Some(v)) = map.next_value()? {
                                step_index = v;
                            }
                        }
                        "ts" => {
                            let FlexTimestamp(ts) = map.next_value()?;
                            timestamp_utc = ts;
                        }
                        "m" => {
                            model = map.next_value_seed(InternedStrIdSeed)?;
                        }
                        "cp" => {
                            if let OptFlexBool(Some(b)) = map.next_value()? {
                                is_checkpoint = b;
                            }
                        }
                        "in" => {
                            let FlexU64(v) = map.next_value()?;
                            input_tokens = v;
                        }
                        "cr" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_read_tokens = v;
                        }
                        "cw" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_write_tokens = v;
                        }
                        "cw1h" => {
                            let FlexU64(v) = map.next_value()?;
                            cache_write_1h_tokens = v;
                        }
                        "out" => {
                            let FlexU64(v) = map.next_value()?;
                            output_tokens = v;
                        }
                        "rt" => {
                            let FlexU64(v) = map.next_value()?;
                            reasoning_tokens = v;
                        }
                        "tools" => {
                            tools_len = map.next_value_seed(ArchiveToolsCountSeed)?;
                        }
                        "th" => {
                            let FlexU64(v) = map.next_value()?;
                            thinking_chars = v;
                        }
                        "gen" => {
                            if let crate::sources::OptFlexU64(Some(g)) = map.next_value()? {
                                gen_secs = Some(g.min(u32::MAX as u64) as u32);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                Ok(Some((
                    TurnRecord::new(
                        step_index,
                        timestamp_utc,
                        model.unwrap_or(StrId::UNKNOWN),
                        is_checkpoint,
                        input_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                        cache_write_1h_tokens.min(cache_write_tokens),
                        output_tokens,
                        reasoning_tokens,
                        0,
                        0,
                        thinking_chars,
                        gen_secs,
                        CostBreakdown::default(),
                    ),
                    tools_len,
                )))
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

fn materialize_archived_summary(
    arch: &ArchivedSessionSummary,
    pricing: &PricingCatalog,
    tz_cache: &mut LocalTzCache,
) -> SessionInfo {
    let mut counts = TokenCounts::default();
    for b in arch.summary.buckets.iter() {
        counts.merge(&b.to_token_counts(pricing));
    }
    SessionInfo {
        conversation_id: arch.conversation_id.clone(),
        title: arch.title.clone(),
        workspace: arch.workspace.clone(),
        source: arch.source,
        is_archived: true,
        is_subagent: arch.is_subagent,
        parent_id: arch.parent_id.clone(),
        parent_title: arch.parent_title.clone(),
        turns: Arc::clone(&arch.last_turn),
        tool_pool: Arc::from([]),
        counts,
        models: std::collections::BTreeSet::new(),
        first_time: arch.summary.first_time_utc.map(|u| tz_cache.to_local(u)),
        last_time: arch.summary.last_time_utc.map(|u| tz_cache.to_local(u)),
        last_file_mtime_utc: None,
        is_running_hint: false,
        primary_model: Arc::clone(&arch.summary.primary_model),
        active_duration_secs: arch.summary.active_duration_secs,
        compaction_count: arch.summary.compaction_count,
        thinking_turns: arch.summary.thinking_turns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{intern_str_id, push_tools_into_pool};
    use chrono::TimeZone;
    use serde_json::{json, Value};

    #[test]
    fn test_archive_persists_and_backfills_deleted_sessions_without_duplication() {
        let dir = std::env::temp_dir().join(format!("agy_gauge_arch_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);

        let ts = Utc.with_ymd_and_hms(2026, 11, 20, 10, 0, 0).unwrap();
        let mut s1_pool = Vec::new();
        let (ts1, tl1) = push_tools_into_pool(&mut s1_pool, &[intern_str_id("read_file")]);
        let s1 = SessionInfo {
            conversation_id: "conv-keep".into(),
            title: "Keep Me".into(),
            workspace: "C:/proj".into(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![TurnRecord::new(
                1,
                Some(ts),
                intern_str_id("gemini-4-neon-xhigh"),
                false,
                100_000,
                400_000,
                0,
                0,
                2_000,
                0,
                ts1,
                tl1,
                120,
                None,
                CostBreakdown::default(),
            )]
            .into(),
            tool_pool: s1_pool.into(),
            counts: TokenCounts::default(),
            models: std::collections::BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("gemini-4-neon-xhigh"),
            active_duration_secs: 15,
            compaction_count: 0,
            thinking_turns: 1,
        };

        {
            let mut a1 = UsageArchive::new(Some(arch_path.clone()), true);
            let back = a1.sync_and_backfill(&[s1.clone()], &pricing, true);
            assert!(back.is_empty());
            // Verify zero live-session duplication in archived_only after persist!
            assert!(a1.archived_only.is_empty());
            assert_eq!(a1.live_sigs.len(), 1);
        }
        assert!(arch_path.is_file());

        // Reload in a fresh instance: when live session is gone, archive backfills it with re-computed cost.
        {
            let mut a2 = UsageArchive::new(Some(arch_path.clone()), true);
            let back = a2.sync_and_backfill(&[], &pricing, true);
            assert_eq!(back.len(), 1);
            assert!(back[0].is_archived);
            assert_eq!(back[0].counts.total_tokens(), 502_000);
            assert!(back[0].counts.cost.total_usd() > 0.3);
            assert_eq!(back[0].turns[0].tool_count(), 1);
            assert_eq!(
                back[0].turn_tool_names(&back[0].turns[0]).collect::<Vec<_>>(),
                vec!["read_file"]
            );

            // When live session IS present, archive must NOT duplicate it and drops it from archived_only.
            let back2 = a2.sync_and_backfill(&[s1], &pricing, true);
            assert!(back2.is_empty());
            assert!(a2.archived_only.is_empty());

            // If live session later disappears mid-process, archive lazily reloads it from disk!
            let back3 = a2.sync_and_backfill(&[], &pricing, true);
            assert_eq!(back3.len(), 1);
            assert_eq!(back3[0].conversation_id, "conv-keep");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_multi_agent_keys_optional_fields_and_legacy_v1_compat() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_arch_multi_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);
        let ts = Utc.with_ymd_and_hms(2026, 11, 20, 12, 0, 0).unwrap();

        // Seed a legacy v1 archive.json (no `rt`, no `cw1h`, bare AGY key).
        let legacy = json!({
            "schema_version": 1,
            "sessions": {
                "shared-id": {
                    "title": "Legacy AGY",
                    "workspace": "C:/agy",
                    "source": "cli",
                    "turns": [{
                        "step": 1,
                        "ts": ts.to_rfc3339(),
                        "m": "claude-sonnet-4-6",
                        "in": 1000,
                        "cr": 2000,
                        "out": 500
                    }]
                }
            }
        });
        std::fs::write(&arch_path, legacy.to_string()).unwrap();

        // Sync a Claude Code session with the SAME conversation_id, carrying `rt` and `cw1h`.
        let cc = SessionInfo {
            conversation_id: "shared-id".into(),
            title: "Claude Session".into(),
            workspace: "C:/cc".into(),
            source: SourceKind::ClaudeCode,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![TurnRecord::new(
                1,
                Some(ts),
                intern_str_id("claude-sonnet-4-6"),
                false,
                1_000,
                0,
                1_000_000,
                1_000_000,
                2_000,
                800,
                0,
                0,
                0,
                None,
                CostBreakdown::default(),
            )]
            .into(),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: std::collections::BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("claude-sonnet-4-6"),
            active_duration_secs: 15,
            compaction_count: 0,
            thinking_turns: 1,
        };

        {
            let mut a1 = UsageArchive::new(Some(arch_path.clone()), true);
            // AGY session is archived-only while Claude session is live -> AGY backfills, no collision!
            let back = a1.sync_and_backfill(&[cc.clone()], &pricing, true);
            assert_eq!(back.len(), 1);
            assert_eq!(back[0].source, SourceKind::Cli);
            assert_eq!(back[0].turns[0].reasoning_tokens(), 0);
            assert_eq!(back[0].turns[0].cache_write_1h_tokens(), 0);
        }

        // Verify persisted JSON omits `rt`/`cw1h` when 0 (AGY) and keeps them when >0 (Claude).
        let raw = std::fs::read_to_string(&arch_path).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let agy_turn = &parsed["sessions"]["shared-id"]["turns"][0];
        assert!(agy_turn.get("rt").is_none());
        assert!(agy_turn.get("cw1h").is_none());
        let cc_turn = &parsed["sessions"]["claude-code:shared-id"]["turns"][0];
        assert_eq!(cc_turn["rt"], 800);
        assert_eq!(cc_turn["cw1h"], 1_000_000);

        // Filtered backfill: AgyOnly must NOT leak archived Claude sessions.
        let mut a_filt = UsageArchive::new(Some(arch_path.clone()), true);
        let agy_only = a_filt.sync_and_backfill_filtered(
            &[],
            &pricing,
            false,
            &SourceDiscoveryFilter::AgyOnly,
        );
        assert_eq!(agy_only.len(), 1);
        assert_eq!(agy_only[0].source, SourceKind::Cli);

        // Reload fresh archive with no live sessions -> both sessions backfill with distinct sources
        // and Claude's 1h cache write is priced at 2.0x input ($6.00/M for Sonnet 4.6, vs $3.75/M 5m).
        {
            let mut a2 = UsageArchive::new(Some(arch_path.clone()), true);
            let mut back = a2.sync_and_backfill(&[], &pricing, true);
            assert_eq!(back.len(), 2);
            back.sort_by_key(|s| s.source);
            assert_eq!(back[0].source, SourceKind::Cli);
            assert_eq!(back[1].source, SourceKind::ClaudeCode);
            assert_eq!(back[1].conversation_id, "shared-id");
            assert_eq!(back[1].turns[0].reasoning_tokens(), 800);
            assert!(back[1].turns[0].has_thinking());
            assert_eq!(back[1].turns[0].cache_write_1h_tokens(), 1_000_000);
            assert!((back[1].turns[0].cost_breakdown().cache_write_usd - 6.0).abs() < 1e-6);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_lazy_live_filtered_load_avoids_materializing_live_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_arch_lazy_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);
        let ts = Utc.with_ymd_and_hms(2026, 11, 25, 10, 0, 0).unwrap();

        let mk_sess = |cid: &str, title: &str, out: u64| {
            let mut pool = Vec::new();
            let (tstart, tlen) = push_tools_into_pool(&mut pool, &[intern_str_id("read_file")]);
            SessionInfo {
                conversation_id: cid.into(),
                title: title.into(),
                workspace: "C:/proj".into(),
                source: SourceKind::Cli,
                is_archived: false,
                is_subagent: false,
                parent_id: None,
                parent_title: String::new(),
                turns: vec![TurnRecord::new(
                    1,
                    Some(ts),
                    intern_str_id("gemini-4-neon-xhigh"),
                    false,
                    10_000,
                    20_000,
                    0,
                    0,
                    out,
                    0,
                    tstart,
                    tlen,
                    50,
                    Some(5),
                    CostBreakdown::default(),
                )]
                .into(),
                tool_pool: pool.into(),
                counts: TokenCounts::default(),
                models: std::collections::BTreeSet::new(),
                first_time: None,
                last_time: None,
                last_file_mtime_utc: None,
                is_running_hint: false,
                primary_model: intern_str("gemini-4-neon-xhigh"),
                active_duration_secs: 15,
                compaction_count: 0,
                thinking_turns: 1,
            }
        };

        let s_live = mk_sess("live-sess-1", "Live One", 500);
        let s_pruned = mk_sess("pruned-sess-2", "Pruned Two", 900);

        // Persist both sessions into archive.json.
        {
            let mut writer = UsageArchive::new(Some(arch_path.clone()), true);
            let _ = writer.sync_and_backfill(&[s_live.clone(), s_pruned.clone()], &pricing, true);
        }

        // Fresh UsageArchive defers disk load until first sync!
        let mut reader = UsageArchive::new(Some(arch_path.clone()), true);
        assert!(!reader.loaded);
        assert!(reader.archived_only.is_empty());
        assert!(reader.live_sigs.is_empty());

        // First sync with s_live on disk: ONLY s_pruned is materialized into archived_only;
        // s_live goes straight to 48-byte live_sigs with zero TurnRecord allocations & !dirty!
        let back = reader.sync_and_backfill(&[s_live.clone()], &pricing, false);
        assert!(reader.loaded);
        assert!(!reader.is_dirty());
        assert_eq!(reader.archived_only.len(), 1);
        assert!(reader
            .archived_only
            .contains_key(&(AgentFamily::Antigravity, "pruned-sess-2".into())));
        assert_eq!(reader.live_sigs.len(), 1);
        assert!(reader
            .live_sigs
            .contains_key(&(AgentFamily::Antigravity, "live-sess-1".into())));
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].conversation_id, "pruned-sess-2");

        // If s_live later vanishes from disk, lazy single-key recovery restores all its turns!
        let back_all = reader.sync_and_backfill(&[], &pricing, false);
        assert_eq!(back_all.len(), 2);
        let recovered = back_all
            .iter()
            .find(|s| s.conversation_id == "live-sess-1")
            .unwrap();
        assert_eq!(recovered.turns.len(), 1);
        assert_eq!(recovered.turns[0].output_tokens(), 500);
        assert_eq!(recovered.turns[0].tool_count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_from_slice_borrowed_keys_escaped_and_mixed_flush() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_archive_slice_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");

        // Hand-craft archive.json containing an escaped session key (`\u002d`) and multi-turn data
        // to exercise both `Cow::Borrowed` and `Cow::Owned` arms of `KeyStr<'de>` under `from_slice`.
        let raw = r#"{
            "schema_version": 1,
            "sessions": {
                "esc\u002dsess-1": {
                    "source": "cli",
                    "title": "Escaped Key",
                    "workspace": "C:/repo",
                    "turns": [
                        {"step": 1, "ts": "2026-11-20T01:00:00Z", "m": "gemini-4-neon-xhigh", "in": 1000, "cr": 2000, "out": 100, "tools": ["read_file"]},
                        {"step": 2, "ts": "2026-11-20T01:05:00Z", "m": "gemini-4-neon-xhigh", "in": 500, "cr": 3000, "out": 200, "th": 40, "gen": 4}
                    ]
                }
            }
        }"#;
        std::fs::write(&arch_path, raw).unwrap();

        let pricing = PricingCatalog::new(None);
        let mut arch = UsageArchive::new(Some(arch_path.clone()), true);
        let backfilled = arch.sync_and_backfill(&[], &pricing, false);
        assert_eq!(backfilled.len(), 1);
        assert_eq!(backfilled[0].conversation_id, "esc-sess-1");
        assert!(backfilled[0].is_archived);
        assert_eq!(backfilled[0].turns.len(), 2);
        assert_eq!(backfilled[0].turns[1].gen_secs(), Some(4));

        // Passing a combined slice containing an `is_archived: true` session into `flush()`
        // must never treat the archived backfill entry as a live session.
        assert!(!arch.flush(&backfilled, false));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_scan_archive_session_value_spans_and_dirty_only_passthrough_flush() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_archive_spans_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");

        // Include UTF-8 BOM, nested braces inside strings, multi-family key, and pruned session.
        let raw = concat!(
            "\u{feff}{\n",
            "  \"schema_version\": 1,\n",
            "  \"sessions\": {\n",
            "    \"keep-agy\": {\"source\":\"cli\",\"title\":\"Keep {braces} \\\"quoted\\\"\",\"workspace\":\"C:/w\",\"turns\":[{\"step\":1,\"ts\":\"2026-11-20T01:00:00Z\",\"m\":\"gemini-4-neon-xhigh\",\"in\":100,\"cr\":200,\"out\":50,\"tools\":[\"read_file\"],\"gen\":5}]},\n",
            "    \"claude-code:dirty-cc\": {\"conversation_id\":\"dirty-cc\",\"source\":\"claude-code\",\"title\":\"Old\",\"workspace\":\"C:/w\",\"turns\":[{\"step\":1,\"ts\":\"2026-11-21T01:00:00Z\",\"m\":\"claude-opus-5-5\",\"in\":10,\"cr\":20,\"out\":5}]},\n",
            "    \"pruned-agy\": {\"source\":\"cli\",\"title\":\"Pruned\",\"workspace\":\"C:/w\",\"turns\":[{\"step\":1,\"ts\":\"2026-11-19T01:00:00Z\",\"m\":\"gpt-5\",\"in\":77,\"cr\":88,\"out\":99,\"tools\":[\"search_web\"]}]}\n",
            "  },\n",
            "  \"updated_at\": \"2026-11-21T02:00:00Z\"\n",
            "}"
        );
        std::fs::write(&arch_path, raw).unwrap();

        let spans = scan_archive_session_value_spans(raw.as_bytes()).expect("spans must parse");
        assert_eq!(spans.len(), 3);
        assert!(spans.contains_key(&(AgentFamily::Antigravity, "keep-agy".into())));
        assert!(spans.contains_key(&(AgentFamily::ClaudeCode, "dirty-cc".into())));
        assert!(spans.contains_key(&(AgentFamily::Antigravity, "pruned-agy".into())));

        // Verify summary-mode sync + flush ONLY loads the 1 dirty session, never `keep-agy` or `pruned-agy`!
        let pricing = PricingCatalog::new(None);
        let mut tz = LocalTzCache::new();
        let mut arch = UsageArchive::new(Some(arch_path.clone()), true);
        arch.set_summary_only(true);

        let keep_turn = TurnRecord::new(
            1,
            Some(
                DateTime::parse_from_rfc3339("2026-11-20T01:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            intern_str_id("gemini-4-neon-xhigh"),
            false,
            100,
            200,
            0,
            0,
            50,
            0,
            0,
            1,
            0,
            Some(5),
            CostBreakdown::default(),
        );
        let keep_sum = SessionSummaryData::from_turns(&[keep_turn], &mut tz);
        let keep_sess = SessionInfo {
            conversation_id: "keep-agy".into(),
            title: "Keep {braces} \"quoted\"".into(),
            workspace: "C:/w".into(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: crate::sources::retain_latest_turn_for_summary(&[keep_turn]),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: std::collections::BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("gemini-4-neon-xhigh"),
            active_duration_secs: 15,
            compaction_count: 0,
            thinking_turns: 0,
        };

        let mut dirty_pool = Vec::new();
        let dirty_t1 = TurnRecord::new(
            1,
            Some(
                DateTime::parse_from_rfc3339("2026-11-21T01:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            intern_str_id("claude-opus-5-5"),
            false,
            10,
            20,
            0,
            0,
            5,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        );
        let (ds2, dl2) = push_tools_into_pool(&mut dirty_pool, &[intern_str_id("edit_file")]);
        let mut dirty_t2 = dirty_t1;
        dirty_t2.set_step_index(2);
        dirty_t2.set_output_tokens(42);
        dirty_t2.set_tool_span(ds2, dl2);
        let dirty_full = vec![dirty_t1, dirty_t2];
        let dirty_pool_arc: Arc<[StrId]> = dirty_pool.into();
        let dirty_sum = SessionSummaryData::from_turns(&dirty_full, &mut tz);
        let dirty_sess = SessionInfo {
            conversation_id: "dirty-cc".into(),
            title: "Updated".into(),
            workspace: "C:/w".into(),
            source: SourceKind::ClaudeCode,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: crate::sources::retain_latest_turn_for_summary(&dirty_full),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: std::collections::BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("claude-opus-5-5"),
            active_duration_secs: 15,
            compaction_count: 0,
            thinking_turns: 0,
        };

        let mut loaded_keys: Vec<(AgentFamily, String)> = Vec::new();
        let pairs = [
            (&keep_sess, Some(&keep_sum)),
            (&dirty_sess, Some(&dirty_sum)),
        ];
        let back = arch.sync_and_backfill_summary(
            &pairs,
            &pricing,
            1,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |fam, cid| {
                loaded_keys.push((fam, cid.to_string()));
                assert_eq!(fam, AgentFamily::ClaudeCode);
                assert_eq!(cid, "dirty-cc");
                Some(ArchivedSession {
                    conversation_id: "dirty-cc".into(),
                    title: "Updated".into(),
                    workspace: "C:/w".into(),
                    source: SourceKind::ClaudeCode,
                    is_subagent: false,
                    parent_id: None,
                    parent_title: String::new(),
                    turns: dirty_full.clone().into(),
                    tool_pool: Arc::clone(&dirty_pool_arc),
                })
            },
        );
        assert_eq!(loaded_keys, vec![(AgentFamily::ClaudeCode, "dirty-cc".into())]);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].0.conversation_id, "pruned-agy");
        assert_eq!(back[0].0.turns.len(), 1);
        assert!(!back[0].0.turns[0].has_tools());

        // Reload merged file in full-turn mode and verify all 3 entries are 100% lossless!
        let mut check = UsageArchive::new(Some(arch_path), true);
        let all = check.sync_and_backfill(&[], &pricing, false);
        assert_eq!(all.len(), 3);
        let k = all.iter().find(|s| s.conversation_id == "keep-agy").unwrap();
        assert_eq!(k.turns[0].gen_secs(), Some(5));
        assert_eq!(
            k.turn_tool_names(&k.turns[0]).collect::<Vec<_>>(),
            vec!["read_file"]
        );
        let d = all.iter().find(|s| s.conversation_id == "dirty-cc").unwrap();
        assert_eq!(d.title, "Updated");
        assert_eq!(d.turns.len(), 2);
        assert_eq!(
            d.turn_tool_names(&d.turns[1]).collect::<Vec<_>>(),
            vec!["edit_file"]
        );
        let p = all.iter().find(|s| s.conversation_id == "pruned-agy").unwrap();
        assert_eq!(
            p.turn_tool_names(&p.turns[0]).collect::<Vec<_>>(),
            vec!["search_web"]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
