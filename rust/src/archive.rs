//! Lightweight local usage archive stored ONLY in the application's own directory as monthly
//! shards (`archive/YYYY-MM.json`, plus `archive/undated.json` for timestamp-less sessions) so
//! history survives when Antigravity prunes old sessions from `~/.gemini` without rewriting cold
//! historical months on every debounce cycle.
//!
//! Safety, Privacy & Compatibility:
//!   - NEVER writes inside `~/.gemini`, `~/.claude`, `~/.codex`, or `~/.grok`.
//!   - Stores only compact turn telemetry (timestamp, model, token counters, tool names,
//!     thinking length) and session metadata — never raw prompts or file contents.
//!   - Live sessions currently on disk ALWAYS take precedence over archived entries,
//!     guaranteeing zero double-counting.
//!   - Streaming `serde` reader & writer (zero intermediate `serde_json::Value` DOM or full-file
//!     `String`), keeping 100% `schema_version: 1` per-shard compatibility.
//!   - Smooth backward-compatible migration: when a legacy monolithic `archive.json` is detected,
//!     it is atomically split into monthly shards, verified key-for-key against disk, and only
//!     then safely renamed to `archive.json.bak` (zero data loss on crash or read-only runs).
//!   - Dirty-month-only persistence: idle cycles perform ZERO disk writes, and active sessions
//!     only rewrite their own month's shard (`archive/YYYY-MM.json`).
//!   - Zero live-session turn duplication in RAM: persisted live sessions are tracked via a compact
//!     `LiveArchiveSig` fingerprint and serialized directly from `&[SessionInfo]`.

use chrono::{DateTime, Datelike, Local, Utc};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::pricing::{CostBreakdown, CostCalcMode, PricingCatalog};
use crate::quota::{atomic_write_file_with, default_companion_path};
use crate::sources::{
    deserialize_trimmed_interned_id, last_turn_archive_sig_from, skip_json_string_bytes,
    skip_json_value_bytes, skip_json_ws_bytes, FlexTimestamp, FlexU64, InternedStrIdSeed, KeyStr,
    LastTurnArchiveSig, OptFlexBool, OptFlexF64, OptFlexI64, OptFlexString, SessionSummaryData,
    SummaryAccumulator,
};
use crate::stats::{
    compute_active_duration_secs, compute_primary_model, is_compaction_model,
    price_turn_record_with_mode, turn_tool_ids_from_pool, AgentFamily, LocalTzCache, SessionInfo,
    SourceDiscoveryFilter, SourceKind, StrId, TokenCounts, TurnRecord,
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
    turns.last().map(|t| last_turn_archive_sig_from(t, t.tool_count()))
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

/// Monthly archive shard identifier (`archive/YYYY-MM.json`, or `archive/undated.json`).
/// Variant ordering places `Undated` before dated months so ascending shard loads let newer
/// dated shards supersede older/undated entries if a duplicate ever appears after an interrupted move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ShardId {
    Undated,
    Month { year: i32, month: u8 },
}

impl ShardId {
    pub fn from_utc(dt: DateTime<Utc>) -> Self {
        Self::Month {
            year: dt.year(),
            month: dt.month() as u8,
        }
    }

    pub fn from_opt_utc(dt: Option<DateTime<Utc>>) -> Self {
        dt.map_or(Self::Undated, Self::from_utc)
    }

    pub fn filename(&self) -> String {
        match *self {
            Self::Undated => "undated.json".to_string(),
            Self::Month { year, month } => format!("{year:04}-{month:02}.json"),
        }
    }

    pub fn parse_filename(name: &str) -> Option<Self> {
        if name == "undated.json" {
            return Some(Self::Undated);
        }
        let stem = name.strip_suffix(".json")?;
        let bytes = stem.as_bytes();
        if bytes.len() != 7 || bytes[4] != b'-' {
            return None;
        }
        if !bytes[0..4].iter().all(u8::is_ascii_digit)
            || !bytes[5..7].iter().all(u8::is_ascii_digit)
        {
            return None;
        }
        let year: i32 = stem[0..4].parse().ok()?;
        let month: u8 = stem[5..7].parse().ok()?;
        if (1..=12).contains(&month) {
            Some(Self::Month { year, month })
        } else {
            None
        }
    }

    pub fn path_in(&self, shard_dir: &Path) -> PathBuf {
        shard_dir.join(self.filename())
    }
}

/// Derives the monthly shard directory (`<dir>/archive`) from the legacy companion path
/// (`<dir>/archive.json`).
pub fn shard_dir_for_archive_path(path: &Path) -> PathBuf {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) {
        path.with_extension("")
    } else {
        path.to_path_buf()
    }
}

fn choose_legacy_backup_path(legacy_path: &Path) -> PathBuf {
    let mut primary = legacy_path.as_os_str().to_os_string();
    primary.push(".bak");
    let primary_path = PathBuf::from(primary);
    if !primary_path.exists() {
        return primary_path;
    }
    let ts = Utc::now().timestamp();
    let mut fallback = legacy_path.as_os_str().to_os_string();
    fallback.push(format!(".migrated.{ts}.bak"));
    PathBuf::from(fallback)
}

fn is_symlink_path(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn discover_shard_files(shard_dir: &Path) -> Vec<(ShardId, PathBuf)> {
    if crate::sources::stat_dir_fast(shard_dir).is_none() {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(shard_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(shard_id) = ShardId::parse_filename(name_str) else {
            continue;
        };
        let path = entry.path();
        if crate::sources::stat_regular_file_fast(&path).is_some() {
            found.push((shard_id, path));
        }
    }
    found.sort_unstable_by_key(|(id, _)| *id);
    found
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DiskLoc {
    Legacy,
    Shard(ShardId),
}

#[derive(Default)]
struct ShardMap {
    by_family: [HashMap<String, DiskLoc>; 5],
}

impl ShardMap {
    #[inline]
    fn get(&self, family: AgentFamily, cid: &str) -> Option<DiskLoc> {
        self.by_family[family_slot(family)].get(cid).copied()
    }

    #[inline]
    fn insert(&mut self, (family, cid): (AgentFamily, String), loc: DiskLoc) -> Option<DiskLoc> {
        self.by_family[family_slot(family)].insert(cid, loc)
    }

    fn clear(&mut self) {
        for m in &mut self.by_family {
            m.clear();
        }
    }
}

fn shard_for_turns(turns: &[TurnRecord]) -> ShardId {
    ShardId::from_opt_utc(turns.iter().filter_map(|t| t.timestamp_utc()).max())
}

fn shard_for_session(s: &SessionInfo) -> ShardId {
    let ts = s
        .turns
        .iter()
        .filter_map(|t| t.timestamp_utc())
        .max()
        .or_else(|| s.last_time.map(|dt| dt.with_timezone(&Utc)))
        .or_else(|| s.first_time.map(|dt| dt.with_timezone(&Utc)));
    ShardId::from_opt_utc(ts)
}

fn shard_for_session_with_summary(
    s: &SessionInfo,
    summary: Option<&SessionSummaryData>,
) -> ShardId {
    let ts = summary
        .and_then(|sum| sum.last_time_utc.or(sum.first_time_utc))
        .or_else(|| s.turns.iter().filter_map(|t| t.timestamp_utc()).max())
        .or_else(|| s.last_time.map(|dt| dt.with_timezone(&Utc)))
        .or_else(|| s.first_time.map(|dt| dt.with_timezone(&Utc)));
    ShardId::from_opt_utc(ts)
}

// Skip session values while extracting the optional schema-v1 write timestamp.
fn shard_timestamp(bytes: &[u8]) -> Option<DateTime<Utc>> {
    struct Timestamp;
    impl<'de> Visitor<'de> for Timestamp {
        type Value = Option<DateTime<Utc>>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("archive object") }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut timestamp = None;
            while let Some(KeyStr(k)) = map.next_key()? {
                if k == "updated_at" {
                    let OptFlexString(value) = map.next_value()?;
                    timestamp = value.and_then(|s| s.parse().ok());
                } else { map.next_value::<IgnoredAny>()?; }
            }
            Ok(timestamp)
        }
    }
    serde_json::Deserializer::from_slice(bytes).deserialize_map(Timestamp).ok().flatten()
}

fn shard_for_archived(a: &ArchivedSession) -> ShardId {
    shard_for_turns(&a.turns)
}

pub struct UsageArchive {
    /// Legacy companion path (`<dir>/archive.json`); monthly shards live under
    /// `shard_dir_for_archive_path(path)` (`<dir>/archive/YYYY-MM.json`).
    path: Option<PathBuf>,
    enabled: bool,
    /// When `true`, reads archive shards / legacy `archive.json` for backfill ONLY and NEVER
    /// writes, migrates, renames, or deletes any archive files on disk (used by CLI queries).
    read_only: bool,
    /// When `true`, never retains full historical `TurnRecord` arrays in RAM for pruned sessions
    /// and flushes updates via per-shard streaming raw-JSON pass-through merge (copying unchanged
    /// sessions verbatim from the dirty shard and loading only dirty active sessions one at a time).
    summary_only: bool,
    cost_mode: CostCalcMode,
    /// Deferred initial load flag: shards are parsed on first `sync_and_backfill_*` with live-key
    /// filtering so live sessions never allocate `TurnRecord` buffers at startup.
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
    /// Keys confirmed present on disk, mapped to either legacy `archive.json` or their monthly shard.
    on_disk_locs: ShardMap,
    /// Monthly shards that have pending writes (dirty/new sessions or cross-month removals).
    /// When empty, idle cycles perform ZERO disk writes.
    dirty_shards: HashSet<ShardId>,
    /// Shards that failed to read or parse during initial load or vanished-session recovery.
    /// Full-turn `persist_dirty_shards` refuses to overwrite any shard in this set (fail-closed)
    /// until recovery succeeds, preventing silent data loss of unrecovered entries.
    unrecovered_shards: HashSet<ShardId>,
    shard_updated_at: HashMap<ShardId, DateTime<Utc>>,
    /// Vanished live session keys whose recovery from disk failed and must be retried.
    pending_vanished_recovery: HashSet<(AgentFamily, String)>,
    /// Old-month shard keys awaiting safe prune AFTER the moved session was confirmed written to
    /// its destination month shard (crash-safe & retry-safe across transient I/O errors).
    pending_prunes: HashMap<ShardId, HashSet<(AgentFamily, String)>>,
    /// `true` if a legacy monolithic `archive.json` was observed during a read-only load (or a
    /// prior migration failed) and should be atomically migrated on the next persistable sync.
    legacy_pending_migration: bool,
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
            read_only: false,
            summary_only: false,
            cost_mode: CostCalcMode::Auto,
            loaded: !enabled,
            archived_only: HashMap::new(),
            archived_summaries: HashMap::new(),
            dirty_live_keys: HashSet::new(),
            live_sigs: LiveSigMap::default(),
            on_disk_locs: ShardMap::default(),
            dirty_shards: HashSet::new(),
            unrecovered_shards: HashSet::new(),
            shard_updated_at: HashMap::new(),
            pending_vanished_recovery: HashSet::new(),
            pending_prunes: HashMap::new(),
            legacy_pending_migration: false,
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
            self.on_disk_locs.clear();
            self.dirty_shards.clear();
            self.unrecovered_shards.clear();
            self.shard_updated_at.clear();
            self.pending_vanished_recovery.clear();
            self.pending_prunes.clear();
            self.legacy_pending_migration = false;
            self.cached_backfill.clear();
            self.cached_backfill_summaries.clear();
            self.cached_backfill_dirty = true;
        }
    }

    pub fn default_path() -> Option<PathBuf> {
        default_companion_path("archive.json")
    }

    pub fn shard_dir(&self) -> Option<PathBuf> {
        self.path.as_deref().map(shard_dir_for_archive_path)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub fn set_cost_calc_mode(&mut self, mode: CostCalcMode) {
        if self.cost_mode != mode {
            self.cost_mode = mode;
            self.cached_backfill_dirty = true;
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn is_dirty(&self) -> bool {
        !self.dirty_shards.is_empty()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Returns readable archive files ordered from lowest to highest precedence:
    /// legacy `archive.json` (if still present) followed by monthly shards in ascending order.
    fn archive_read_sources(&self) -> (Vec<(DiskLoc, PathBuf)>, bool) {
        let Some(legacy_path) = &self.path else {
            return (Vec::new(), false);
        };
        let mut sources = Vec::new();
        let legacy_exists = crate::sources::stat_regular_file_fast(legacy_path).is_some();
        if legacy_exists {
            sources.push((DiskLoc::Legacy, legacy_path.clone()));
        }
        let shard_dir = shard_dir_for_archive_path(legacy_path);
        for (shard_id, path) in discover_shard_files(&shard_dir) {
            sources.push((DiskLoc::Shard(shard_id), path));
        }
        (sources, legacy_exists)
    }

    /// Atomically migrates a legacy monolithic `archive.json` into monthly `archive/YYYY-MM.json`
    /// shards via lossless raw-JSON byte pass-through, verifies every expected session key can be
    /// read back from the written shards, and only then renames `archive.json` -> `archive.json.bak`.
    ///
    /// Never modifies or removes `archive.json` if parsing, shard writing, or verification fails.
    fn migrate_legacy_monolith_if_needed(&mut self) -> Result<bool, String> {
        if self.read_only {
            return Ok(false);
        }
        let Some(legacy_path) = self.path.clone() else {
            return Ok(false);
        };
        if crate::sources::stat_regular_file_fast(&legacy_path).is_none() {
            self.legacy_pending_migration = false;
            return Ok(false);
        }
        let shard_dir = shard_dir_for_archive_path(&legacy_path);
        if is_symlink_path(&shard_dir) {
            return Err(format!("拒绝写入符号链接归档目录: {}", shard_dir.display()));
        }

        let legacy_bytes =
            std::fs::read(&legacy_path).map_err(|e| format!("读取旧归档失败: {e}"))?;
        let raw_spans = scan_archive_session_value_spans_vec(&legacy_bytes)
            .ok_or_else(|| "旧归档 JSON 结构无效，跳过迁移并保留原文件".to_string())?;

        // W3-1: Check ALL existing monthly shards first so legacy migration never imports
        // an older legacy copy into a newly timestamped shard when another month already
        // holds a newer copy of the same canonical session key.
        let mut already_in_shard: HashMap<(AgentFamily, String), ShardId> = HashMap::new();
        for (existing_sid, existing_path) in discover_shard_files(&shard_dir) {
            let (_, existing_spans) = read_existing_shard_spans_fail_closed(&existing_path)?;
            for k in existing_spans.into_keys() {
                already_in_shard.insert(k, existing_sid);
            }
        }

        let mut by_shard: BTreeMap<ShardId, HashMap<(AgentFamily, String), (usize, usize)>> =
            BTreeMap::new();
        let mut expected_keys: HashMap<(AgentFamily, String), ShardId> =
            HashMap::with_capacity(raw_spans.len());

        for (raw_key, val_start, val_end) in raw_spans {
            let mut de = serde_json::Deserializer::from_slice(&legacy_bytes[val_start..val_end]);
            let meta = de::DeserializeSeed::deserialize(
                ArchiveSessionMetaOnlySeed {
                    raw_key: raw_key.as_str(),
                },
                &mut de,
            )
            .map_err(|e| format!("解析旧归档会话元数据失败: {e}"))?;
            if let Some((actual_key, shard_id, turns_count)) = meta {
                if turns_count == 0 {
                    continue;
                }
                if let Some(&existing_sid) = already_in_shard.get(&actual_key) {
                    expected_keys.insert(actual_key, existing_sid);
                    continue;
                }
                expected_keys.insert(actual_key.clone(), shard_id);
                by_shard
                    .entry(shard_id)
                    .or_default()
                    .insert(actual_key, (val_start, val_end));
            }
        }

        std::fs::create_dir_all(&shard_dir).map_err(|e| format!("无法创建分片目录: {e}"))?;
        let updated_at = Utc::now().to_rfc3339();

        for (&shard_id, legacy_entries) in &by_shard {
            let shard_path = shard_id.path_in(&shard_dir);
            let (existing_bytes, existing_spans) =
                read_existing_shard_spans_fail_closed(&shard_path)?;

            let mut all_keys: HashSet<(AgentFamily, String)> =
                HashSet::with_capacity(existing_spans.len() + legacy_entries.len());
            for k in existing_spans.keys() {
                all_keys.insert(k.clone());
            }
            for k in legacy_entries.keys() {
                all_keys.insert(k.clone());
            }
            let mut sorted_keys: Vec<(AgentFamily, String)> = all_keys.into_iter().collect();
            sorted_keys.sort_unstable();

            atomic_write_file_with(&shard_path, true, |bw| {
                write_raw_passthrough_shard(bw, &sorted_keys, &updated_at, |key| {
                    if let Some(&(s, e)) = existing_spans.get(key) {
                        Some(&existing_bytes[s..e])
                    } else if let Some(&(s, e)) = legacy_entries.get(key) {
                        Some(&legacy_bytes[s..e])
                    } else {
                        None
                    }
                })
            })?;
        }

        // Strict verification pass: confirm every non-empty legacy session key is readable back
        // from the written monthly shard files before renaming legacy `archive.json`.
        let mut verified_keys: HashSet<(AgentFamily, String)> =
            HashSet::with_capacity(expected_keys.len());
        for &shard_id in by_shard.keys() {
            let shard_path = shard_id.path_in(&shard_dir);
            let verify_bytes =
                std::fs::read(&shard_path).map_err(|e| format!("校验分片读取失败: {e}"))?;
            let verify_spans = scan_archive_session_value_spans_vec(&verify_bytes)
                .ok_or_else(|| format!("校验分片 JSON 解析失败: {}", shard_path.display()))?;
            for (raw_key, s, e) in verify_spans {
                let mut de = serde_json::Deserializer::from_slice(&verify_bytes[s..e]);
                if let Ok(Some((actual_key, _, turns_count))) = de::DeserializeSeed::deserialize(
                    ArchiveSessionMetaOnlySeed {
                        raw_key: raw_key.as_str(),
                    },
                    &mut de,
                ) {
                    if turns_count > 0 {
                        verified_keys.insert(actual_key);
                    }
                }
            }
        }
        for key in expected_keys.keys() {
            if !already_in_shard.contains_key(key) && !verified_keys.contains(key) {
                return Err(format!(
                    "旧归档迁移校验失败（缺失会话 {}:{}），已保留原 archive.json",
                    key.0.as_str(),
                    key.1
                ));
            }
        }

        let backup_path = choose_legacy_backup_path(&legacy_path);
        match std::fs::rename(&legacy_path, &backup_path) {
            Ok(()) => {}
            Err(_) if !legacy_path.exists() => {
                // Another concurrent Gauge instance already completed the rename.
            }
            Err(e) => {
                self.legacy_pending_migration = true;
                return Err(format!("备份旧归档失败（分片已写完校验）: {e}"));
            }
        }

        self.legacy_pending_migration = false;
        for (key, shard_id) in expected_keys {
            self.on_disk_locs.insert(key, DiskLoc::Shard(shard_id));
        }
        Ok(true)
    }

    /// Selects the minimal set of archive files needed to recover `only_keys`.
    fn target_sources_for_keys(
        &self,
        only_keys: Option<&HashSet<(AgentFamily, String)>>,
    ) -> Vec<(DiskLoc, PathBuf)> {
        let (all_sources, _) = self.archive_read_sources();
        let Some(wanted) = only_keys else {
            return all_sources;
        };
        let mut needed_shards: HashSet<ShardId> = HashSet::new();
        let mut need_legacy = false;
        let mut need_all = false;
        for (fam, cid) in wanted {
            match self.on_disk_locs.get(*fam, cid) {
                Some(DiskLoc::Shard(sid)) => {
                    needed_shards.insert(sid);
                }
                Some(DiskLoc::Legacy) => {
                    need_legacy = true;
                }
                None => {
                    need_all = true;
                    break;
                }
            }
        }
        if need_all {
            return all_sources;
        }
        all_sources
            .into_iter()
            .filter(|(loc, _)| match loc {
                DiskLoc::Legacy => need_legacy,
                DiskLoc::Shard(sid) => needed_shards.contains(sid),
            })
            .collect()
    }

    /// Partitions targeted recovery keys by their authoritative `on_disk_locs` so a shard
    /// containing a stale unpruned duplicate cannot overwrite a session whose winning copy lives
    /// in an earlier-enumerated shard.
    fn partition_keys_by_loc(
        &self,
        wanted: &HashSet<(AgentFamily, String)>,
    ) -> (HashMap<DiskLoc, HashSet<(AgentFamily, String)>>, HashSet<(AgentFamily, String)>) {
        let mut by_loc: HashMap<DiskLoc, HashSet<(AgentFamily, String)>> = HashMap::new();
        let mut unknown: HashSet<(AgentFamily, String)> = HashSet::new();
        for key in wanted {
            match self.on_disk_locs.get(key.0, &key.1) {
                Some(loc) => {
                    by_loc.entry(loc).or_default().insert(key.clone());
                }
                None => {
                    unknown.insert(key.clone());
                }
            }
        }
        (by_loc, unknown)
    }

    /// Parses archive shard(s) via `serde_json::from_slice` with zero-copy borrowed `&str` keys.
    /// When `only_keys` is `Some`, reads only the shard(s) holding the vanished keys.
    /// Any shard that fails to read or parse is recorded in `unrecovered_shards` (fail-closed).
    fn load(&mut self, only_keys: Option<&HashSet<(AgentFamily, String)>>) -> bool {
        let sources = self.target_sources_for_keys(only_keys);
        let partitioned = only_keys.map(|w| self.partition_keys_by_loc(w));
        let mut failed_shards: HashSet<ShardId> = HashSet::new();
        let mut clean_locs: HashSet<DiskLoc> = HashSet::new();
        let mut any_failed = false;

        for (loc, path) in sources {
            let scoped_keys: Option<HashSet<(AgentFamily, String)>> =
                partitioned.as_ref().map(|(by_loc, unknown)| {
                    let mut ks = by_loc.get(&loc).cloned().unwrap_or_default();
                    ks.extend(unknown.iter().cloned());
                    ks
                });
            if scoped_keys.as_ref().is_some_and(HashSet::is_empty) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                any_failed = true;
                if let DiskLoc::Shard(sid) = loc {
                    failed_shards.insert(sid);
                }
                continue;
            };
            let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
            let mut de = serde_json::Deserializer::from_slice(slice);
            let seed = ArchiveRootSeed {
                only_keys: scoped_keys.as_ref(),
                loc,
                out: &mut self.archived_only,
                on_disk_locs: &mut self.on_disk_locs,
            };
            if de::DeserializeSeed::deserialize(seed, &mut de).is_err() {
                any_failed = true;
                if let DiskLoc::Shard(sid) = loc {
                    failed_shards.insert(sid);
                }
            } else {
                clean_locs.insert(loc);
            }
        }

        if let Some(wanted) = only_keys {
            for key in wanted {
                if self.archived_only.contains_key(key) {
                    self.pending_vanished_recovery.remove(key);
                } else {
                    let missing_expected_source = match self.on_disk_locs.get(key.0, &key.1) {
                        Some(loc) => !clean_locs.contains(&loc),
                        None => false,
                    };
                    if any_failed || missing_expected_source {
                        any_failed = true;
                        self.pending_vanished_recovery.insert(key.clone());
                        if let Some(DiskLoc::Shard(sid)) = self.on_disk_locs.get(key.0, &key.1) {
                            failed_shards.insert(sid);
                        }
                    }
                }
            }
        }

        for sid in &failed_shards {
            self.unrecovered_shards.insert(*sid);
        }
        // Clear `unrecovered_shards` for any shard that no longer has a read/parse error
        // AND has no remaining pending vanished keys pointing to it.
        if only_keys.is_none() && !self.unrecovered_shards.is_empty() {
            let still_pending_shards: HashSet<ShardId> = self
                .pending_vanished_recovery
                .iter()
                .filter_map(|(f, c)| match self.on_disk_locs.get(*f, c) {
                    Some(DiskLoc::Shard(sid)) => Some(sid),
                    _ => None,
                })
                .collect();
            self.unrecovered_shards
                .retain(|sid| !clean_locs.contains(&DiskLoc::Shard(*sid)) || failed_shards.contains(sid) || still_pending_shards.contains(sid));
        }

        self.cached_backfill_dirty = true;
        !any_failed
    }

    /// Lazy initial load filtered by `live_keys`:
    /// - Reads each archive shard once into a transient byte buffer (dropped immediately) so
    ///   `serde_json::Deserializer::from_slice` borrows all object keys with zero heap allocs.
    /// - For keys ALREADY present in `live_keys`, computes ONLY their 48-byte `LiveArchiveSig`
    ///   without allocating any `Vec<TurnRecord>` or `tool_names` buffers.
    /// - For pruned historical keys NOT in `live_keys`, materializes full `ArchivedSession`s for backfill.
    /// - Marks any unreadable/corrupt shard in `unrecovered_shards` so full-turn persist fails closed.
    fn load_initial_filtered(&mut self, live_keys: &HashSet<(AgentFamily, &str)>) {
        self.load_initial(live_keys, false);
    }

    fn load_initial_filtered_summary(&mut self, live_keys: &HashSet<(AgentFamily, &str)>) {
        self.load_initial(live_keys, true);
    }

    fn load_initial(&mut self, live_keys: &HashSet<(AgentFamily, &str)>, summary: bool) {
        self.loaded = true;
        let (sources, legacy_exists) = self.archive_read_sources();
        self.legacy_pending_migration = legacy_exists;
        let mut tz_cache = LocalTzCache::new();
        for (loc, path) in sources {
            if !self.load_initial_shard(loc, &path, live_keys, summary, &mut tz_cache) {
                if let DiskLoc::Shard(sid) = loc {
                    self.unrecovered_shards.insert(sid);
                }
            }
        }
        self.cached_backfill_dirty = true;
    }

    fn load_initial_shard(&mut self, loc: DiskLoc, path: &Path,
        live_keys: &HashSet<(AgentFamily, &str)>, summary: bool, tz_cache: &mut LocalTzCache,
    ) -> bool {
        let Ok(bytes) = std::fs::read(path) else { return false };
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let mut de = serde_json::Deserializer::from_slice(slice);
        let mut locs = ShardMap::default();
        let mut sigs = LiveSigMap::default();
        let mut full = HashMap::new();
        let mut summaries = HashMap::new();
        let mut mismatched = HashSet::new();
        let result = if summary {
            de::DeserializeSeed::deserialize(ArchiveInitialSummaryRootSeed {
                live_keys, loc, archived_summaries: &mut summaries, live_sigs: &mut sigs,
                on_disk_locs: &mut locs, mismatched: &mut mismatched, tz_cache,
            }, &mut de)
        } else {
            de::DeserializeSeed::deserialize(ArchiveInitialRootSeed {
                live_keys, loc, archived_only: &mut full, live_sigs: &mut sigs,
                on_disk_locs: &mut locs, mismatched: &mut mismatched,
            }, &mut de)
        };
        if result.is_err() || de.end().is_err() { return false; }
        if !mismatched.is_empty() {
            let mut de = serde_json::Deserializer::from_slice(slice);
            let result = if summary {
                de::DeserializeSeed::deserialize(ArchiveSummaryRootSeed {
                    only_keys: Some(&mismatched), loc, out: &mut summaries,
                    on_disk_locs: &mut locs, tz_cache,
                }, &mut de)
            } else {
                de::DeserializeSeed::deserialize(ArchiveRootSeed {
                    only_keys: Some(&mismatched), loc, out: &mut full, on_disk_locs: &mut locs,
                }, &mut de)
            };
            if result.is_err() { return false; }
        }
        if let DiskLoc::Shard(sid) = loc {
            if let Some(ts) = shard_timestamp(slice) { self.shard_updated_at.insert(sid, ts); }
        }

        for (slot, keys) in locs.by_family.into_iter().enumerate() {
            for (cid, _) in keys {
                let key = (slot_family(slot), cid);
                if let (Some(DiskLoc::Shard(old)), DiskLoc::Shard(new)) =
                    (self.on_disk_locs.get(key.0, &key.1), loc)
                {
                    if old != new {
                        let count = |sigs: &LiveSigMap, full: &HashMap<_, ArchivedSession>,
                                     summaries: &HashMap<_, ArchivedSessionSummary>| {
                            sigs.by_family[slot].get(&key.1).map(|s| s.turns_len)
                                .or_else(|| full.get(&key).map(|a| a.turns.len()))
                                .or_else(|| summaries.get(&key).map(|a| a.summary.turns_count))
                                .unwrap_or(0)
                        };
                        let old_rank = (self.shard_updated_at.get(&old), count(&self.live_sigs, &self.archived_only, &self.archived_summaries), old);
                        let new_rank = (self.shard_updated_at.get(&new), count(&sigs, &full, &summaries), new);
                        let loser = if new_rank > old_rank { old } else { new };
                        self.pending_prunes.entry(loser).or_default().insert(key.clone());
                        self.dirty_shards.insert(loser);
                        if loser == new { continue; }
                    }
                }
                self.on_disk_locs.insert(key.clone(), loc);
                if let Some(sig) = sigs.by_family[slot].remove(&key.1) {
                    self.live_sigs.insert(key.clone(), sig);
                }
                if let Some(entry) = full.remove(&key) { self.archived_only.insert(key.clone(), entry); }
                if let Some(entry) = summaries.remove(&key) { self.archived_summaries.insert(key, entry); }
            }
        }
        true
    }

    fn next_shard_timestamp(&self) -> Result<DateTime<Utc>, String> {
        let now = Utc::now();
        if let Some(&latest) = self.shard_updated_at.values().max().filter(|&&ts| ts >= now) {
            latest.checked_add_signed(chrono::Duration::milliseconds(1)).ok_or_else(|| "archive timestamp exhausted".into())
        } else {
            Ok(now)
        }
    }

    /// Recovers specific vanished sessions from their target shard(s) as compact
    /// `ArchivedSessionSummary` without allocating historical `TurnRecord` arrays.
    fn load_summaries_only(&mut self, only_keys: &HashSet<(AgentFamily, String)>) -> bool {
        let sources = self.target_sources_for_keys(Some(only_keys));
        let (by_loc, unknown) = self.partition_keys_by_loc(only_keys);
        let mut tz_cache = LocalTzCache::new();
        let mut any_failed = false;
        for (loc, path) in sources {
            let mut scoped_keys = by_loc.get(&loc).cloned().unwrap_or_default();
            scoped_keys.extend(unknown.iter().cloned());
            if scoped_keys.is_empty() {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                any_failed = true;
                continue;
            };
            let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
            let mut de = serde_json::Deserializer::from_slice(slice);
            let seed = ArchiveSummaryRootSeed {
                only_keys: Some(&scoped_keys),
                loc,
                out: &mut self.archived_summaries,
                on_disk_locs: &mut self.on_disk_locs,
                tz_cache: &mut tz_cache,
            };
            if de::DeserializeSeed::deserialize(seed, &mut de).is_err() {
                any_failed = true;
            }
        }
        for key in only_keys {
            if self.archived_summaries.contains_key(key) {
                self.pending_vanished_recovery.remove(key);
            } else if any_failed {
                self.pending_vanished_recovery.insert(key.clone());
            }
        }
        self.cached_backfill_dirty = true;
        !any_failed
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
            if allow_persist {
                let _ = self.migrate_legacy_monolith_if_needed();
            }
            self.load_initial_filtered(&live_keys);
        } else if allow_persist && self.legacy_pending_migration {
            let _ = self.migrate_legacy_monolith_if_needed();
        }

        let mut any_live_changed = false;

        for item in live_sessions {
            let s = item.borrow();
            if s.is_archived {
                continue;
            }
            let family = s.source.agent_family();
            let target_shard = shard_for_session(s);
            let new_sig = sig_from_session(s);
            let prev_loc = self.on_disk_locs.get(family, &s.conversation_id);
            let moved_from_shard = match prev_loc {
                Some(DiskLoc::Shard(old)) if old != target_shard => Some(old),
                _ => None,
            };

            if let Some(prev_sig) = self.live_sigs.get_mut(family, &s.conversation_id) {
                if *prev_sig != new_sig || moved_from_shard.is_some() || prev_loc.is_none() {
                    *prev_sig = new_sig;
                    self.dirty_shards.insert(target_shard);
                    if let Some(old_shard) = moved_from_shard {
                        self.dirty_shards.insert(old_shard);
                    }
                    any_live_changed = true;
                }
                continue;
            }

            let key = (family, s.conversation_id.clone());
            let prev_arch_sig = self.archived_only.get(&key).map(sig_from_archived);
            let matches_disk_loc = matches!(
                prev_loc,
                Some(DiskLoc::Legacy) | Some(DiskLoc::Shard(_))
            ) && moved_from_shard.is_none();
            match prev_arch_sig {
                Some(prev_sig) if prev_sig == new_sig && matches_disk_loc => {
                    // Live session matches what is already on disk in the same shard: drop duplicate
                    // ArchivedSession immediately and retain only the 48-byte LiveArchiveSig!
                    self.archived_only.remove(&key);
                    self.live_sigs.insert(key, new_sig);
                    self.cached_backfill_dirty = true;
                }
                Some(_) => {
                    // Live session updated or moved across months since archive was last written.
                    self.dirty_shards.insert(target_shard);
                    if let Some(old_shard) = moved_from_shard {
                        self.dirty_shards.insert(old_shard);
                    }
                    any_live_changed = true;
                    if prev_loc.is_some() {
                        self.archived_only.remove(&key);
                        self.live_sigs.insert(key, new_sig);
                    } else {
                        self.archived_only.insert(key, archived_from_session(s));
                    }
                    self.cached_backfill_dirty = true;
                }
                None => {
                    // Brand-new live session not yet in archive shards.
                    self.dirty_shards.insert(target_shard);
                    if let Some(old_shard) = moved_from_shard {
                        self.dirty_shards.insert(old_shard);
                    }
                    any_live_changed = true;
                    self.archived_only.insert(key, archived_from_session(s));
                    self.cached_backfill_dirty = true;
                }
            }
        }

        // Detect any previously-live session that was pruned from disk since the last scan,
        // and retry any previously-failed vanished-session or unrecovered-shard loads.
        let mut vanished_on_disk: HashSet<(AgentFamily, String)> = HashSet::new();
        self.live_sigs
            .retain_live_and_collect_vanished(&live_keys, &mut vanished_on_disk);
        if !self.pending_vanished_recovery.is_empty() {
            self.pending_vanished_recovery
                .retain(|(fam, cid)| !live_keys.contains(&(*fam, cid.as_str())));
            vanished_on_disk.extend(self.pending_vanished_recovery.iter().cloned());
        }
        if !vanished_on_disk.is_empty() {
            // Recover vanished sessions from their target shard(s) into `archived_only` so zero history is lost.
            let _ = self.load(Some(&vanished_on_disk));
            self.cached_backfill_dirty = true;
        }
        if !self.unrecovered_shards.is_empty() {
            self.retry_unrecovered_shards_full(&live_keys);
        }

        if allow_persist && !self.read_only && !self.dirty_shards.is_empty() {
            let _ = self.persist_dirty_shards(live_sessions, sync_disk);
            if self.archived_only.is_empty() {
                self.archived_only.shrink_to_fit();
            }
            self.cached_backfill_dirty = true;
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
            backfilled.push(materialize_archived_session(
                arch,
                pricing,
                self.cost_mode,
                &mut tz_cache,
            ));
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
    /// - Persists ONLY dirty monthly shards via streaming raw-JSON pass-through merge
    ///   (`load_dirty_session` loads at most ONE dirty file at a time while copying all unchanged
    ///   sessions in the dirty shard verbatim, leaving cold historical months untouched).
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
            if allow_persist {
                let _ = self.migrate_legacy_monolith_if_needed();
            }
            self.load_initial_filtered_summary(&live_keys);
        } else if allow_persist && self.legacy_pending_migration {
            let _ = self.migrate_legacy_monolith_if_needed();
        }

        let mut any_live_changed = false;

        for (s, summary) in live_sessions {
            if s.is_archived {
                continue;
            }
            let family = s.source.agent_family();
            let target_shard = shard_for_session_with_summary(s, *summary);
            let new_sig = sig_from_session_with_summary(s, *summary);
            let prev_loc = self.on_disk_locs.get(family, &s.conversation_id);
            let moved_from_shard = match prev_loc {
                Some(DiskLoc::Shard(old)) if old != target_shard => Some(old),
                _ => None,
            };

            if let Some(prev_sig) = self.live_sigs.get_mut(family, &s.conversation_id) {
                if *prev_sig != new_sig || moved_from_shard.is_some() || prev_loc.is_none() {
                    *prev_sig = new_sig;
                    self.dirty_shards.insert(target_shard);
                    if let Some(old_shard) = moved_from_shard {
                        self.dirty_shards.insert(old_shard);
                    }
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
            let matches_disk_loc = matches!(
                prev_loc,
                Some(DiskLoc::Legacy) | Some(DiskLoc::Shard(_))
            ) && moved_from_shard.is_none();
            match prev_arch_sig {
                Some(prev_sig) if prev_sig == new_sig && matches_disk_loc => {
                    self.archived_summaries.remove(&key);
                    self.live_sigs.insert(key, new_sig);
                    self.cached_backfill_dirty = true;
                }
                Some(_) => {
                    self.dirty_shards.insert(target_shard);
                    if let Some(old_shard) = moved_from_shard {
                        self.dirty_shards.insert(old_shard);
                    }
                    any_live_changed = true;
                    self.archived_summaries.remove(&key);
                    self.dirty_live_keys.insert(key.clone());
                    self.live_sigs.insert(key, new_sig);
                    self.cached_backfill_dirty = true;
                }
                None => {
                    self.dirty_shards.insert(target_shard);
                    if let Some(old_shard) = moved_from_shard {
                        self.dirty_shards.insert(old_shard);
                    }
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
        if !self.pending_vanished_recovery.is_empty() {
            self.pending_vanished_recovery
                .retain(|(fam, cid)| !live_keys.contains(&(*fam, cid.as_str())));
            vanished_on_disk.extend(self.pending_vanished_recovery.iter().cloned());
        }
        if !vanished_on_disk.is_empty() {
            let _ = self.load_summaries_only(&vanished_on_disk);
            self.cached_backfill_dirty = true;
        }

        if allow_persist && !self.read_only && !self.dirty_shards.is_empty() {
            let _ = self.persist_dirty_shards_streaming_passthrough(
                live_sessions,
                sync_disk,
                load_dirty_session,
            );
            if self.archived_summaries.is_empty() {
                self.archived_summaries.shrink_to_fit();
            }
            self.cached_backfill_dirty = true;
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
                materialize_archived_summary(arch, pricing, self.cost_mode, &mut tz_cache),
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

    /// Streaming pass-through flush for `summary_only` mode: persists ONLY dirty monthly shards
    /// by loading at most ONE dirty session at a time while copying unchanged/archived sessions
    /// verbatim from the dirty shard's bytes (`+0.00 MB` residual RAM via `VirtualFree`).
    pub fn flush_summary<F>(
        &mut self,
        live_sessions: &[(&SessionInfo, Option<&SessionSummaryData>)],
        sync_disk: bool,
        load_dirty_session: F,
    ) -> bool
    where
        F: FnMut(AgentFamily, &str) -> Option<ArchivedSession>,
    {
        if !self.enabled || self.read_only || self.dirty_shards.is_empty() {
            return false;
        }
        let ok = self
            .persist_dirty_shards_streaming_passthrough(
                live_sessions,
                sync_disk,
                load_dirty_session,
            )
            .unwrap_or(false);
        if self.archived_summaries.is_empty() {
            self.archived_summaries.shrink_to_fit();
        }
        ok
    }

    /// Streams `schema_version: 1` compact JSON ONLY for monthly shards in `self.dirty_shards`:
    /// - Fail-closed on existing shard read/parse errors (never overwrites a locked or corrupt shard).
    /// - Two-phase cross-month move safety:
    ///   - Phase 1 writes destination/updated shards first. Only keys whose `load_dirty_session`
    ///     returned `Some` AND whose atomic shard write succeeded advance `on_disk_locs` and clear
    ///     from `dirty_live_keys` (failed keys stay dirty for retry; cross-month moves are queued
    ///     into `pending_prunes` ONLY after the destination shard write succeeds).
    ///   - Phase 2 prunes confirmed moved-out keys from their old month shards; if a shard would
    ///     otherwise write zero entries (`wrote_any == false`) or zero actual changes, it is NOT
    ///     overwritten or deleted.
    /// - Never opens or touches clean historical month shards.
    fn persist_dirty_shards_streaming_passthrough<F>(
        &mut self,
        live_sessions: &[(&SessionInfo, Option<&SessionSummaryData>)],
        sync_disk: bool,
        mut load_dirty_session: F,
    ) -> Result<bool, String>
    where
        F: FnMut(AgentFamily, &str) -> Option<ArchivedSession>,
    {
        const NOOP_SHARD_SENTINEL: &str = "__GAUGE_NOOP_SHARD__";

        if self.read_only {
            return Ok(false);
        }
        let Some(legacy_path) = self.path.clone() else {
            return Ok(false);
        };
        if self.legacy_pending_migration {
            let _ = self.migrate_legacy_monolith_if_needed()?;
        }
        let shard_dir = shard_dir_for_archive_path(&legacy_path);
        if is_symlink_path(&shard_dir) {
            return Err(format!("拒绝写入符号链接归档目录: {}", shard_dir.display()));
        }

        let mut live_by_shard: HashMap<ShardId, Vec<((AgentFamily, String), LiveArchiveSig)>> =
            HashMap::new();
        let mut live_key_to_shard: HashMap<(AgentFamily, String), ShardId> =
            HashMap::with_capacity(live_sessions.len());
        let mut pending_moves: HashMap<(AgentFamily, String), (ShardId, ShardId)> = HashMap::new();
        let mut phase1_shards: HashSet<ShardId> = HashSet::new();

        for (s, summary) in live_sessions {
            if s.is_archived {
                continue;
            }
            let key = (s.source.agent_family(), s.conversation_id.clone());
            let target_shard = shard_for_session_with_summary(s, *summary);
            let sig = sig_from_session_with_summary(s, *summary);
            if let Some(DiskLoc::Shard(old_shard)) = self.on_disk_locs.get(key.0, &key.1) {
                if old_shard != target_shard {
                    self.dirty_shards.insert(target_shard);
                    self.dirty_shards.insert(old_shard);
                    self.dirty_live_keys.insert(key.clone());
                    pending_moves.insert(key.clone(), (old_shard, target_shard));
                    phase1_shards.insert(target_shard);
                }
            }
            if self.dirty_live_keys.contains(&key)
                || self.on_disk_locs.get(key.0, &key.1).is_none()
            {
                self.dirty_shards.insert(target_shard);
                self.dirty_live_keys.insert(key.clone());
                phase1_shards.insert(target_shard);
            }
            live_key_to_shard.insert(key.clone(), target_shard);
            live_by_shard.entry(target_shard).or_default().push((key, sig));
        }

        // Also include any dirty shard that has pending_prunes from an earlier interrupted Phase 2.
        for &old_shard in self.pending_prunes.keys() {
            self.dirty_shards.insert(old_shard);
        }

        let mut ordered_phase1: Vec<ShardId> = phase1_shards
            .into_iter()
            .filter(|sid| self.dirty_shards.contains(sid))
            .collect();
        ordered_phase1.sort_unstable();

        let mut any_shard_written = false;
        let mut any_failure = false;

        // ---------- Phase 1: Write receiving/updated shards (never pruning old moves yet) ----------
        for shard_id in ordered_phase1 {
            let ts = self.next_shard_timestamp()?;
            let updated_at = ts.to_rfc3339();
            let shard_path = shard_id.path_in(&shard_dir);
            let (existing_bytes, existing_spans) =
                match read_existing_shard_spans_fail_closed(&shard_path) {
                    Ok(v) => v,
                    Err(_) => {
                        any_failure = true;
                        continue;
                    }
                };

            let live_in_shard = live_by_shard.get(&shard_id);
            let live_sig_map: HashMap<&(AgentFamily, String), LiveArchiveSig> = live_in_shard
                .map(|v| v.iter().map(|(k, sig)| (k, *sig)).collect())
                .unwrap_or_default();

            let mut all_keys: HashSet<(AgentFamily, String)> = HashSet::with_capacity(
                existing_spans.len() + live_in_shard.map_or(0, Vec::len),
            );
            for k in existing_spans.keys() {
                all_keys.insert(k.clone());
            }
            if let Some(live_entries) = live_in_shard {
                for (k, _) in live_entries {
                    all_keys.insert(k.clone());
                }
            }
            if all_keys.is_empty() {
                continue;
            }

            let mut sorted_keys: Vec<(AgentFamily, String)> = all_keys.into_iter().collect();
            sorted_keys.sort_unstable();

            let mut shard_persisted_live: Vec<(AgentFamily, String)> = Vec::new();
            let mut shard_failed_keys: Vec<(AgentFamily, String)> = Vec::new();
            let dirty_live_keys = &self.dirty_live_keys;

            let write_res = atomic_write_file_with(&shard_path, sync_disk, |bw| {
                bw.write_all(b"{\"schema_version\":1,\"sessions\":{")
                    .map_err(|e| format!("写入归档头失败: {e}"))?;

                let mut wrote_any = false;
                let mut wrote_any_fresh = false;
                let mut key_buf = String::new();
                for key in &sorted_keys {
                    let (family, cid) = (key.0, key.1.as_str());
                    let is_known_loser =
                        self.pending_prunes.get(&shard_id).is_some_and(|keys| keys.contains(key));
                    if is_known_loser && !live_sig_map.contains_key(key) {
                        continue;
                    }
                    let raw_span = existing_spans.get(key).copied();
                    let is_live_for_shard = live_sig_map.contains_key(key);
                    let need_fresh = is_live_for_shard
                        && (dirty_live_keys.contains(key) || raw_span.is_none());

                    let fresh_arch: Option<ArchivedSession> = if need_fresh {
                        match load_dirty_session(family, cid) {
                            Some(arch) => Some(arch),
                            None => {
                                shard_failed_keys.push(key.clone());
                                None
                            }
                        }
                    } else {
                        None
                    };

                    // W3-2: Never copy a known losing duplicate into a newly timestamped shard
                    // when reloading the live session failed (would promote stale history on restart).
                    if fresh_arch.is_none() && is_known_loser && raw_span.is_some() {
                        return Err("刷新失败，拒绝将过期副本提升为新时间戳分片".to_string());
                    }

                    if fresh_arch.is_none() && raw_span.is_none() {
                        continue;
                    }

                    if wrote_any {
                        bw.write_all(b",")
                            .map_err(|e| format!("写入归档分隔符失败: {e}"))?;
                    }
                    write_archive_json_key(bw, family, cid, &mut key_buf)?;
                    bw.write_all(b":")
                        .map_err(|e| format!("写入归档键值分隔符失败: {e}"))?;

                    if let Some(arch) = fresh_arch {
                        let wr = ArchiveWriteRef::Archived(&arch);
                        serde_json::to_writer(&mut *bw, &ArchiveSessionSerializer(&wr))
                            .map_err(|e| format!("序列化归档会话失败: {e}"))?;
                        shard_persisted_live.push(key.clone());
                        wrote_any_fresh = true;
                    } else if let Some((start, end)) = raw_span {
                        bw.write_all(&existing_bytes[start..end])
                            .map_err(|e| format!("直通写入归档会话失败: {e}"))?;
                    }
                    wrote_any = true;
                }

                // Refuse to write an empty shard or rewrite an unchanged shard when all dirty loads failed.
                if !wrote_any || !wrote_any_fresh {
                    return Err(NOOP_SHARD_SENTINEL.to_string());
                }

                bw.write_all(b"},\"updated_at\":")
                    .map_err(|e| format!("写入归档尾失败: {e}"))?;
                serde_json::to_writer(&mut *bw, &updated_at)
                    .map_err(|e| format!("序列化归档时间失败: {e}"))?;
                bw.write_all(b"}")
                    .map_err(|e| format!("写入归档结束符失败: {e}"))?;
                Ok(())
            });

            match write_res {
                Ok(()) => {
                    self.shard_updated_at.insert(shard_id, ts);
                    any_shard_written = true;
                    for key in shard_persisted_live {
                        self.dirty_live_keys.remove(&key);
                        self.archived_summaries.remove(&key);
                        self.on_disk_locs
                            .insert(key.clone(), DiskLoc::Shard(shard_id));
                        if let Some(&sig) = live_sig_map.get(&key) {
                            self.live_sigs.insert(key.clone(), sig);
                        }
                        // Only AFTER destination shard succeeded on disk, schedule pruning from old shard!
                        if let Some(&(old_shard, new_shard)) = pending_moves.get(&key) {
                            if new_shard == shard_id && old_shard != shard_id {
                                self.pending_prunes
                                    .entry(old_shard)
                                    .or_default()
                                    .insert(key);
                                self.dirty_shards.insert(old_shard);
                            }
                        }
                    }
                    if shard_failed_keys.is_empty() {
                        if !self.pending_prunes.contains_key(&shard_id) {
                            self.dirty_shards.remove(&shard_id);
                        }
                    } else {
                        any_failure = true;
                        for fk in shard_failed_keys {
                            self.dirty_live_keys.insert(fk);
                        }
                    }
                }
                Err(e) if e == NOOP_SHARD_SENTINEL => {
                    if !shard_failed_keys.is_empty() {
                        any_failure = true;
                        for fk in shard_failed_keys {
                            self.dirty_live_keys.insert(fk);
                        }
                    } else if !self.pending_prunes.contains_key(&shard_id) {
                        self.dirty_shards.remove(&shard_id);
                    }
                }
                Err(_) => {
                    any_failure = true;
                }
            }
        }

        // ---------- Phase 2: Prune confirmed cross-month moves from old shards ----------
        let mut prune_shards: Vec<ShardId> = self.pending_prunes.keys().copied().collect();
        prune_shards.sort_unstable();

        for old_shard in prune_shards {
            let Some(prune_keys) = self.pending_prunes.get(&old_shard).cloned() else {
                continue;
            };
            // Never prune a key if it is currently targeting `old_shard` again.
            let effective_prunes: HashSet<(AgentFamily, String)> = prune_keys
                .into_iter()
                .filter(|k| live_key_to_shard.get(k).copied() != Some(old_shard))
                .collect();
            if effective_prunes.is_empty() {
                self.pending_prunes.remove(&old_shard);
                if !self.has_dirty_live_for_shard(old_shard, &live_key_to_shard) {
                    self.dirty_shards.remove(&old_shard);
                }
                continue;
            }

            let shard_path = old_shard.path_in(&shard_dir);
            let (existing_bytes, existing_spans) =
                match read_existing_shard_spans_fail_closed(&shard_path) {
                    Ok(v) => v,
                    Err(_) => {
                        any_failure = true;
                        continue;
                    }
                };
            if existing_bytes.is_empty() {
                self.pending_prunes.remove(&old_shard);
                if !self.has_dirty_live_for_shard(old_shard, &live_key_to_shard) {
                    self.dirty_shards.remove(&old_shard);
                }
                continue;
            }

            let mut remaining_keys: Vec<(AgentFamily, String)> = existing_spans
                .keys()
                .filter(|k| !effective_prunes.contains(*k))
                .cloned()
                .collect();
            remaining_keys.sort_unstable();

            if remaining_keys.is_empty() {
                // Only remove the now-empty old shard if NO dirty live key failed in it.
                if !self.has_dirty_live_for_shard(old_shard, &live_key_to_shard) {
                    if std::fs::remove_file(&shard_path).is_ok() || !shard_path.exists() {
                        any_shard_written = true;
                        self.pending_prunes.remove(&old_shard);
                        self.dirty_shards.remove(&old_shard);
                    } else {
                        any_failure = true;
                    }
                } else {
                    any_failure = true;
                }
                continue;
            }

            let updated_at = self.shard_updated_at.get(&old_shard).copied().unwrap_or_else(Utc::now).to_rfc3339();
            let prune_write = atomic_write_file_with(&shard_path, sync_disk, |bw| {
                write_raw_passthrough_shard(bw, &remaining_keys, &updated_at, |key| {
                    existing_spans
                        .get(key)
                        .map(|&(s, e)| &existing_bytes[s..e])
                })
            });
            match prune_write {
                Ok(()) => {
                    any_shard_written = true;
                    self.pending_prunes.remove(&old_shard);
                    if !self.has_dirty_live_for_shard(old_shard, &live_key_to_shard) {
                        self.dirty_shards.remove(&old_shard);
                    }
                }
                Err(_) => {
                    any_failure = true;
                }
            }
        }

        // Remove any lingering dirty_shard that has neither dirty live keys nor pending prunes
        // nor pending cross-month moves (unless a failure occurred).
        if !any_failure {
            let live_target_ref = &live_key_to_shard;
            let dirty_live_ref = &self.dirty_live_keys;
            let pending_prunes_ref = &self.pending_prunes;
            self.dirty_shards.retain(|sid| {
                pending_prunes_ref.contains_key(sid)
                    || dirty_live_ref
                        .iter()
                        .any(|k| live_target_ref.get(k).copied() == Some(*sid))
            });
        }

        if any_failure {
            Err("部分分片持久化未完成，已保留脏标记待重试".to_string())
        } else {
            Ok(any_shard_written)
        }
    }

    fn has_dirty_live_for_shard(
        &self,
        shard: ShardId,
        live_key_to_shard: &HashMap<(AgentFamily, String), ShardId>,
    ) -> bool {
        self.dirty_live_keys
            .iter()
            .any(|k| live_key_to_shard.get(k).copied() == Some(shard))
    }

    /// Retries loading any shards previously marked in `unrecovered_shards` (e.g., after a
    /// transient lock/corruption clears) in full-turn mode.
    fn retry_unrecovered_shards_full(&mut self, live_keys: &HashSet<(AgentFamily, &str)>) {
        let Some(legacy_path) = &self.path else {
            return;
        };
        let shard_dir = shard_dir_for_archive_path(legacy_path);
        let to_retry: Vec<ShardId> = self.unrecovered_shards.iter().copied().collect();
        for sid in to_retry {
            let path = sid.path_in(&shard_dir);
            if !self.load_initial_shard(DiskLoc::Shard(sid), &path, live_keys, false, &mut LocalTzCache::new()) {
                continue;
            }
            self.unrecovered_shards.remove(&sid);
            self.cached_backfill_dirty = true;
        }
    }

    /// Immediately persists pending dirty monthly shards to disk (used on clean shutdown
    /// or when debounce interval elapses). Returns `true` if a write was performed.
    /// Safely ignores any `is_archived` backfill entries if caller passes the combined session list.
    pub fn flush<T: std::borrow::Borrow<SessionInfo>>(
        &mut self,
        live_sessions: &[T],
        sync_disk: bool,
    ) -> bool {
        if !self.enabled || self.read_only || self.dirty_shards.is_empty() {
            return false;
        }
        let ok = self
            .persist_dirty_shards(live_sessions, sync_disk)
            .unwrap_or(false);
        if self.archived_only.is_empty() {
            self.archived_only.shrink_to_fit();
        }
        ok
    }

    /// Streams `schema_version: 1` compact JSON ONLY for dirty monthly shards via `BufWriter`
    /// + atomic replace, leaving untouched historical months completely cold.
    ///
    /// Fail-closed protections:
    /// - Refuses to overwrite or delete any shard in `self.unrecovered_shards` (e.g. a shard whose
    ///   vanished sessions failed to recover from disk).
    /// - Writes receiving/updated shards BEFORE pruning source shards on cross-month moves, and
    ///   refuses to prune a source shard if any session moving out of it failed to persist into
    ///   its destination shard.
    fn persist_dirty_shards<T: std::borrow::Borrow<SessionInfo>>(
        &mut self,
        live_sessions: &[T],
        sync_disk: bool,
    ) -> Result<bool, String> {
        if self.read_only {
            return Ok(false);
        }
        let Some(legacy_path) = self.path.clone() else {
            return Ok(false);
        };
        if self.legacy_pending_migration {
            let _ = self.migrate_legacy_monolith_if_needed()?;
        }
        let shard_dir = shard_dir_for_archive_path(&legacy_path);
        if is_symlink_path(&shard_dir) {
            return Err(format!("拒绝写入符号链接归档目录: {}", shard_dir.display()));
        }

        // Partition live sessions + non-live archived_only entries by target ShardId (zero turn clones!).
        let mut live_by_key: HashMap<(AgentFamily, &str), (&SessionInfo, ShardId)> =
            HashMap::with_capacity(live_sessions.len());
        let mut by_shard: HashMap<ShardId, Vec<((AgentFamily, &str), ArchiveWriteRef<'_>)>> =
            HashMap::new();
        let mut receiving_shards: HashSet<ShardId> = HashSet::new();
        let mut outgoing_dests_by_old_shard: HashMap<ShardId, Vec<((AgentFamily, String), ShardId)>> = HashMap::new();

        for item in live_sessions {
            let s = item.borrow();
            if s.is_archived {
                continue;
            }
            let family = s.source.agent_family();
            let cid = s.conversation_id.as_str();
            let target_shard = shard_for_session(s);
            if let Some(DiskLoc::Shard(old_shard)) = self.on_disk_locs.get(family, cid) {
                if old_shard != target_shard {
                    self.dirty_shards.insert(target_shard);
                    self.dirty_shards.insert(old_shard);
                    receiving_shards.insert(target_shard);
                    outgoing_dests_by_old_shard
                        .entry(old_shard)
                        .or_default()
                        .push(((family, cid.to_owned()), target_shard));
                }
            }
            live_by_key.insert((family, cid), (s, target_shard));
        }

        for (&k, &(s, target_shard)) in &live_by_key {
            if self.dirty_shards.contains(&target_shard) {
                by_shard
                    .entry(target_shard)
                    .or_default()
                    .push((k, ArchiveWriteRef::Live(s)));
                receiving_shards.insert(target_shard);
            }
        }
        for (k, a) in &self.archived_only {
            let key_ref = (k.0, k.1.as_str());
            if live_by_key.contains_key(&key_ref) {
                continue;
            }
            // W3-5: Keep archived-only entries in their recorded on-disk shard (e.g. sessions whose
            // turns lack timestamps but were persisted under a month via `last_time` fallback).
            let target_shard = match self.on_disk_locs.get(k.0, &k.1) {
                Some(DiskLoc::Shard(sid)) => sid,
                _ => shard_for_archived(a),
            };
            if self.dirty_shards.contains(&target_shard) {
                by_shard
                    .entry(target_shard)
                    .or_default()
                    .push((key_ref, ArchiveWriteRef::Archived(a)));
            }
        }

        // Write destination shards (no outgoing cross-month moves) FIRST, then source shards
        // in reverse chronological order so forward chains (Oct -> Nov -> Dec) always persist
        // their destination before pruning their source.
        let mut ordered_shards: Vec<ShardId> = self.dirty_shards.iter().copied().collect();
        ordered_shards.sort_unstable_by_key(|sid| {
            (
                outgoing_dests_by_old_shard.contains_key(sid),
                !receiving_shards.contains(sid),
                std::cmp::Reverse(*sid),
            )
        });

        let mut succeeded_shards = HashSet::new();
        let mut any_failure = false;
        let mut sources_to_prune = Vec::new();
        for shard_id in ordered_shards {
            if self.unrecovered_shards.contains(&shard_id) {
                any_failure = true;
                continue;
            }
            let path = shard_id.path_in(&shard_dir);
            let outgoing = outgoing_dests_by_old_shard.get(&shard_id);
            let retain: HashSet<_> = outgoing.into_iter().flatten()
                .filter(|(_, dest)| !succeeded_shards.contains(dest))
                .map(|(key, _)| key.clone()).collect();
            if !retain.is_empty() && !receiving_shards.contains(&shard_id) {
                sources_to_prune.push(shard_id);
                continue;
            }
            let mut retained = HashMap::new();
            if !retain.is_empty() {
                let Ok((bytes, _)) = read_existing_shard_spans_fail_closed(&path) else {
                    any_failure = true;
                    continue;
                };
                let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                let seed = ArchiveRootSeed {
                    only_keys: Some(&retain), loc: DiskLoc::Shard(shard_id),
                    out: &mut retained, on_disk_locs: &mut ShardMap::default(),
                };
                if de::DeserializeSeed::deserialize(seed, &mut serde_json::Deserializer::from_slice(slice)).is_err()
                    || retain.iter().any(|key| !retained.contains_key(key))
                {
                    any_failure = true;
                    continue;
                }
            }
            let mut entries = by_shard.get(&shard_id).cloned().unwrap_or_default();
            entries.extend(retained.iter().map(|((family, cid), a)| ((*family, cid.as_str()), ArchiveWriteRef::Archived(a))));
            let Ok(ts) = self.next_shard_timestamp() else {
                any_failure = true;
                continue;
            };
            if write_full_shard(&path, sync_disk, &mut entries, ts).is_err() {
                any_failure = true;
                continue;
            }
            self.shard_updated_at.insert(shard_id, ts);
            succeeded_shards.insert(shard_id);
            if retain.is_empty() {
                self.dirty_shards.remove(&shard_id);
                self.pending_prunes.remove(&shard_id);
            } else {
                sources_to_prune.push(shard_id);
            }
        }
        for sid in sources_to_prune {
            if outgoing_dests_by_old_shard[&sid].iter().any(|(_, dest)| !succeeded_shards.contains(dest)) {
                any_failure = true;
                continue;
            }
            let mut entries = by_shard.remove(&sid).unwrap_or_default();
            let ts = self.shard_updated_at.get(&sid).copied().unwrap_or_else(Utc::now);
            if write_full_shard(&sid.path_in(&shard_dir), sync_disk, &mut entries, ts).is_err() {
                any_failure = true;
                continue;
            }
            self.pending_prunes.remove(&sid);
            self.dirty_shards.remove(&sid);
            succeeded_shards.insert(sid);
        }

        // Update on-disk metadata & evict live duplicates ONLY for shards that succeeded.
        for (&(family, cid), &(s, target_shard)) in &live_by_key {
            if succeeded_shards.contains(&target_shard) {
                let key = (family, cid.to_string());
                self.on_disk_locs
                    .insert(key.clone(), DiskLoc::Shard(target_shard));
                self.archived_only.remove(&key);
                self.live_sigs.insert(key, sig_from_session(s));
            }
        }

        if any_failure {
            Err("部分分片处于恢复保护或写入失败，已保留原分片待重试".to_string())
        } else {
            Ok(!succeeded_shards.is_empty())
        }
    }
}

/// Fail-closed reader for an existing monthly shard file:
/// - `NotFound` -> `Ok((Vec::new(), HashMap::new()))` (brand-new shard).
/// - Existing non-regular/symlink, read I/O error, empty file, or invalid/corrupt JSON -> `Err(...)`
///   so callers NEVER silently treat an unreadable/corrupt shard as empty and wipe its history.
fn read_existing_shard_spans_fail_closed(
    shard_path: &Path,
) -> Result<(Vec<u8>, HashMap<(AgentFamily, String), (usize, usize)>), String> {
    match std::fs::symlink_metadata(shard_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), HashMap::new())),
        Err(e) => Err(format!(
            "无法检查已有分片状态，拒绝覆盖 {}: {e}",
            shard_path.display()
        )),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "已有分片路径不是普通文件，拒绝覆盖: {}",
                    shard_path.display()
                ));
            }
            let bytes = std::fs::read(shard_path).map_err(|e| {
                format!(
                    "读取已有分片失败，拒绝覆盖 {}: {e}",
                    shard_path.display()
                )
            })?;
            if bytes.is_empty() {
                return Err(format!(
                    "已有分片为空文件，拒绝覆盖: {}",
                    shard_path.display()
                ));
            }
            let spans = scan_archive_session_value_spans(&bytes).ok_or_else(|| {
                format!("已有分片 JSON 损坏，拒绝覆盖: {}", shard_path.display())
            })?;
            Ok((bytes, spans))
        }
    }
}

fn write_archive_json_key<W: Write>(
    bw: &mut W,
    family: AgentFamily,
    cid: &str,
    key_buf: &mut String,
) -> Result<(), String> {
    if family == AgentFamily::Antigravity {
        serde_json::to_writer(bw, cid).map_err(|e| format!("序列化归档键失败: {e}"))
    } else {
        key_buf.clear();
        key_buf.push_str(family.as_str());
        key_buf.push(':');
        key_buf.push_str(cid);
        serde_json::to_writer(bw, key_buf).map_err(|e| format!("序列化归档键失败: {e}"))
    }
}

fn write_raw_passthrough_shard<'a, W, F>(
    bw: &mut W,
    sorted_keys: &[(AgentFamily, String)],
    updated_at: &str,
    mut resolve_bytes: F,
) -> Result<(), String>
where
    W: Write,
    F: FnMut(&(AgentFamily, String)) -> Option<&'a [u8]>,
{
    bw.write_all(b"{\"schema_version\":1,\"sessions\":{")
        .map_err(|e| format!("写入归档头失败: {e}"))?;
    let mut wrote_any = false;
    let mut key_buf = String::new();
    for key in sorted_keys {
        let Some(raw_val) = resolve_bytes(key) else {
            continue;
        };
        if wrote_any {
            bw.write_all(b",")
                .map_err(|e| format!("写入归档分隔符失败: {e}"))?;
        }
        write_archive_json_key(bw, key.0, &key.1, &mut key_buf)?;
        bw.write_all(b":")
            .map_err(|e| format!("写入归档键值分隔符失败: {e}"))?;
        bw.write_all(raw_val)
            .map_err(|e| format!("直通写入归档会话失败: {e}"))?;
        wrote_any = true;
    }
    bw.write_all(b"},\"updated_at\":")
        .map_err(|e| format!("写入归档尾失败: {e}"))?;
    serde_json::to_writer(&mut *bw, &updated_at)
        .map_err(|e| format!("序列化归档时间失败: {e}"))?;
    bw.write_all(b"}")
        .map_err(|e| format!("写入归档结束符失败: {e}"))?;
    Ok(())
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

#[derive(Clone, Copy)]
enum ArchiveWriteRef<'a> {
    Live(&'a SessionInfo),
    Archived(&'a ArchivedSession),
}

fn write_full_shard(path: &Path, sync: bool, entries: &mut [((AgentFamily, &str), ArchiveWriteRef<'_>)], ts: DateTime<Utc>) -> Result<(), String> {
    if entries.is_empty() {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        };
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let root = ArchiveRootSerializer { updated_at: &ts.to_rfc3339(), entries };
    atomic_write_file_with(path, sync, |w| serde_json::to_writer(w, &root).map_err(|e| e.to_string()))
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
        if let Some(ds) = t.gen_ds() {
            map.serialize_entry("gds", &ds)?;
        }
        if let Some(g) = t.gen_secs() {
            map.serialize_entry("gen", &g)?;
        }
        map.serialize_entry("in", &t.input_tokens())?;
        map.serialize_entry("m", t.model_str())?;
        if let Some(nc) = t.native_cost_usd() {
            let rounded = (nc * 1_000_000.0).round() / 1_000_000.0;
            map.serialize_entry("nc", &rounded)?;
        }
        map.serialize_entry("out", &t.output_tokens())?;
        if t.reasoning_tokens() > 0 {
            map.serialize_entry("rt", &t.reasoning_tokens())?;
        }
        map.serialize_entry("step", &t.step_index())?;
        if t.thinking_chars() > 0 {
            map.serialize_entry("th", &t.thinking_chars())?;
        }
        if t.is_stream_decode_tps() {
            map.serialize_entry("tsm", &true)?;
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
    loc: DiskLoc,
    archived_only: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
    live_sigs: &'a mut LiveSigMap,
    on_disk_locs: &'a mut ShardMap,
    mismatched: &'a mut HashSet<(AgentFamily, String)>,
}

impl<'de, 'a, 'k> de::DeserializeSeed<'de> for ArchiveInitialRootSeed<'a, 'k> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a, 'k> {
            live_keys: &'a HashSet<(AgentFamily, &'k str)>,
            loc: DiskLoc,
            archived_only: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
            live_sigs: &'a mut LiveSigMap,
            on_disk_locs: &'a mut ShardMap,
            mismatched: &'a mut HashSet<(AgentFamily, String)>,
        }
        impl<'de, 'a, 'k> Visitor<'de> for V<'a, 'k> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive root object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "sessions" {
                        map.next_value_seed(ArchiveInitialSessionsMapSeed {
                            live_keys: self.live_keys,
                            loc: self.loc,
                            archived_only: self.archived_only,
                            live_sigs: self.live_sigs,
                            on_disk_locs: self.on_disk_locs,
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
            loc: self.loc,
            archived_only: self.archived_only,
            live_sigs: self.live_sigs,
            on_disk_locs: self.on_disk_locs,
            mismatched: self.mismatched,
        })
    }
}

struct ArchiveInitialSessionsMapSeed<'a, 'k> {
    live_keys: &'a HashSet<(AgentFamily, &'k str)>,
    loc: DiskLoc,
    archived_only: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
    live_sigs: &'a mut LiveSigMap,
    on_disk_locs: &'a mut ShardMap,
    mismatched: &'a mut HashSet<(AgentFamily, String)>,
}

impl<'de, 'a, 'k> de::DeserializeSeed<'de> for ArchiveInitialSessionsMapSeed<'a, 'k> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a, 'k> {
            live_keys: &'a HashSet<(AgentFamily, &'k str)>,
            loc: DiskLoc,
            archived_only: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
            live_sigs: &'a mut LiveSigMap,
            on_disk_locs: &'a mut ShardMap,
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
                            self.on_disk_locs.insert(actual_key.clone(), self.loc);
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
                        self.on_disk_locs.insert(key.clone(), self.loc);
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
            loc: self.loc,
            archived_only: self.archived_only,
            live_sigs: self.live_sigs,
            on_disk_locs: self.on_disk_locs,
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
                let mut gen_ds = None;
                let mut native_cost = None;
                let mut stream_tps = false;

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
                        "gds" => {
                            let crate::sources::OptFlexU64(v) = map.next_value()?;
                            gen_ds = v.map(|n| n.min((u16::MAX - 1) as u64) as u16);
                        }
                        "nc" => {
                            let OptFlexF64(v) = map.next_value()?;
                            native_cost = v.map(|n| (n * 1_000_000.0).round() as u64);
                        }
                        "tsm" => {
                            let OptFlexBool(v) = map.next_value()?;
                            stream_tps = v.unwrap_or(false);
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

                let gen_ds = gen_ds.or_else(|| gen_secs.map(|s| s.saturating_mul(10).min((u16::MAX - 1) as u32) as u16));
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
                    gen_ds, native_cost, stream_tps,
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
    loc: DiskLoc,
    out: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
    on_disk_locs: &'a mut ShardMap,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveRootSeed<'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct RootVisitor<'a> {
            only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
            loc: DiskLoc,
            out: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
            on_disk_locs: &'a mut ShardMap,
        }
        impl<'de, 'a> Visitor<'de> for RootVisitor<'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive root object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "sessions" {
                        map.next_value_seed(ArchiveSessionsMapSeed {
                            only_keys: self.only_keys,
                            loc: self.loc,
                            out: self.out,
                            on_disk_locs: self.on_disk_locs,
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
            loc: self.loc,
            out: self.out,
            on_disk_locs: self.on_disk_locs,
        })
    }
}

struct ArchiveSessionsMapSeed<'a> {
    only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
    loc: DiskLoc,
    out: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
    on_disk_locs: &'a mut ShardMap,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSessionsMapSeed<'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct SessionsVisitor<'a> {
            only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
            loc: DiskLoc,
            out: &'a mut HashMap<(AgentFamily, String), ArchivedSession>,
            on_disk_locs: &'a mut ShardMap,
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
                        self.on_disk_locs.insert(key.clone(), self.loc);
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
            loc: self.loc,
            out: self.out,
            on_disk_locs: self.on_disk_locs,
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
                let mut gen_ds: Option<u16> = None;
                let mut is_stream_tps = false;
                let mut native_cost_usd: Option<f64> = None;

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
                        "gds" => {
                            if let crate::sources::OptFlexU64(Some(d)) = map.next_value()? {
                                gen_ds = Some(d.min((u16::MAX - 1) as u64) as u16);
                            }
                        }
                        "tsm" => {
                            if let OptFlexBool(Some(b)) = map.next_value()? {
                                is_stream_tps = b;
                            }
                        }
                        "nc" => {
                            if let OptFlexF64(Some(v)) = map.next_value()? {
                                native_cost_usd = Some(v);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let mut rec = TurnRecord::new(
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
                );
                if let Some(ds) = gen_ds {
                    rec.set_gen_ds(Some(ds));
                }
                if is_stream_tps {
                    rec.set_stream_decode_tps(true);
                }
                if native_cost_usd.is_some() {
                    rec.set_native_cost_usd(native_cost_usd);
                }
                Ok(Some(rec))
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
    cost_mode: CostCalcMode,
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
        let cost = price_turn_record_with_mode(pricing, cost_mode, eff_model, t, local_date);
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

/// Scans top-level `"sessions": { "<key>": <json_value>, ... }` in raw archive JSON bytes and
/// returns `(raw_key, val_start, val_end)` spans for every session value.
fn scan_archive_session_value_spans_vec(bytes: &[u8]) -> Option<Vec<(String, usize, usize)>> {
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
        return None;
    }
    serde_json::from_slice::<IgnoredAny>(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)).ok()?;

    let mut spans: Vec<(String, usize, usize)> = Vec::new();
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
                return None;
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

                        spans.push((raw_key, val_start, val_end));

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
            b'}' => { pos += 1; break; }
            _ => return None,
        }
    }
    skip_json_ws_bytes(bytes, &mut pos);
    (found_sessions && pos == bytes.len()).then_some(spans)
}

/// Scans top-level `"sessions": { "<key>": <json_value>, ... }` in raw archive JSON bytes and
/// returns the exact `(start, end)` byte span of each session's raw JSON value object keyed by
/// the payload's canonical `(AgentFamily, conversation_id)` identity (matching load/reconcile).
/// Enables zero-deserialization verbatim pass-through merging of unchanged historical sessions.
fn scan_archive_session_value_spans(
    bytes: &[u8],
) -> Option<HashMap<(AgentFamily, String), (usize, usize)>> {
    let raw = scan_archive_session_value_spans_vec(bytes)?;
    let mut spans = HashMap::with_capacity(raw.len());
    for (raw_key, val_start, val_end) in raw {
        // W3-4: Resolve payload's canonical `(AgentFamily, conversation_id)` identity so pruning
        // never mismatches when a raw JSON object key differs from the embedded `conversation_id`/`source`.
        let mut de = serde_json::Deserializer::from_slice(&bytes[val_start..val_end]);
        let canonical_key = de::DeserializeSeed::deserialize(
            ArchiveSessionMetaOnlySeed {
                raw_key: raw_key.as_str(),
            },
            &mut de,
        )
        .ok()
        .flatten()
        .map(|(k, _, _)| k)
        .unwrap_or_else(|| {
            let (fam, cid) = parse_archive_raw_key(&raw_key);
            (fam, cid.to_string())
        });
        spans.insert(canonical_key, (val_start, val_end));
    }
    Some(spans)
}

/// Zero-turn-allocation streaming visitor used during legacy monolith migration & verification:
/// extracts ONLY the canonical `(AgentFamily, conversation_id)`, target `ShardId` (max turn UTC
/// timestamp), and non-empty turn count while skipping all token/tool fields.
struct ArchiveSessionMetaOnlySeed<'a> {
    raw_key: &'a str,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSessionMetaOnlySeed<'a> {
    type Value = Option<((AgentFamily, String), ShardId, usize)>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            raw_key: &'a str,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = Option<((AgentFamily, String), ShardId, usize)>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived session object (meta-only)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut source_str: Option<String> = None;
                let mut conversation_id: Option<String> = None;
                let mut turns_meta: Option<(usize, Option<DateTime<Utc>>)> = None;

                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    match key.as_ref() {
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
                        "turns" => {
                            turns_meta = map.next_value_seed(ArchiveTurnsTsOnlySeed)?;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let Some((turns_count, max_ts)) = turns_meta else {
                    return Ok(None);
                };
                if turns_count == 0 {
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
                Ok(Some((
                    (source.agent_family(), cid),
                    ShardId::from_opt_utc(max_ts),
                    turns_count,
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
            raw_key: self.raw_key,
        })
    }
}

struct ArchiveTurnsTsOnlySeed;

impl<'de> de::DeserializeSeed<'de> for ArchiveTurnsTsOnlySeed {
    type Value = Option<(usize, Option<DateTime<Utc>>)>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<(usize, Option<DateTime<Utc>>)>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived turns array (ts-only)")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut count = 0usize;
                let mut max_ts: Option<DateTime<Utc>> = None;
                while let Some(opt_ts) = seq.next_element_seed(ArchiveTurnTsOnlySeed)? {
                    if let Some(ts_opt) = opt_ts {
                        count += 1;
                        if let Some(ts) = ts_opt {
                            max_ts = Some(match max_ts {
                                Some(prev) if prev >= ts => prev,
                                _ => ts,
                            });
                        }
                    }
                }
                Ok(Some((count, max_ts)))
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

struct ArchiveTurnTsOnlySeed;

impl<'de> de::DeserializeSeed<'de> for ArchiveTurnTsOnlySeed {
    type Value = Option<Option<DateTime<Utc>>>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<Option<DateTime<Utc>>>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archived turn object (ts-only)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut ts_utc: Option<DateTime<Utc>> = None;
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "ts" {
                        let FlexTimestamp(ts) = map.next_value()?;
                        ts_utc = ts;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(Some(ts_utc))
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

// ---------- Summary-Only Streaming Archive Deserializers (Zero Historical Turns in RAM) ----------

struct ArchiveInitialSummaryRootSeed<'a, 'k> {
    live_keys: &'a HashSet<(AgentFamily, &'k str)>,
    loc: DiskLoc,
    archived_summaries: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    live_sigs: &'a mut LiveSigMap,
    on_disk_locs: &'a mut ShardMap,
    mismatched: &'a mut HashSet<(AgentFamily, String)>,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a, 'k> de::DeserializeSeed<'de> for ArchiveInitialSummaryRootSeed<'a, 'k> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a, 'k> {
            live_keys: &'a HashSet<(AgentFamily, &'k str)>,
            loc: DiskLoc,
            archived_summaries: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
            live_sigs: &'a mut LiveSigMap,
            on_disk_locs: &'a mut ShardMap,
            mismatched: &'a mut HashSet<(AgentFamily, String)>,
            tz_cache: &'a mut LocalTzCache,
        }
        impl<'de, 'a, 'k> Visitor<'de> for V<'a, 'k> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive root object (summary)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "sessions" {
                        map.next_value_seed(ArchiveInitialSummarySessionsMapSeed {
                            live_keys: self.live_keys,
                            loc: self.loc,
                            archived_summaries: self.archived_summaries,
                            live_sigs: self.live_sigs,
                            on_disk_locs: self.on_disk_locs,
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
            loc: self.loc,
            archived_summaries: self.archived_summaries,
            live_sigs: self.live_sigs,
            on_disk_locs: self.on_disk_locs,
            mismatched: self.mismatched,
            tz_cache: self.tz_cache,
        })
    }
}

struct ArchiveInitialSummarySessionsMapSeed<'a, 'k> {
    live_keys: &'a HashSet<(AgentFamily, &'k str)>,
    loc: DiskLoc,
    archived_summaries: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    live_sigs: &'a mut LiveSigMap,
    on_disk_locs: &'a mut ShardMap,
    mismatched: &'a mut HashSet<(AgentFamily, String)>,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a, 'k> de::DeserializeSeed<'de> for ArchiveInitialSummarySessionsMapSeed<'a, 'k> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a, 'k> {
            live_keys: &'a HashSet<(AgentFamily, &'k str)>,
            loc: DiskLoc,
            archived_summaries: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
            live_sigs: &'a mut LiveSigMap,
            on_disk_locs: &'a mut ShardMap,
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
                            self.on_disk_locs.insert(actual_key.clone(), self.loc);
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
                        self.on_disk_locs.insert(key.clone(), self.loc);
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
            loc: self.loc,
            archived_summaries: self.archived_summaries,
            live_sigs: self.live_sigs,
            on_disk_locs: self.on_disk_locs,
            mismatched: self.mismatched,
            tz_cache: self.tz_cache,
        })
    }
}

struct ArchiveSummaryRootSeed<'a> {
    only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
    loc: DiskLoc,
    out: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    on_disk_locs: &'a mut ShardMap,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSummaryRootSeed<'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
            loc: DiskLoc,
            out: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
            on_disk_locs: &'a mut ShardMap,
            tz_cache: &'a mut LocalTzCache,
        }
        impl<'de, 'a> Visitor<'de> for V<'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("archive root object (summary filter)")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(KeyStr(key)) = map.next_key::<KeyStr<'de>>()? {
                    if key.as_ref() == "sessions" {
                        map.next_value_seed(ArchiveSummarySessionsMapSeed {
                            only_keys: self.only_keys,
                            loc: self.loc,
                            out: self.out,
                            on_disk_locs: self.on_disk_locs,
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
            loc: self.loc,
            out: self.out,
            on_disk_locs: self.on_disk_locs,
            tz_cache: self.tz_cache,
        })
    }
}

struct ArchiveSummarySessionsMapSeed<'a> {
    only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
    loc: DiskLoc,
    out: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
    on_disk_locs: &'a mut ShardMap,
    tz_cache: &'a mut LocalTzCache,
}

impl<'de, 'a> de::DeserializeSeed<'de> for ArchiveSummarySessionsMapSeed<'a> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a> {
            only_keys: Option<&'a HashSet<(AgentFamily, String)>>,
            loc: DiskLoc,
            out: &'a mut HashMap<(AgentFamily, String), ArchivedSessionSummary>,
            on_disk_locs: &'a mut ShardMap,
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
                        self.on_disk_locs.insert(key.clone(), self.loc);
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
            loc: self.loc,
            out: self.out,
            on_disk_locs: self.on_disk_locs,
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
                let mut gen_ds: Option<u16> = None;
                let mut is_stream_tps = false;
                let mut native_cost_usd: Option<f64> = None;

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
                        "gds" => {
                            if let crate::sources::OptFlexU64(Some(d)) = map.next_value()? {
                                gen_ds = Some(d.min((u16::MAX - 1) as u64) as u16);
                            }
                        }
                        "tsm" => {
                            if let OptFlexBool(Some(b)) = map.next_value()? {
                                is_stream_tps = b;
                            }
                        }
                        "nc" => {
                            if let OptFlexF64(Some(v)) = map.next_value()? {
                                native_cost_usd = Some(v);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let mut rec = TurnRecord::new(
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
                );
                if let Some(ds) = gen_ds {
                    rec.set_gen_ds(Some(ds));
                }
                if is_stream_tps {
                    rec.set_stream_decode_tps(true);
                }
                if native_cost_usd.is_some() {
                    rec.set_native_cost_usd(native_cost_usd);
                }
                Ok(Some((rec, tools_len)))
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
    cost_mode: CostCalcMode,
    tz_cache: &mut LocalTzCache,
) -> SessionInfo {
    let mut counts = TokenCounts::default();
    for b in arch.summary.buckets.iter() {
        counts.merge(&b.to_token_counts_with_mode(pricing, cost_mode));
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
        let shard_2026_11 = dir.join("archive").join("2026-11.json");
        assert!(shard_2026_11.is_file());
        assert!(!arch_path.exists());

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

        // Legacy archive.json must be safely migrated to archive/2026-11.json and backed up to archive.json.bak.
        let shard_2026_11 = dir.join("archive").join("2026-11.json");
        assert!(shard_2026_11.is_file());
        assert!(dir.join("archive.json.bak").is_file());
        assert!(!arch_path.exists());

        // Verify persisted shard JSON omits `rt`/`cw1h` when 0 (AGY) and keeps them when >0 (Claude).
        let raw = std::fs::read_to_string(&shard_2026_11).unwrap();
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

    #[test]
    fn test_archive_shard_id_parsing_and_ordering() {
        assert_eq!(ShardId::parse_filename("undated.json"), Some(ShardId::Undated));
        assert_eq!(
            ShardId::parse_filename("2026-12.json"),
            Some(ShardId::Month { year: 2026, month: 12 })
        );
        assert_eq!(ShardId::parse_filename("2026-00.json"), None);
        assert_eq!(ShardId::parse_filename("2026-13.json"), None);
        assert_eq!(ShardId::parse_filename("2026-12.json.tmp.123"), None);
        assert_eq!(ShardId::parse_filename("archive.json.bak"), None);
        assert!(ShardId::Undated < ShardId::Month { year: 2026, month: 10 });
        assert!(
            ShardId::Month { year: 2026, month: 11 } < ShardId::Month { year: 2026, month: 12 }
        );
    }

    #[test]
    fn test_archive_legacy_monolith_smooth_migration_and_backup_safety() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_legacy_migrate_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);

        // Seed a multi-month legacy monolithic archive.json (Oct, Nov, Dec + undated + multi-agent).
        let legacy = json!({
            "schema_version": 1,
            "sessions": {
                "oct-agy": {
                    "source": "cli",
                    "title": "Oct Session",
                    "workspace": "C:/oct",
                    "turns": [{"step": 1, "ts": "2026-10-15T08:00:00Z", "m": "gemini-4-neon-xhigh", "in": 100, "cr": 200, "out": 30, "tools": ["read_file"], "gen": 3}]
                },
                "claude-code:nov-cc": {
                    "conversation_id": "nov-cc",
                    "source": "claude-code",
                    "title": "Nov Claude",
                    "workspace": "C:/nov",
                    "turns": [{"step": 1, "ts": "2026-11-22T09:00:00Z", "m": "claude-opus-5-5", "in": 500, "cr": 1000, "cw": 200, "cw1h": 200, "out": 80, "rt": 40, "tools": ["edit_file"]}]
                },
                "dec-agy": {
                    "source": "cli",
                    "title": "Dec Session",
                    "workspace": "C:/dec",
                    "turns": [{"step": 1, "ts": "2026-12-03T10:00:00Z", "m": "gemini-4-neon-xhigh", "in": 700, "cr": 3000, "out": 150}]
                },
                "undated-agy": {
                    "source": "cli",
                    "title": "No Timestamp",
                    "workspace": "C:/undated",
                    "turns": [{"step": 1, "m": "gpt-5", "in": 50, "cr": 0, "out": 20}]
                }
            },
            "updated_at": "2026-12-03T11:00:00Z"
        });
        let legacy_text = legacy.to_string();
        std::fs::write(&arch_path, &legacy_text).unwrap();

        // 1) Read-only sync (`allow_persist = false`) must read ALL 4 sessions losslessly WITHOUT touching disk!
        {
            let mut ro = UsageArchive::new(Some(arch_path.clone()), true);
            let back = ro.sync_and_backfill(&[], &pricing, false);
            assert_eq!(back.len(), 4);
            assert!(!ro.is_dirty());
            assert!(arch_path.is_file());
            assert!(!dir.join("archive").exists());
            assert!(!dir.join("archive.json.bak").exists());
            assert!(!ro.flush::<SessionInfo>(&[], false));
        }

        // 2) First persistable sync (`allow_persist = true`) migrates atomically into monthly shards,
        //    verifies all keys, and moves legacy archive.json -> archive.json.bak!
        {
            let mut mig = UsageArchive::new(Some(arch_path.clone()), true);
            let back = mig.sync_and_backfill(&[], &pricing, true);
            assert_eq!(back.len(), 4);
            assert!(!mig.is_dirty());
        }
        assert!(!arch_path.exists(), "legacy archive.json should be renamed to .bak after verification");
        let bak_path = dir.join("archive.json.bak");
        assert!(bak_path.is_file(), "legacy backup archive.json.bak must be preserved");
        assert_eq!(std::fs::read_to_string(&bak_path).unwrap(), legacy_text);
        assert!(dir.join("archive").join("2026-10.json").is_file());
        assert!(dir.join("archive").join("2026-11.json").is_file());
        assert!(dir.join("archive").join("2026-12.json").is_file());
        assert!(dir.join("archive").join("undated.json").is_file());

        // 3) Fresh reload reads all 4 sessions losslessly across all shards (including tools, gen, rt, cw1h).
        {
            let mut verify = UsageArchive::new(Some(arch_path.clone()), true);
            let all = verify.sync_and_backfill(&[], &pricing, false);
            assert_eq!(all.len(), 4);
            let oct = all.iter().find(|s| s.conversation_id == "oct-agy").unwrap();
            assert_eq!(oct.turns[0].gen_secs(), Some(3));
            assert_eq!(oct.turn_tool_names(&oct.turns[0]).collect::<Vec<_>>(), vec!["read_file"]);
            let nov = all.iter().find(|s| s.conversation_id == "nov-cc").unwrap();
            assert_eq!(nov.source, SourceKind::ClaudeCode);
            assert_eq!(nov.turns[0].reasoning_tokens(), 40);
            assert_eq!(nov.turns[0].cache_write_1h_tokens(), 200);
            assert_eq!(nov.turn_tool_names(&nov.turns[0]).collect::<Vec<_>>(), vec!["edit_file"]);
            assert!(all.iter().any(|s| s.conversation_id == "dec-agy"));
            assert!(all.iter().any(|s| s.conversation_id == "undated-agy"));
        }

        // 4) Corrupt legacy archive.json must NEVER be deleted or renamed!
        let corrupt_dir = dir.join("corrupt_case");
        std::fs::create_dir_all(&corrupt_dir).unwrap();
        let corrupt_path = corrupt_dir.join("archive.json");
        std::fs::write(&corrupt_path, "{broken json").unwrap();
        {
            let mut bad = UsageArchive::new(Some(corrupt_path.clone()), true);
            let _ = bad.sync_and_backfill(&[], &pricing, true);
        }
        assert!(corrupt_path.is_file(), "corrupt legacy archive.json must be preserved untouched");
        assert!(!corrupt_dir.join("archive.json.bak").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_monthly_shards_dirty_only_and_zero_idle_writes() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_dirty_shard_only_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);

        let mk_sess = |cid: &str, ts_str: &str, out: u64| {
            let ts = DateTime::parse_from_rfc3339(ts_str)
                .unwrap()
                .with_timezone(&Utc);
            SessionInfo {
                conversation_id: cid.into(),
                title: format!("Title {cid}"),
                workspace: "C:/w".into(),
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
                    100,
                    200,
                    0,
                    0,
                    out,
                    0,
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
                primary_model: intern_str("gemini-4-neon-xhigh"),
                active_duration_secs: 10,
                compaction_count: 0,
                thinking_turns: 0,
            }
        };

        let s_oct = mk_sess("s-oct", "2026-10-10T01:00:00Z", 10);
        let s_nov = mk_sess("s-nov", "2026-11-10T01:00:00Z", 20);
        let s_dec_v1 = mk_sess("s-dec", "2026-12-05T01:00:00Z", 30);

        let mut arch = UsageArchive::new(Some(arch_path.clone()), true);
        let _ = arch.sync_and_backfill(&[s_oct.clone(), s_nov.clone(), s_dec_v1.clone()], &pricing, true);
        assert!(!arch.is_dirty());

        let p_oct = dir.join("archive").join("2026-10.json");
        let p_nov = dir.join("archive").join("2026-11.json");
        let p_dec = dir.join("archive").join("2026-12.json");
        assert!(p_oct.is_file() && p_nov.is_file() && p_dec.is_file());

        // Record exact raw bytes (including `updated_at` timestamp!) of Oct/Nov/Dec shards.
        let oct_bytes_1 = std::fs::read(&p_oct).unwrap();
        let nov_bytes_1 = std::fs::read(&p_nov).unwrap();
        let dec_bytes_1 = std::fs::read(&p_dec).unwrap();

        // Wait briefly so any rewrite would change `updated_at` and file mtime.
        std::thread::sleep(std::time::Duration::from_millis(20));

        // 1) Idle cycle with unchanged sessions: ZERO disk writes across ALL shards!
        let _ = arch.sync_and_backfill(&[s_oct.clone(), s_nov.clone(), s_dec_v1.clone()], &pricing, true);
        assert!(!arch.is_dirty());
        assert!(!arch.flush(&[s_oct.clone(), s_nov.clone(), s_dec_v1], false));
        assert_eq!(std::fs::read(&p_oct).unwrap(), oct_bytes_1);
        assert_eq!(std::fs::read(&p_nov).unwrap(), nov_bytes_1);
        assert_eq!(std::fs::read(&p_dec).unwrap(), dec_bytes_1);

        // 2) Update ONLY the December session -> ONLY 2026-12.json changes; Oct & Nov remain byte-identical!
        std::thread::sleep(std::time::Duration::from_millis(20));
        let s_dec_v2 = mk_sess("s-dec", "2026-12-05T02:00:00Z", 999);
        let _ = arch.sync_and_backfill(&[s_oct.clone(), s_nov.clone(), s_dec_v2.clone()], &pricing, true);
        assert!(!arch.is_dirty());
        assert_eq!(std::fs::read(&p_oct).unwrap(), oct_bytes_1, "cold Oct shard must NOT be rewritten");
        assert_eq!(std::fs::read(&p_nov).unwrap(), nov_bytes_1, "cold Nov shard must NOT be rewritten");
        assert_ne!(std::fs::read(&p_dec).unwrap(), dec_bytes_1, "dirty Dec shard must be updated");

        // 3) Same guarantee in summary_only pill mode: idle writes nothing, dirty Dec touches ONLY Dec!
        let mut tz = LocalTzCache::new();
        let sum_oct = SessionSummaryData::from_turns(&s_oct.turns, &mut tz);
        let sum_nov = SessionSummaryData::from_turns(&s_nov.turns, &mut tz);
        let sum_dec_v2 = SessionSummaryData::from_turns(&s_dec_v2.turns, &mut tz);

        let mut pill_arch = UsageArchive::new(Some(arch_path.clone()), true);
        pill_arch.set_summary_only(true);
        let pairs_idle = [
            (&s_oct, Some(&sum_oct)),
            (&s_nov, Some(&sum_nov)),
            (&s_dec_v2, Some(&sum_dec_v2)),
        ];
        let dec_bytes_2 = std::fs::read(&p_dec).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut load_calls = 0usize;
        let _ = pill_arch.sync_and_backfill_summary(
            &pairs_idle,
            &pricing,
            1,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |_, _| {
                load_calls += 1;
                None
            },
        );
        assert_eq!(load_calls, 0, "idle summary sync must not load or write any shard");
        assert!(!pill_arch.is_dirty());
        assert_eq!(std::fs::read(&p_oct).unwrap(), oct_bytes_1);
        assert_eq!(std::fs::read(&p_nov).unwrap(), nov_bytes_1);
        assert_eq!(std::fs::read(&p_dec).unwrap(), dec_bytes_2);

        // Now dirty ONLY Dec in summary mode
        std::thread::sleep(std::time::Duration::from_millis(20));
        let s_dec_v3 = mk_sess("s-dec", "2026-12-06T03:00:00Z", 1234);
        let sum_dec_v3 = SessionSummaryData::from_turns(&s_dec_v3.turns, &mut tz);
        let pairs_dirty = [
            (&s_oct, Some(&sum_oct)),
            (&s_nov, Some(&sum_nov)),
            (&s_dec_v3, Some(&sum_dec_v3)),
        ];
        let _ = pill_arch.sync_and_backfill_summary(
            &pairs_dirty,
            &pricing,
            2,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |fam, cid| {
                assert_eq!((fam, cid), (AgentFamily::Antigravity, "s-dec"));
                load_calls += 1;
                Some(archived_from_session(&s_dec_v3))
            },
        );
        assert_eq!(load_calls, 1);
        assert_eq!(std::fs::read(&p_oct).unwrap(), oct_bytes_1, "cold Oct shard untouched in summary mode");
        assert_eq!(std::fs::read(&p_nov).unwrap(), nov_bytes_1, "cold Nov shard untouched in summary mode");
        assert_ne!(std::fs::read(&p_dec).unwrap(), dec_bytes_2, "dirty Dec shard updated in summary mode");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_cross_month_session_continuation_moves_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_cross_month_move_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);

        let ts_nov = Utc.with_ymd_and_hms(2026, 11, 30, 23, 55, 0).unwrap();
        let ts_dec = Utc.with_ymd_and_hms(2026, 12, 1, 0, 5, 0).unwrap();

        let t_nov = TurnRecord::new(
            1,
            Some(ts_nov),
            intern_str_id("gemini-4-neon-xhigh"),
            false,
            100,
            200,
            0,
            0,
            50,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        );
        let t_dec = TurnRecord::new(
            2,
            Some(ts_dec),
            intern_str_id("gemini-4-neon-xhigh"),
            false,
            150,
            300,
            0,
            0,
            75,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        );

        let mk = |cid: &str, turns: Vec<TurnRecord>| SessionInfo {
            conversation_id: cid.into(),
            title: cid.into(),
            workspace: "C:/w".into(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: turns.into(),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: std::collections::BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("gemini-4-neon-xhigh"),
            active_duration_secs: 10,
            compaction_count: 0,
            thinking_turns: 0,
        };

        let nov_stay = mk("nov-stay", vec![t_nov]);
        let straddle_v1 = mk("straddle", vec![t_nov]);
        let mut arch = UsageArchive::new(Some(arch_path.clone()), true);
        let _ = arch.sync_and_backfill(&[nov_stay.clone(), straddle_v1], &pricing, true);

        let p_nov = dir.join("archive").join("2026-11.json");
        let p_dec = dir.join("archive").join("2026-12.json");
        assert!(p_nov.is_file());
        assert!(!p_dec.exists());

        // Continue `straddle` into December: moves cleanly from 2026-11.json -> 2026-12.json while keeping `nov-stay`!
        let straddle_v2 = mk("straddle", vec![t_nov, t_dec]);
        let _ = arch.sync_and_backfill(&[nov_stay.clone(), straddle_v2], &pricing, true);
        assert!(p_nov.is_file());
        assert!(p_dec.is_file());

        let nov_val: Value = serde_json::from_str(&std::fs::read_to_string(&p_nov).unwrap()).unwrap();
        let dec_val: Value = serde_json::from_str(&std::fs::read_to_string(&p_dec).unwrap()).unwrap();
        assert!(nov_val["sessions"].get("nov-stay").is_some());
        assert!(nov_val["sessions"].get("straddle").is_none(), "moved session must be pruned from old month shard");
        assert_eq!(dec_val["sessions"]["straddle"]["turns"].as_array().unwrap().len(), 2);

        // Subsequent December turn touches ONLY 2026-12.json; 2026-11.json stays cold!
        let nov_bytes_after_move = std::fs::read(&p_nov).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut t_dec2 = t_dec;
        t_dec2.set_step_index(3);
        t_dec2.set_output_tokens(88);
        let straddle_v3 = mk("straddle", vec![t_nov, t_dec, t_dec2]);
        let _ = arch.sync_and_backfill(&[nov_stay, straddle_v3], &pricing, true);
        assert_eq!(std::fs::read(&p_nov).unwrap(), nov_bytes_after_move);

        // Fresh reload sees both sessions cleanly with zero duplication.
        let mut check = UsageArchive::new(Some(arch_path), true);
        let all = check.sync_and_backfill(&[], &pricing, false);
        assert_eq!(all.len(), 2);
        let st = all.iter().find(|s| s.conversation_id == "straddle").unwrap();
        assert_eq!(st.turns.len(), 3);
        assert_eq!(st.turns[2].output_tokens(), 88);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_existing_shard_corrupt_or_empty_fails_closed_without_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_fail_closed_shard_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let shard_dir = dir.join("archive");
        std::fs::create_dir_all(&shard_dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);

        // 1) Migration fail-closed: existing 2026-11.json is corrupt -> must NOT overwrite shard or rename archive.json!
        let corrupt_payload = b"{corrupt-existing-shard";
        let shard_nov = shard_dir.join("2026-11.json");
        std::fs::write(&shard_nov, corrupt_payload).unwrap();
        let legacy = json!({
            "schema_version": 1,
            "sessions": {
                "s1": {
                    "source": "cli",
                    "title": "S1",
                    "workspace": "C:/w",
                    "turns": [{"step": 1, "ts": "2026-11-15T01:00:00Z", "m": "gemini-4-neon-xhigh", "in": 100, "cr": 0, "out": 50}]
                }
            }
        });
        std::fs::write(&arch_path, legacy.to_string()).unwrap();
        {
            let mut mig = UsageArchive::new(Some(arch_path.clone()), true);
            let _ = mig.sync_and_backfill(&[], &pricing, true);
        }
        assert_eq!(std::fs::read(&shard_nov).unwrap(), corrupt_payload, "corrupt existing shard must NOT be wiped");
        assert!(arch_path.is_file(), "legacy archive.json must remain intact when existing shard fails closed");
        assert!(!dir.join("archive.json.bak").exists());

        // 2) summary_only streaming passthrough fail-closed: corrupt & empty existing shards must NOT be overwritten!
        let _ = std::fs::remove_file(&arch_path);
        let shard_dec = shard_dir.join("2026-12.json");
        std::fs::write(&shard_dec, b"").unwrap(); // 0-byte empty shard
        let ts_dec = Utc.with_ymd_and_hms(2026, 12, 4, 1, 0, 0).unwrap();
        let t_dec = TurnRecord::new(
            1,
            Some(ts_dec),
            intern_str_id("gemini-4-neon-xhigh"),
            false,
            100,
            0,
            0,
            0,
            50,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        );
        let mut tz = LocalTzCache::new();
        let sum_dec = SessionSummaryData::from_turns(&[t_dec], &mut tz);
        let sess_dec = SessionInfo {
            conversation_id: "new-dec".into(),
            title: "New Dec".into(),
            workspace: "C:/w".into(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![t_dec].into(),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: std::collections::BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("gemini-4-neon-xhigh"),
            active_duration_secs: 5,
            compaction_count: 0,
            thinking_turns: 0,
        };
        let mut pill = UsageArchive::new(Some(arch_path.clone()), true);
        pill.set_summary_only(true);
        let pairs = [(&sess_dec, Some(&sum_dec))];
        let _ = pill.sync_and_backfill_summary(
            &pairs,
            &pricing,
            1,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |_, _| Some(archived_from_session(&sess_dec)),
        );
        assert!(pill.is_dirty(), "failed persist on empty/corrupt shard must keep dirty flag");
        assert!(std::fs::read(&shard_dec).unwrap().is_empty(), "0-byte existing shard must NOT be overwritten");

        for malformed in [b"{}".as_slice(), br#"{"sessions":[]}trailing"#, br#"{"sessions":[]}"#,
            br#"{"sessions":{}}trailing"#, br#"{"sessions":{"s":{"v":tru}}}"#] {
            std::fs::write(&shard_dec, malformed).unwrap();
            assert!(pill.persist_dirty_shards_streaming_passthrough(&pairs, false, |_, _| Some(archived_from_session(&sess_dec))).is_err());
            assert!(pill.is_dirty());
            assert_eq!(std::fs::read(&shard_dec).unwrap(), malformed);
        }
        std::fs::write(&shard_dec, corrupt_payload).unwrap();
        assert!(!pill.flush_summary(&pairs, false, |_, _| Some(archived_from_session(&sess_dec))));
        assert!(pill.is_dirty());
        assert_eq!(std::fs::read(&shard_dec).unwrap(), corrupt_payload, "corrupt shard must NOT be overwritten in summary_only mode");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_summary_cross_month_load_none_preserves_old_shard_and_retries() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_summary_move_fail_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);
        let mut tz = LocalTzCache::new();

        let ts_nov = Utc.with_ymd_and_hms(2026, 11, 30, 23, 50, 0).unwrap();
        let ts_dec = Utc.with_ymd_and_hms(2026, 12, 1, 0, 10, 0).unwrap();
        let t_nov = TurnRecord::new(
            1,
            Some(ts_nov),
            intern_str_id("gemini-4-neon-xhigh"),
            false,
            100,
            200,
            0,
            0,
            50,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        );
        let t_dec = TurnRecord::new(
            2,
            Some(ts_dec),
            intern_str_id("gemini-4-neon-xhigh"),
            false,
            150,
            300,
            0,
            0,
            75,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        );

        let mut mk = |cid: &str, turns: Vec<TurnRecord>| {
            let sum = SessionSummaryData::from_turns(&turns, &mut tz);
            let s = SessionInfo {
                conversation_id: cid.into(),
                title: cid.into(),
                workspace: "C:/w".into(),
                source: SourceKind::Cli,
                is_archived: false,
                is_subagent: false,
                parent_id: None,
                parent_title: String::new(),
                turns: turns.into(),
                tool_pool: Arc::from([]),
                counts: TokenCounts::default(),
                models: std::collections::BTreeSet::new(),
                first_time: None,
                last_time: None,
                last_file_mtime_utc: None,
                is_running_hint: false,
                primary_model: intern_str("gemini-4-neon-xhigh"),
                active_duration_secs: 10,
                compaction_count: 0,
                thinking_turns: 0,
            };
            (s, sum)
        };

        let (nov_stay, nov_stay_sum) = mk("nov-stay", vec![t_nov]);
        let (straddle_v1, straddle_v1_sum) = mk("straddle", vec![t_nov]);
        let (straddle_v2, straddle_v2_sum) = mk("straddle", vec![t_nov, t_dec]);

        let mut pill = UsageArchive::new(Some(arch_path.clone()), true);
        pill.set_summary_only(true);
        let init_pairs = [
            (&nov_stay, Some(&nov_stay_sum)),
            (&straddle_v1, Some(&straddle_v1_sum)),
        ];
        let _ = pill.sync_and_backfill_summary(
            &init_pairs,
            &pricing,
            1,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |_, cid| {
                if cid == "nov-stay" {
                    Some(archived_from_session(&nov_stay))
                } else {
                    Some(archived_from_session(&straddle_v1))
                }
            },
        );
        assert!(!pill.is_dirty());
        let p_nov = dir.join("archive").join("2026-11.json");
        let p_dec = dir.join("archive").join("2026-12.json");
        let nov_before = std::fs::read(&p_nov).unwrap();
        assert!(!p_dec.exists());

        // Cross-month move where `load_dirty_session` returns `None`:
        // MUST keep `straddle` intact in `2026-11.json`, MUST NOT create empty `2026-12.json`,
        // MUST keep dirty state & old `on_disk_locs` for retry!
        let move_pairs = [
            (&nov_stay, Some(&nov_stay_sum)),
            (&straddle_v2, Some(&straddle_v2_sum)),
        ];
        let _ = pill.sync_and_backfill_summary(
            &move_pairs,
            &pricing,
            2,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |_, _| None,
        );
        assert!(pill.is_dirty(), "failed cross-month load must remain dirty");
        assert!(!p_dec.exists(), "must not create empty destination shard when load returns None");
        assert_eq!(
            std::fs::read(&p_nov).unwrap(),
            nov_before,
            "old shard 2026-11.json must NOT be pruned when destination write did not occur"
        );
        assert_eq!(
            pill.on_disk_locs.get(AgentFamily::Antigravity, "straddle"),
            Some(DiskLoc::Shard(ShardId::Month { year: 2026, month: 11 })),
            "on_disk_locs must remain at old shard until destination write succeeds"
        );

        // Retry flush when `load_dirty_session` succeeds: writes 2026-12.json and THEN prunes 2026-11.json!
        let flushed = pill.flush_summary(&move_pairs, false, |_, cid| {
            assert_eq!(cid, "straddle");
            Some(archived_from_session(&straddle_v2))
        });
        assert!(flushed);
        assert!(!pill.is_dirty());
        assert!(p_dec.is_file());
        let nov_val: Value = serde_json::from_str(&std::fs::read_to_string(&p_nov).unwrap()).unwrap();
        let dec_val: Value = serde_json::from_str(&std::fs::read_to_string(&p_dec).unwrap()).unwrap();
        assert!(nov_val["sessions"].get("nov-stay").is_some());
        assert!(nov_val["sessions"].get("straddle").is_none());
        assert_eq!(dec_val["sessions"]["straddle"]["turns"].as_array().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_summary_same_month_load_none_does_not_false_persist_or_wipe() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_summary_same_month_fail_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);
        let mut tz = LocalTzCache::new();

        let ts_dec = Utc.with_ymd_and_hms(2026, 12, 5, 10, 0, 0).unwrap();
        let t1 = TurnRecord::new(
            1,
            Some(ts_dec),
            intern_str_id("gemini-4-neon-xhigh"),
            false,
            100,
            200,
            0,
            0,
            50,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        );
        let mut t2 = t1;
        t2.set_step_index(2);
        t2.set_output_tokens(120);

        let mut mk = |cid: &str, turns: Vec<TurnRecord>| {
            let sum = SessionSummaryData::from_turns(&turns, &mut tz);
            let s = SessionInfo {
                conversation_id: cid.into(),
                title: cid.into(),
                workspace: "C:/w".into(),
                source: SourceKind::Cli,
                is_archived: false,
                is_subagent: false,
                parent_id: None,
                parent_title: String::new(),
                turns: turns.into(),
                tool_pool: Arc::from([]),
                counts: TokenCounts::default(),
                models: std::collections::BTreeSet::new(),
                first_time: None,
                last_time: None,
                last_file_mtime_utc: None,
                is_running_hint: false,
                primary_model: intern_str("gemini-4-neon-xhigh"),
                active_duration_secs: 10,
                compaction_count: 0,
                thinking_turns: 0,
            };
            (s, sum)
        };

        let (s_v1, sum_v1) = mk("same-mo", vec![t1]);
        let (s_v2, sum_v2) = mk("same-mo", vec![t1, t2]);
        let p_dec = dir.join("archive").join("2026-12.json");

        let mut pill = UsageArchive::new(Some(arch_path.clone()), true);
        pill.set_summary_only(true);

        // Case A: brand-new session fails `load_dirty_session` -> no empty shard written, stays dirty, on_disk_locs stays None!
        let _ = pill.sync_and_backfill_summary(
            &[(&s_v1, Some(&sum_v1))],
            &pricing,
            1,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |_, _| None,
        );
        assert!(!p_dec.exists(), "must not create empty shard when brand-new load fails");
        assert!(pill.is_dirty());
        assert_eq!(pill.on_disk_locs.get(AgentFamily::Antigravity, "same-mo"), None);

        // Retry with same unchanged session when load succeeds -> persists cleanly!
        let _ = pill.sync_and_backfill_summary(
            &[(&s_v1, Some(&sum_v1))],
            &pricing,
            2,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |_, _| Some(archived_from_session(&s_v1)),
        );
        assert!(!pill.is_dirty());
        assert!(p_dec.is_file());
        let bytes_v1 = std::fs::read(&p_dec).unwrap();

        // Case B: update existing session in same month, load fails -> existing v1 shard untouched & stays dirty!
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = pill.sync_and_backfill_summary(
            &[(&s_v2, Some(&sum_v2))],
            &pricing,
            3,
            true,
            false,
            &SourceDiscoveryFilter::All,
            |_, _| None,
        );
        assert!(pill.is_dirty(), "failed update must remain dirty for retry");
        assert_eq!(std::fs::read(&p_dec).unwrap(), bytes_v1, "existing shard must remain untouched when all dirty loads fail");

        // Retry flush when load succeeds -> writes v2 cleanly!
        assert!(pill.flush_summary(&[(&s_v2, Some(&sum_v2))], false, |_, _| {
            Some(archived_from_session(&s_v2))
        }));
        assert!(!pill.is_dirty());
        let val: Value = serde_json::from_str(&std::fs::read_to_string(&p_dec).unwrap()).unwrap();
        assert_eq!(val["sessions"]["same-mo"]["turns"].as_array().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_full_mode_vanished_recovery_failure_blocks_shard_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "agy_gauge_full_vanish_fail_closed_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let arch_path = dir.join("archive.json");
        let pricing = PricingCatalog::new(None);

        let ts_dec = Utc.with_ymd_and_hms(2026, 12, 6, 1, 0, 0).unwrap();
        let mk = |cid: &str, out: u64| SessionInfo {
            conversation_id: cid.into(),
            title: cid.into(),
            workspace: "C:/w".into(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![TurnRecord::new(
                1,
                Some(ts_dec),
                intern_str_id("gemini-4-neon-xhigh"),
                false,
                100,
                200,
                0,
                0,
                out,
                0,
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
            primary_model: intern_str("gemini-4-neon-xhigh"),
            active_duration_secs: 10,
            compaction_count: 0,
            thinking_turns: 0,
        };

        let s_vanish = mk("s-vanish", 111);
        let s_keep_v1 = mk("s-keep", 222);
        let s_keep_v2 = mk("s-keep", 333);

        let mut arch = UsageArchive::new(Some(arch_path.clone()), true);
        let _ = arch.sync_and_backfill(&[s_vanish.clone(), s_keep_v1], &pricing, true);
        assert!(arch.archived_only.is_empty());
        assert!(!arch.is_dirty());

        let p_dec = dir.join("archive").join("2026-12.json");
        let good_bytes = std::fs::read(&p_dec).unwrap();

        // Simulate transient shard read/parse corruption right when `s-vanish` disappears and `s-keep` updates!
        let corrupt_bytes = b"{\"schema_version\":1,\"sessions\":{\"s-vanish\":{broken";
        std::fs::write(&p_dec, corrupt_bytes).unwrap();

        let back_failed = arch.sync_and_backfill(&[s_keep_v2.clone()], &pricing, true);
        assert!(back_failed.is_empty());
        assert!(arch.is_dirty(), "blocked shard must stay dirty for retry");
        assert!(
            arch.unrecovered_shards
                .contains(&ShardId::Month { year: 2026, month: 12 }),
            "shard with failed vanished recovery must be guarded in unrecovered_shards"
        );
        assert_eq!(
            std::fs::read(&p_dec).unwrap(),
            corrupt_bytes,
            "full-turn persist MUST refuse to overwrite unrecovered shard (fail-closed)"
        );

        // Once the shard becomes readable again, next sync recovers `s-vanish` and safely persists BOTH!
        std::fs::write(&p_dec, &good_bytes).unwrap();
        let back_recovered = arch.sync_and_backfill(&[s_keep_v2], &pricing, true);
        assert_eq!(back_recovered.len(), 1);
        assert_eq!(back_recovered[0].conversation_id, "s-vanish");
        assert_eq!(back_recovered[0].turns[0].output_tokens(), 111);
        assert!(!arch.is_dirty());
        assert!(arch.unrecovered_shards.is_empty());
        assert!(arch.pending_vanished_recovery.is_empty());

        let final_val: Value = serde_json::from_str(&std::fs::read_to_string(&p_dec).unwrap()).unwrap();
        assert_eq!(final_val["sessions"]["s-vanish"]["turns"][0]["out"], 111);
        assert_eq!(final_val["sessions"]["s-keep"]["turns"][0]["out"], 333);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_read_only_mode_backfills_without_writing_or_migrating() {
        let dir = std::env::temp_dir().join(format!(
            "gauge_archive_ro_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_path = dir.join("archive.json");
        let shard_dir = dir.join("archive");

        // Write a legacy monolithic archive.json containing one historical session.
        let legacy_json = r#"{"schema_version":1,"sessions":{"old-sess":{"title":"Historical","workspace":"C:\\work","source":"cli","turns":[{"step":1,"ts":"2026-10-05T10:00:00Z","model":"gemini-4-neon","in":1000,"cr":9000,"cw":0,"out":500}]}}}"#;
        std::fs::write(&legacy_path, legacy_json).unwrap();
        let orig_bytes = std::fs::read(&legacy_path).unwrap();

        let pricing = PricingCatalog::new(None);
        let mut live_turns = Vec::new();
        let ts = DateTime::parse_from_rfc3339("2026-12-06T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut live = SessionInfo {
            conversation_id: "live-sess".to_string(),
            title: "Live".to_string(),
            workspace: String::new(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: Arc::from([]),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: std::collections::BTreeSet::new(),
            first_time: Some(ts.with_timezone(&Local)),
            last_time: Some(ts.with_timezone(&Local)),
            last_file_mtime_utc: Some(ts),
            is_running_hint: false,
            primary_model: intern_str("gemini-4-neon"),
            active_duration_secs: 15,
            compaction_count: 0,
            thinking_turns: 0,
        };
        live_turns.push(TurnRecord::new(
            1,
            Some(ts),
            intern_str_id("gemini-4-neon"),
            false,
            500,
            2000,
            0,
            0,
            200,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        ));
        live.turns = Arc::from(live_turns);

        let mut arch = UsageArchive::new(Some(legacy_path.clone()), true);
        arch.set_read_only(true);
        let backfilled = arch.sync_and_backfill(&[live.clone()], &pricing, true);
        assert_eq!(backfilled.len(), 1);
        assert_eq!(backfilled[0].conversation_id, "old-sess");
        assert!(!arch.flush(&[live], true));

        // Legacy archive.json must remain byte-for-byte untouched and no shard dir or .bak created.
        assert_eq!(std::fs::read(&legacy_path).unwrap(), orig_bytes);
        assert!(!shard_dir.exists(), "read-only mode must not create archive/ shard directory");
        assert!(!dir.join("archive.json.bak").exists(), "read-only mode must not migrate/backup legacy archive");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_archive_hardening_g03_g09_g10_g11() {
        let dir = std::env::temp_dir().join(format!(
            "gauge_archive_hardening_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pricing = PricingCatalog::new(None);

        let mk_sess = |cid: &str, ts_str: &str, out: u64, gen_ds: Option<u16>, nc: Option<f64>, stream_tps: bool| {
            let ts = DateTime::parse_from_rfc3339(ts_str).unwrap().with_timezone(&Utc);
            let mut tr = TurnRecord::new(
                1, Some(ts), intern_str_id("claude-opus-4-6"), false,
                1000, 2000, 0, 0, out, 0, 0, 0, 0, None, CostBreakdown::default(),
            );
            tr.set_gen_ds(gen_ds);
            tr.set_native_cost_usd(nc);
            tr.set_stream_decode_tps(stream_tps);
            SessionInfo {
                conversation_id: cid.to_string(),
                title: cid.to_string(),
                workspace: String::new(),
                source: SourceKind::ClaudeCode,
                is_archived: false,
                is_subagent: false,
                parent_id: None,
                parent_title: String::new(),
                turns: Arc::from([tr]),
                tool_pool: Arc::from([]),
                counts: TokenCounts::default(),
                models: std::collections::BTreeSet::new(),
                first_time: Some(ts.with_timezone(&Local)),
                last_time: Some(ts.with_timezone(&Local)),
                last_file_mtime_utc: Some(ts),
                is_running_hint: false,
                primary_model: intern_str("claude-opus-4-6"),
                active_duration_secs: 10,
                compaction_count: 0,
                thinking_turns: 0,
            }
        };

        // --- G-03: targeted Feb recovery must NOT clear corrupt Jan protection ---
        {
            let sub = dir.join("g03");
            let arch_path = sub.join("archive.json");
            let shard_dir = sub.join("archive");
            let jan = ShardId::Month { year: 2026, month: 1 };
            let feb = ShardId::Month { year: 2026, month: 2 };
            let s_feb = mk_sess("feb-s", "2026-02-10T10:00:00Z", 500, None, None, false);
            let mut seed_arch = UsageArchive::new(Some(arch_path.clone()), true);
            let _ = seed_arch.sync_and_backfill(&[s_feb.clone()], &pricing, true);
            assert!(feb.path_in(&shard_dir).is_file());

            let corrupt_jan = b"{not-valid-jan-json";
            std::fs::write(jan.path_in(&shard_dir), corrupt_jan).unwrap();

            let s_jan_live = mk_sess("jan-live", "2026-01-15T10:00:00Z", 300, None, None, false);
            let mut arch = UsageArchive::new(Some(arch_path), true);
            // Initial load with persistence deferred sees corrupt Jan + live Feb.
            let _ = arch.sync_and_backfill(&[s_jan_live.clone(), s_feb], &pricing, false);
            assert!(arch.unrecovered_shards.contains(&jan));

            // Now Feb disappears and recovers cleanly via targeted load; Jan must STILL stay blocked!
            let back = arch.sync_and_backfill(&[s_jan_live], &pricing, true);
            assert_eq!(back.len(), 1);
            assert_eq!(back[0].conversation_id, "feb-s");
            assert!(arch.unrecovered_shards.contains(&jan));
            assert_eq!(std::fs::read(jan.path_in(&shard_dir)).unwrap(), corrupt_jan);
        }

        // --- G-10: opposite-direction swap (A: Jan->Feb, B: Feb->Jan) converges in one flush ---
        {
            let sub = dir.join("g10");
            let arch_path = sub.join("archive.json");
            let shard_dir = sub.join("archive");
            let jan = ShardId::Month { year: 2026, month: 1 };
            let feb = ShardId::Month { year: 2026, month: 2 };
            let a_jan = mk_sess("sess-a", "2026-01-10T10:00:00Z", 100, None, None, false);
            let b_feb = mk_sess("sess-b", "2026-02-10T10:00:00Z", 200, None, None, false);
            let mut arch = UsageArchive::new(Some(arch_path.clone()), true);
            let _ = arch.sync_and_backfill(&[a_jan, b_feb], &pricing, true);
            assert!(!arch.is_dirty());

            // Swap months in a single sync+flush!
            let a_feb = mk_sess("sess-a", "2026-02-20T10:00:00Z", 150, None, None, false);
            let b_jan = mk_sess("sess-b", "2026-01-20T10:00:00Z", 250, None, None, false);
            let _ = arch.sync_and_backfill(&[a_feb, b_jan], &pricing, true);
            assert!(!arch.is_dirty(), "opposite-direction swap must converge without deadlock");

            let jan_val: Value = serde_json::from_str(&std::fs::read_to_string(jan.path_in(&shard_dir)).unwrap()).unwrap();
            let feb_val: Value = serde_json::from_str(&std::fs::read_to_string(feb.path_in(&shard_dir)).unwrap()).unwrap();
            assert!(jan_val["sessions"].as_object().unwrap().contains_key("claude-code:sess-b"));
            assert!(!jan_val["sessions"].as_object().unwrap().contains_key("claude-code:sess-a"));
            assert!(feb_val["sessions"].as_object().unwrap().contains_key("claude-code:sess-a"));
            assert!(!feb_val["sessions"].as_object().unwrap().contains_key("claude-code:sess-b"));
        }

        // --- G-09: restart between move phases reconciles forward & backward duplicates ---
        for summary_mode in [false, true] {
            for backward in [false, true] {
                let tag = format!("g09_{}_{}", summary_mode, backward);
                let sub = dir.join(tag);
                let arch_path = sub.join("archive.json");
                let shard_dir = sub.join("archive");
                std::fs::create_dir_all(&shard_dir).unwrap();
                let jan = ShardId::Month { year: 2026, month: 1 };
                let feb = ShardId::Month { year: 2026, month: 2 };

                let (jan_out, jan_ts, feb_out, feb_ts, expected_out, stale_shard) = if backward {
                    // Backward move Feb -> Jan: Jan written AFTER Feb (newer updated_at).
                    (999u64, "2026-03-01T00:00:10Z", 111u64, "2026-03-01T00:00:01Z", 999u64, feb)
                } else {
                    // Forward move Jan -> Feb: Feb written AFTER Jan (newer updated_at).
                    (111u64, "2026-03-01T00:00:01Z", 999u64, "2026-03-01T00:00:10Z", 999u64, jan)
                };
                std::fs::write(
                    jan.path_in(&shard_dir),
                    format!(
                        r#"{{"schema_version":1,"sessions":{{"claude-code:dup":{{"conversation_id":"dup","source":"claude-code","title":"dup","workspace":"","turns":[{{"step":1,"ts":"2026-01-10T10:00:00Z","m":"claude-opus-4-6","in":100,"cr":0,"out":{jan_out}}}]}}}},"updated_at":"{jan_ts}"}}"#
                    ),
                ).unwrap();
                std::fs::write(
                    feb.path_in(&shard_dir),
                    format!(
                        r#"{{"schema_version":1,"sessions":{{"claude-code:dup":{{"conversation_id":"dup","source":"claude-code","title":"dup","workspace":"","turns":[{{"step":1,"ts":"2026-02-10T10:00:00Z","m":"claude-opus-4-6","in":100,"cr":0,"out":{feb_out}}}]}}}},"updated_at":"{feb_ts}"}}"#
                    ),
                ).unwrap();

                let mut arch = UsageArchive::new(Some(arch_path), true);
                if summary_mode {
                    arch.set_summary_only(true);
                    let back = arch.sync_and_backfill_summary(
                        &[], &pricing, u64::MAX, true, false, &SourceDiscoveryFilter::All, |_, _| None,
                    );
                    assert_eq!(back.len(), 1);
                    assert_eq!(back[0].0.turns[0].output_tokens(), expected_out);
                } else {
                    let back = arch.sync_and_backfill(&[], &pricing, true);
                    assert_eq!(back.len(), 1);
                    assert_eq!(back[0].turns[0].output_tokens(), expected_out);
                }
                assert!(
                    !stale_shard.path_in(&shard_dir).exists(),
                    "stale duplicate shard must be pruned on flush"
                );
            }
        }

        // --- G-11: isolated late native_cost, sub-second gen_ds, and stream_decode_tps updates persist ---
        {
            let sub = dir.join("g11");
            let arch_path = sub.join("archive.json");
            let mut arch = UsageArchive::new(Some(arch_path), true);

            let v0 = mk_sess("late-upd", "2026-04-05T10:00:00Z", 500, Some(51), None, false);
            let _ = arch.sync_and_backfill(&[v0], &pricing, true);
            assert!(!arch.is_dirty());

            // 1) Isolated native_cost_usd update
            let v1 = mk_sess("late-upd", "2026-04-05T10:00:00Z", 500, Some(51), Some(0.25), false);
            let _ = arch.sync_and_backfill(&[v1], &pricing, true);
            // 2) Isolated sub-second gen_ds update (5.1s -> 5.2s, same whole gen_secs=5)
            let v2 = mk_sess("late-upd", "2026-04-05T10:00:00Z", 500, Some(52), Some(0.25), false);
            let _ = arch.sync_and_backfill(&[v2], &pricing, true);
            // 3) Isolated stream_decode_tps flag update
            let v3 = mk_sess("late-upd", "2026-04-05T10:00:00Z", 500, Some(52), Some(0.25), true);
            let _ = arch.sync_and_backfill(&[v3], &pricing, true);

            // Discard live source and verify backfilled turn matches all three updates!
            let back = arch.sync_and_backfill(&[], &pricing, true);
            assert_eq!(back.len(), 1);
            let t = &back[0].turns[0];
            assert_eq!(t.gen_ds(), Some(52));
            assert!((t.native_cost_usd().unwrap() - 0.25).abs() < 1e-5);
            assert!(t.is_stream_decode_tps());
        }

        // --- W3-1: legacy migration skips key already present in a newer monthly shard ---
        {
            let sub = dir.join("w3_1");
            let legacy_path = sub.join("archive.json");
            let shard_dir = sub.join("archive");
            std::fs::create_dir_all(&shard_dir).unwrap();
            let jan = ShardId::Month { year: 2026, month: 1 };
            let feb = ShardId::Month { year: 2026, month: 2 };
            // Existing Feb shard has 2-turn newer version; legacy archive.json has older 1-turn Jan copy.
            std::fs::write(
                feb.path_in(&shard_dir),
                r#"{"schema_version":1,"sessions":{"s1":{"source":"cli","title":"s1","workspace":"","turns":[{"step":1,"ts":"2026-01-10T10:00:00Z","m":"gemini-4-neon","in":100,"cr":0,"out":100},{"step":2,"ts":"2026-02-10T10:00:00Z","m":"gemini-4-neon","in":100,"cr":0,"out":200}]}},"updated_at":"2026-02-10T10:00:00Z"}"#,
            ).unwrap();
            std::fs::write(
                &legacy_path,
                r#"{"schema_version":1,"sessions":{"s1":{"source":"cli","title":"s1","workspace":"","turns":[{"step":1,"ts":"2026-01-10T10:00:00Z","m":"gemini-4-neon","in":100,"cr":0,"out":100}]}}}"#,
            ).unwrap();
            let mut arch = UsageArchive::new(Some(legacy_path), true);
            let back = arch.sync_and_backfill(&[], &pricing, true);
            assert_eq!(back.len(), 1);
            assert_eq!(back[0].turns.len(), 2, "newer Feb copy must survive legacy migration");
            assert!(!jan.path_in(&shard_dir).exists(), "stale Jan copy must not be imported");
        }

        // --- W3-3: recovering two vanished sessions respects per-loc winning shard ---
        {
            let sub = dir.join("w3_3");
            let arch_path = sub.join("archive.json");
            let shard_dir = sub.join("archive");
            std::fs::create_dir_all(&shard_dir).unwrap();
            let jan = ShardId::Month { year: 2026, month: 1 };
            let feb = ShardId::Month { year: 2026, month: 2 };
            std::fs::write(
                jan.path_in(&shard_dir),
                r#"{"schema_version":1,"sessions":{"claude-code:a":{"conversation_id":"a","source":"claude-code","title":"a","workspace":"","turns":[{"step":1,"ts":"2026-01-10T10:00:00Z","m":"claude-opus-4-6","in":100,"cr":0,"out":999}]}},"updated_at":"2026-03-01T00:00:10Z"}"#,
            ).unwrap();
            std::fs::write(
                feb.path_in(&shard_dir),
                r#"{"schema_version":1,"sessions":{"claude-code:a":{"conversation_id":"a","source":"claude-code","title":"a","workspace":"","turns":[{"step":1,"ts":"2026-02-10T10:00:00Z","m":"claude-opus-4-6","in":100,"cr":0,"out":111}]},"claude-code:b":{"conversation_id":"b","source":"claude-code","title":"b","workspace":"","turns":[{"step":1,"ts":"2026-02-10T10:00:00Z","m":"claude-opus-4-6","in":100,"cr":0,"out":222}]}},"updated_at":"2026-03-01T00:00:01Z"}"#,
            ).unwrap();
            let s_a = mk_sess("a", "2026-01-10T10:00:00Z", 999, None, None, false);
            let s_b = mk_sess("b", "2026-02-10T10:00:00Z", 222, None, None, false);
            let mut arch = UsageArchive::new(Some(arch_path), true);
            let _ = arch.sync_and_backfill(&[s_a, s_b], &pricing, false);
            // Both vanish before duplicate cleanup runs: recovering {a, b} must keep Jan's 999 for `a`!
            let back = arch.sync_and_backfill(&[], &pricing, false);
            let rec_a = back.iter().find(|s| s.conversation_id == "a").expect("recovered a");
            assert_eq!(rec_a.turns[0].output_tokens(), 999);
            assert!(back.iter().any(|s| s.conversation_id == "b"));
        }

        // --- W3-4: span index uses canonical payload identity (not raw key alias) ---
        {
            let shard_bytes = br#"{"schema_version":1,"sessions":{"legacy-a":{"conversation_id":"a","source":"claude-code","title":"a","workspace":"","turns":[{"step":1,"ts":"2026-01-10T10:00:00Z","m":"claude-opus-4-6","in":10,"cr":0,"out":10}]},"a":{"conversation_id":"b","source":"claude-code","title":"b","workspace":"","turns":[{"step":1,"ts":"2026-01-10T10:00:00Z","m":"claude-opus-4-6","in":10,"cr":0,"out":20}]}},"updated_at":"2026-03-01T00:00:01Z"}"#;
            let spans = scan_archive_session_value_spans(shard_bytes).expect("valid shard");
            let span_a = spans.get(&(AgentFamily::ClaudeCode, "a".to_string())).expect("canonical a");
            let span_b = spans.get(&(AgentFamily::ClaudeCode, "b".to_string())).expect("canonical b");
            assert!(std::str::from_utf8(&shard_bytes[span_a.0..span_a.1]).unwrap().contains("\"out\":10"));
            assert!(std::str::from_utf8(&shard_bytes[span_b.0..span_b.1]).unwrap().contains("\"out\":20"));
        }

        // --- W3-5: full-mode rewrite keeps archived session with timestamp-less turns in its disk shard ---
        {
            let sub = dir.join("w3_5");
            let arch_path = sub.join("archive.json");
            let shard_dir = sub.join("archive");
            std::fs::create_dir_all(&shard_dir).unwrap();
            let feb = ShardId::Month { year: 2026, month: 2 };
            std::fs::write(
                feb.path_in(&shard_dir),
                r#"{"schema_version":1,"sessions":{"claude-code:noturn-ts":{"conversation_id":"noturn-ts","source":"claude-code","title":"no-ts","workspace":"","turns":[{"step":1,"m":"claude-opus-4-6","in":100,"cr":0,"out":777}]}},"updated_at":"2026-02-20T00:00:00Z"}"#,
            ).unwrap();
            let s_other = mk_sess("feb-live", "2026-02-21T00:00:00Z", 50, None, None, false);
            let mut arch = UsageArchive::new(Some(arch_path), true);
            let back = arch.sync_and_backfill(&[s_other], &pricing, true);
            assert_eq!(back.len(), 1);
            assert_eq!(back[0].conversation_id, "noturn-ts");
            let feb_val: Value = serde_json::from_str(&std::fs::read_to_string(feb.path_in(&shard_dir)).unwrap()).unwrap();
            assert!(
                feb_val["sessions"].as_object().unwrap().contains_key("claude-code:noturn-ts"),
                "neighboring timestamp-less archived session must survive Feb rewrite"
            );
        }

        // --- W3-2: failed summary reload must NOT promote stale losing duplicate into newly timestamped shard ---
        {
            let sub = dir.join("w3_2");
            let arch_path = sub.join("archive.json");
            let shard_dir = sub.join("archive");
            std::fs::create_dir_all(&shard_dir).unwrap();
            let jan = ShardId::Month { year: 2026, month: 1 };
            let feb = ShardId::Month { year: 2026, month: 2 };
            let jan_bytes = br#"{"schema_version":1,"sessions":{"claude-code:dup":{"conversation_id":"dup","source":"claude-code","title":"dup","workspace":"","turns":[{"step":1,"ts":"2026-01-10T10:00:00Z","m":"claude-opus-4-6","in":100,"cr":0,"out":999}]}},"updated_at":"2026-03-01T00:00:10Z"}"#;
            let feb_bytes = br#"{"schema_version":1,"sessions":{"claude-code:dup":{"conversation_id":"dup","source":"claude-code","title":"dup","workspace":"","turns":[{"step":1,"ts":"2026-02-10T10:00:00Z","m":"claude-opus-4-6","in":100,"cr":0,"out":111}]}},"updated_at":"2026-03-01T00:00:01Z"}"#;
            std::fs::write(jan.path_in(&shard_dir), jan_bytes).unwrap();
            std::fs::write(feb.path_in(&shard_dir), feb_bytes).unwrap();

            // Live `dup` now targets Feb alongside another dirty Feb session `other`; loading `dup` fails (`None`).
            let s_dup_feb = mk_sess("dup", "2026-02-20T10:00:00Z", 555, None, None, false);
            let s_other_feb = mk_sess("other", "2026-02-21T10:00:00Z", 50, None, None, false);
            let mut tz = LocalTzCache::new();
            let sum_dup = SessionSummaryData::from_turns(&s_dup_feb.turns, &mut tz);
            let sum_other = SessionSummaryData::from_turns(&s_other_feb.turns, &mut tz);
            let mut arch = UsageArchive::new(Some(arch_path), true);
            arch.set_summary_only(true);
            let pairs = [
                (&s_dup_feb, Some(&sum_dup)),
                (&s_other_feb, Some(&sum_other)),
            ];
            let _ = arch.sync_and_backfill_summary(
                &pairs,
                &pricing,
                u64::MAX,
                true,
                false,
                &SourceDiscoveryFilter::All,
                |_fam, cid| {
                    if cid == "other" {
                        Some(archived_from_session(&s_other_feb))
                    } else {
                        None
                    }
                },
            );
            assert_eq!(
                std::fs::read(feb.path_in(&shard_dir)).unwrap(),
                feb_bytes,
                "Feb shard must not be rewritten/restamped when a known losing duplicate failed reload"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
