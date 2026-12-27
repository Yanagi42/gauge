//! Strictly read-only multi-agent incremental scanner & aggregator for `Gauge`.
//!
//! Supported Tier-1 pure-text agents (via `crate::sources` adapters):
//!   - Antigravity (`agy` CLI / 2.0 App / IDE)
//!   - Claude Code (`~/.claude/projects`, `$CLAUDE_CONFIG_DIR`)
//!   - OpenAI Codex CLI (`~/.codex/sessions`, `$CODEX_HOME`, pure JSONL rollouts only)
//!   - Gemini CLI (`~/.gemini/tmp`, `$GEMINI_CLI_HOME`)
//!
//! Never writes inside agent directories, never touches SQLite databases, never reads credentials.

use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate, Timelike, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::archive::{ArchivedSession, UsageArchive};
use crate::pricing::{CostBreakdown, CostCalcMode, ModelRate, PricingCatalog, PricingTableRow};
use crate::quota::{
    BudgetConfig, BudgetStore, ClaudeCodeQuotaProvider, ProviderQuotaSnapshot, QuotaFamily,
    QuotaProvenance, QuotaProvider, QuotaProviderKind, StatuslineReader, StatuslineSnapshot,
};
use crate::session_meta::{SessionMetaStore, SessionUserMeta};
use crate::sources::{
    build_adapter, default_antigravity_cli_dir, discover_antigravity_sources,
    discover_default_sources, path_eq_platform, relative_components_under,
    retain_latest_turn_for_summary, AdapterPoll, ParsedSession, SessionSummaryData, SourceAdapter,
};

pub use crate::sources::antigravity::{
    parse_pbtxt_title, scan_antigravity_statusline_metrics,
    scan_antigravity_statusline_metrics_for_quota,
    scan_antigravity_statusline_metrics_for_quota_cached,
    scan_antigravity_statusline_metrics_for_quota_cached_with_budget,
    scan_antigravity_today_totals, SessionLiveMetrics, StatuslineLocalMetrics,
};
pub use crate::sources::{
    compute_running_hint, SourceDiscoveryFilter, ACTIVE_MTIME_WINDOW_SECS, RUNNING_STEP_STALE_SECS,
};

const INTERN_CAP: usize = 4096;
const TLS_INTERN_CAP: usize = 256;
const STR_ID_CAP: usize = 65_534; // u16::MAX reserved for StrId::OVERFLOW
const STR_ID_MAX_BYTES: usize = 256;
const TLS_STR_ID_CAP: usize = 256;
const ARCHIVE_PERSIST_DEBOUNCE: Duration = Duration::from_secs(120);

/// Compact 2-byte identifier for interned low-cardinality strings (model names, tool names).
/// Backed by a bounded process-wide interner with thread-local L1 lookup tables (~1 ns resolve,
/// zero locks on the hot path).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct StrId(pub u16);

impl StrId {
    pub const EMPTY: StrId = StrId(0);
    pub const UNKNOWN: StrId = StrId(1);
    pub const OVERFLOW: StrId = StrId(u16::MAX);

    #[inline]
    pub fn as_str(self) -> &'static str {
        resolve_str_id(self)
    }

    #[inline]
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::fmt::Debug for StrId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::fmt::Display for StrId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AsRef<str> for StrId {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

struct StrIdPool {
    map: HashMap<&'static str, StrId>,
    vec: Vec<&'static str>,
}

fn str_id_pool() -> &'static RwLock<StrIdPool> {
    static POOL: OnceLock<RwLock<StrIdPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let mut map = HashMap::with_capacity(64);
        map.insert("", StrId::EMPTY);
        map.insert("unknown", StrId::UNKNOWN);
        let mut vec = Vec::with_capacity(64);
        vec.push("");
        vec.push("unknown");
        RwLock::new(StrIdPool { map, vec })
    })
}

thread_local! {
    static TLS_STR_ID_MAP: std::cell::RefCell<HashMap<&'static str, StrId>> =
        std::cell::RefCell::new(HashMap::with_capacity(32));
    static TLS_STR_ID_TABLE: std::cell::RefCell<Vec<&'static str>> =
        std::cell::RefCell::new(Vec::with_capacity(64));
}

#[inline]
fn clamp_str_id_len(s: &str) -> &str {
    if s.len() <= STR_ID_MAX_BYTES {
        return s;
    }
    let mut end = STR_ID_MAX_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Interns `s` into a compact 2-byte `StrId` with thread-local L1 lookup cache.
/// Strings longer than `STR_ID_MAX_BYTES` are safely truncated on a UTF-8 char boundary;
/// if the global pool reaches `STR_ID_CAP` (65,534 unique strings), returns `StrId::OVERFLOW` (`"other"`).
pub fn intern_str_id(s: &str) -> StrId {
    if s.is_empty() {
        return StrId::EMPTY;
    }
    if s == "unknown" {
        return StrId::UNKNOWN;
    }
    let s = clamp_str_id_len(s);
    if s.is_empty() {
        return StrId::EMPTY;
    }

    if let Some(hit) = TLS_STR_ID_MAP.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|map| map.get(s).copied())
    }) {
        return hit;
    }

    let lock = str_id_pool();
    let (id, static_key): (StrId, Option<&'static str>) = 'resolve: {
        if let Ok(guard) = lock.read() {
            if let Some((&k, &id)) = guard.map.get_key_value(s) {
                break 'resolve (id, Some(k));
            }
            if guard.vec.len() >= STR_ID_CAP {
                break 'resolve (StrId::OVERFLOW, None);
            }
        }
        if let Ok(mut guard) = lock.write() {
            if let Some((&k, &id)) = guard.map.get_key_value(s) {
                break 'resolve (id, Some(k));
            }
            if guard.vec.len() >= STR_ID_CAP {
                break 'resolve (StrId::OVERFLOW, None);
            }
            let id = StrId(guard.vec.len() as u16);
            let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
            guard.vec.push(leaked);
            guard.map.insert(leaked, id);
            break 'resolve (id, Some(leaked));
        }
        (StrId::OVERFLOW, None)
    };

    if let Some(k) = static_key {
        let _ = TLS_STR_ID_MAP.with(|cell| {
            if let Ok(mut map) = cell.try_borrow_mut() {
                if map.len() < TLS_STR_ID_CAP {
                    map.insert(k, id);
                }
            }
        });
    }
    id
}

#[cold]
#[inline(never)]
fn resolve_str_id_slow(idx: usize) -> &'static str {
    let Ok(guard) = str_id_pool().read() else {
        return "other";
    };
    let resolved = guard.vec.get(idx).copied().unwrap_or("other");
    let _ = TLS_STR_ID_TABLE.with(|cell| {
        if let Ok(mut tbl) = cell.try_borrow_mut() {
            let cur_len = tbl.len();
            if cur_len < guard.vec.len() {
                tbl.extend_from_slice(&guard.vec[cur_len..]);
            }
        }
    });
    resolved
}

/// Resolves a `StrId` to its canonical `&'static str` via a lock-free thread-local shadow table.
#[inline]
pub fn resolve_str_id(id: StrId) -> &'static str {
    match id.0 {
        0 => return "",
        1 => return "unknown",
        u16::MAX => return "other",
        _ => {}
    }
    let idx = id.0 as usize;
    if let Some(hit) = TLS_STR_ID_TABLE.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|v| v.get(idx).copied())
    }) {
        return hit;
    }
    resolve_str_id_slow(idx)
}

/// Bounded process-wide string interner for low-cardinality strings (model names, tool names)
/// fronted by a small thread-local L1 cache so parallel transcript workers avoid contending on
/// the global `RwLock` while still returning globally canonical `Arc<str>` pointers.
/// If the global table reaches `INTERN_CAP`, returns a fresh `Arc<str>` without unbounded growth.
pub fn intern_str(s: &str) -> Arc<str> {
    use std::cell::RefCell;

    thread_local! {
        static TLS_INTERN: RefCell<HashMap<String, Arc<str>>> =
            RefCell::new(HashMap::with_capacity(32));
    }

    if let Some(hit) = TLS_INTERN.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|map| map.get(s).map(Arc::clone))
    }) {
        return hit;
    }

    static INTERNER: OnceLock<RwLock<HashSet<Arc<str>>>> = OnceLock::new();
    let lock = INTERNER.get_or_init(|| RwLock::new(HashSet::with_capacity(64)));
    let (arc, cacheable) = 'resolve: {
        if let Ok(guard) = lock.read() {
            if let Some(existing) = guard.get(s) {
                break 'resolve (Arc::clone(existing), true);
            }
            if guard.len() >= INTERN_CAP {
                break 'resolve (Arc::from(s), false);
            }
        }
        if let Ok(mut guard) = lock.write() {
            if let Some(existing) = guard.get(s) {
                break 'resolve (Arc::clone(existing), true);
            }
            let arc: Arc<str> = Arc::from(s);
            let inserted = if guard.len() < INTERN_CAP {
                guard.insert(Arc::clone(&arc));
                true
            } else {
                false
            };
            break 'resolve (arc, inserted);
        }
        (Arc::from(s), false)
    };

    if cacheable {
        let _ = TLS_INTERN.with(|cell| {
            if let Ok(mut map) = cell.try_borrow_mut() {
                if map.len() < TLS_INTERN_CAP {
                    map.insert(s.to_string(), Arc::clone(&arc));
                }
            }
        });
    }
    arc
}

/// Caches local timezone `FixedOffset` per 15-minute UTC bucket to eliminate thousands of
/// redundant Win32 timezone syscalls during session pricing, filtering, and aggregation while
/// remaining exact across DST transitions.
#[derive(Debug, Clone)]
pub struct LocalTzCache {
    last_bucket: i64,
    last_offset: FixedOffset,
    offsets: HashMap<i64, FixedOffset>,
}

impl Default for LocalTzCache {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalTzCache {
    pub fn new() -> Self {
        let now_utc = Utc::now();
        let bucket = now_utc.timestamp().div_euclid(900);
        let offset = *now_utc.with_timezone(&Local).offset();
        let mut offsets = HashMap::with_capacity(16);
        offsets.insert(bucket, offset);
        Self {
            last_bucket: bucket,
            last_offset: offset,
            offsets,
        }
    }

    #[inline]
    pub fn to_local(&mut self, utc: DateTime<Utc>) -> DateTime<Local> {
        let bucket = utc.timestamp().div_euclid(900);
        let offset = if bucket == self.last_bucket {
            self.last_offset
        } else {
            let off = *self
                .offsets
                .entry(bucket)
                .or_insert_with(|| *utc.with_timezone(&Local).offset());
            self.last_bucket = bucket;
            self.last_offset = off;
            off
        };
        DateTime::<Local>::from_naive_utc_and_offset(utc.naive_utc(), offset)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentFamily {
    Antigravity,
    ClaudeCode,
    Codex,
    GrokBuild,
    GeminiCli,
}

impl AgentFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentFamily::Antigravity => "antigravity",
            AgentFamily::ClaudeCode => "claude-code",
            AgentFamily::Codex => "codex",
            AgentFamily::GrokBuild => "grok",
            AgentFamily::GeminiCli => "gemini-cli",
        }
    }

    pub fn label_short(self) -> &'static str {
        match self {
            AgentFamily::Antigravity => "AGY",
            AgentFamily::ClaudeCode => "Claude",
            AgentFamily::Codex => "Codex",
            AgentFamily::GrokBuild => "Grok",
            AgentFamily::GeminiCli => "Gemini",
        }
    }

    pub fn label_full(self) -> &'static str {
        match self {
            AgentFamily::Antigravity => "Antigravity",
            AgentFamily::ClaudeCode => "Claude Code",
            AgentFamily::Codex => "Codex CLI",
            AgentFamily::GrokBuild => "Grok Build",
            AgentFamily::GeminiCli => "Gemini CLI",
        }
    }

    pub fn search_aliases(self) -> &'static [&'static str] {
        match self {
            AgentFamily::Antigravity => &["agy", "antigravity", "cli", "app", "ide"],
            AgentFamily::ClaudeCode => &["claude", "claude-code", "claudecode"],
            AgentFamily::Codex => &["codex", "codex-cli", "openai-codex"],
            AgentFamily::GrokBuild => &["grok", "grok-build", "grokbuild", "xai"],
            AgentFamily::GeminiCli => &["gemini", "gemini-cli", "geminicli"],
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "agy" | "antigravity" | "antigravity-cli" | "antigravity-ide" | "cli" | "app"
            | "ide" => Some(AgentFamily::Antigravity),
            "claude" | "claude-code" | "claudecode" | "cc" => Some(AgentFamily::ClaudeCode),
            "codex" | "codex-cli" | "openai-codex" => Some(AgentFamily::Codex),
            "grok" | "grok-build" | "grokbuild" | "xai" => Some(AgentFamily::GrokBuild),
            "gemini" | "gemini-cli" | "geminicli" => Some(AgentFamily::GeminiCli),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceKind {
    Cli,
    App,
    Ide,
    ClaudeCode,
    Codex,
    GrokBuild,
    GeminiCli,
    Custom,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Cli => "cli",
            SourceKind::App => "app",
            SourceKind::Ide => "ide",
            SourceKind::ClaudeCode => "claude-code",
            SourceKind::Codex => "codex",
            SourceKind::GrokBuild => "grok",
            SourceKind::GeminiCli => "gemini-cli",
            SourceKind::Custom => "custom",
        }
    }

    pub fn label_short(self) -> &'static str {
        match self {
            SourceKind::Cli => "CLI",
            SourceKind::App => "App",
            SourceKind::Ide => "IDE",
            SourceKind::ClaudeCode => "Claude",
            SourceKind::Codex => "Codex",
            SourceKind::GrokBuild => "Grok",
            SourceKind::GeminiCli => "Gemini",
            SourceKind::Custom => "自定义",
        }
    }

    pub fn agent_family(self) -> AgentFamily {
        match self {
            SourceKind::Cli | SourceKind::App | SourceKind::Ide | SourceKind::Custom => {
                AgentFamily::Antigravity
            }
            SourceKind::ClaudeCode => AgentFamily::ClaudeCode,
            SourceKind::Codex => AgentFamily::Codex,
            SourceKind::GrokBuild => AgentFamily::GrokBuild,
            SourceKind::GeminiCli => AgentFamily::GeminiCli,
        }
    }

    pub fn family_label(self) -> &'static str {
        self.agent_family().label_full()
    }

    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "cli" | "antigravity-cli" | "agy-cli" | "agy" => SourceKind::Cli,
            "app" | "antigravity" | "agy-app" => SourceKind::App,
            "ide" | "antigravity-ide" | "agy-ide" => SourceKind::Ide,
            "claude-code" | "claude" | "claudecode" => SourceKind::ClaudeCode,
            "codex" | "codex-cli" | "openai-codex" => SourceKind::Codex,
            "grok" | "grok-build" | "grokbuild" | "xai" => SourceKind::GrokBuild,
            "gemini-cli" | "gemini" | "geminicli" => SourceKind::GeminiCli,
            _ => SourceKind::Custom,
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        Self::from_str_loose(s)
    }

    pub fn infer_from_path(path: &Path) -> Self {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match name.as_str() {
            "antigravity-cli" => return SourceKind::Cli,
            "antigravity" => return SourceKind::App,
            "antigravity-ide" => return SourceKind::Ide,
            ".claude" | "claude" => return SourceKind::ClaudeCode,
            ".codex" | "codex" => return SourceKind::Codex,
            ".grok" | "grok" | "grok-build" => return SourceKind::GrokBuild,
            "gemini-cli" => return SourceKind::GeminiCli,
            ".gemini" => {
                if path.join("tmp").is_dir() && !path.join("brain").is_dir() {
                    return SourceKind::GeminiCli;
                }
            }
            "tmp" => {
                let parent_is_gemini = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case(".gemini"))
                    .unwrap_or(false);
                if parent_is_gemini {
                    return SourceKind::GeminiCli;
                }
            }
            _ => {}
        }
        // Directory layout fallback for non-default custom paths (e.g. `--data-dir <path>`).
        if path.join("brain").is_dir() {
            return SourceKind::Custom;
        }
        if path.join("projects").is_dir() {
            return SourceKind::ClaudeCode;
        }
        if path.join("sessions").is_dir() {
            // Distinguish Grok Build (`sessions/<percent-encoded-cwd>/<uuid>/usage.json`) from Codex (`sessions/YYYY/MM/DD`).
            let looks_like_grok = std::fs::read_dir(path.join("sessions"))
                .ok()
                .map(|rd| {
                    rd.flatten().any(|e| {
                        let n = e.file_name();
                        let s = n.to_string_lossy();
                        s.contains('%')
                            || (e.path().is_dir()
                                && std::fs::read_dir(e.path())
                                    .ok()
                                    .map(|sub| {
                                        sub.flatten().any(|c| {
                                            c.path().join("usage.json").is_file()
                                                || c.path().join("summary.json").is_file()
                                        })
                                    })
                                    .unwrap_or(false))
                    })
                })
                .unwrap_or(false);
            if looks_like_grok {
                return SourceKind::GrokBuild;
            }
            return SourceKind::Codex;
        }
        if path.join("archived_sessions").is_dir() {
            return SourceKind::Codex;
        }
        if path.join("tmp").is_dir() {
            return SourceKind::GeminiCli;
        }
        SourceKind::Custom
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TokenCounts {
    pub calls: u64,
    pub input_tokens: u64,       // Uncached new input tokens
    pub cache_read_tokens: u64,  // Prompt cache read tokens
    pub cache_write_tokens: u64, // Prompt cache creation tokens (if reported)
    pub output_tokens: u64,      // Output tokens (thinking + response + tool calls)
    pub peak_context: u64,       // Max single-call total input tokens
    pub cost: CostBreakdown,     // Estimated API cost in USD
}

impl TokenCounts {
    pub fn total_input(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_input().saturating_add(self.output_tokens)
    }

    pub fn non_cached_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.output_tokens)
    }

    pub fn cache_hit_rate(&self) -> f64 {
        let denom = self.total_input();
        if denom == 0 {
            0.0
        } else {
            (self.cache_read_tokens as f64 / denom as f64) * 100.0
        }
    }

    #[allow(dead_code)]
    pub fn add_call(&mut self, input: u64, cache_read: u64, cache_write: u64, output: u64) {
        self.add_call_with_cost(input, cache_read, cache_write, output, CostBreakdown::default());
    }

    pub fn add_call_with_cost(
        &mut self,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
        cost: CostBreakdown,
    ) {
        self.calls = self.calls.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(cache_read);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(cache_write);
        self.output_tokens = self.output_tokens.saturating_add(output);
        self.cost.merge(&cost);
        let ctx = input.saturating_add(cache_read).saturating_add(cache_write);
        if ctx > self.peak_context {
            self.peak_context = ctx;
        }
    }

    pub fn merge(&mut self, other: &TokenCounts) {
        self.calls = self.calls.saturating_add(other.calls);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(other.cache_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cost.merge(&other.cost);
        if other.peak_context > self.peak_context {
            self.peak_context = other.peak_context;
        }
    }
}

const TURN_TS_SHIFT: u32 = 16;
const TURN_TS_MIN_I48: i64 = -(1i64 << 47); // signed 48-bit min = None sentinel
const TURN_TS_MAX_I48: i64 = (1i64 << 47) - 1;
const TURN_GEN_DS_NONE: u16 = u16::MAX;
const TURN_STEP_MIN_I24: i32 = -(1i32 << 23);
const TURN_STEP_MAX_I24: i32 = (1i32 << 23) - 1;
const TURN_FLAG_CHECKPOINT: u8 = 1 << 0;
const TURN_FLAG_UNPRICED: u8 = 1 << 1;
const TURN_FLAG_HAS_NATIVE_COST: u8 = 1 << 2;
const TURN_FLAG_STREAM_DECODE_TPS: u8 = 1 << 3;

/// Compact 72-byte `Copy` turn telemetry record (down from 168 B + heap `Box<[Arc<str>]>`).
/// Tool names are stored contiguously in `SessionInfo.tool_pool: Arc<[StrId]>` and addressed
/// via `(tool_start, tool_len)` so each turn holds zero heap allocations (`!needs_drop`).
///
/// Bit-packed fields preserve the exact 72-byte budget while adding 0.1 s decisecond duration
/// (`gen_ds`) and native log cost (`native_cost_usd`):
///   - `ts_and_gen`: upper 48 bits = signed UTC unix ms (±4,462 yrs around 1970); lower 16 bits = `gen_ds` (`u16::MAX` = None).
///   - `step_and_flags`: upper 24 bits = signed `step_index` (±8.3M); lower 8 bits = `flags`.
#[derive(Debug, Clone, Copy)]
pub struct TurnRecord {
    ts_and_gen: u64,            // [ts_ms: i48 << 16 | gen_ds_raw: u16]
    step_and_flags: u32,        // [step_index: i24 << 8 | flags: u8]
    input_tokens: u32,          // saturating per-call uncached input tokens
    cache_read_tokens: u32,     // saturating per-call prompt cache read tokens
    cache_write_tokens: u32,    // saturating per-call prompt cache write tokens
    cache_write_1h_tokens: u32, // subset of cache_write_tokens billed at 1h TTL (NOT additive)
    output_tokens: u32,         // saturating per-call output tokens
    reasoning_tokens: u32,      // informational subset of output_tokens (NOT additive)
    thinking_chars: u32,        // plaintext thinking/reasoning character count
    tool_start: u32,            // start index in SessionInfo.tool_pool
    cost_input_usd: f32,
    cost_cache_read_usd: f32,
    cost_cache_write_usd: f32,
    cost_output_usd: f32,
    cost_cache_saved_usd: f32,
    native_cost_usd: f32,       // optional log-reported costUSD/cost_usd (valid iff TURN_FLAG_HAS_NATIVE_COST)
    model: StrId,               // 2 B interned model ID
    tool_len: u16,              // slice len in SessionInfo.tool_pool
}

impl Default for TurnRecord {
    #[inline]
    fn default() -> Self {
        Self {
            ts_and_gen: pack_ts_and_gen(TURN_TS_MIN_I48, TURN_GEN_DS_NONE),
            step_and_flags: 0,
            input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_1h_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            thinking_chars: 0,
            tool_start: 0,
            cost_input_usd: 0.0,
            cost_cache_read_usd: 0.0,
            cost_cache_write_usd: 0.0,
            cost_output_usd: 0.0,
            cost_cache_saved_usd: 0.0,
            native_cost_usd: 0.0,
            model: StrId::UNKNOWN,
            tool_len: 0,
        }
    }
}

/// Unified end-to-end speed thresholds (0.1 s decisecond resolution):
/// requires `>= 3.0 s` (`30` ds) and `>= 160` output tokens so prefill/TTFT-dominated short
/// tool calls (`< 150 tok`) do not skew end-to-end average speed.
pub const TPS_MIN_GEN_DS: u16 = 30;
pub const TPS_MIN_GEN_SECS: u32 = 3;
pub const TPS_MIN_OUTPUT_TOKENS: u64 = 160;

/// Streaming decode speed thresholds (TTFT deducted from multi-chunk assistant timestamps, e.g.
/// Claude Code JSONL): requires `>= 1.5 s` (`15` ds) decode span and `>= 64` output tokens.
pub const TPS_MIN_STREAM_GEN_DS: u16 = 15;
pub const TPS_MIN_STREAM_OUTPUT_TOKENS: u64 = 64;

#[inline]
fn sat_u32(v: u64) -> u32 {
    v.min(u32::MAX as u64) as u32
}

#[inline]
fn encode_ts_i48(ts: Option<DateTime<Utc>>) -> i64 {
    ts.map_or(TURN_TS_MIN_I48, |dt| {
        dt.timestamp_millis()
            .clamp(TURN_TS_MIN_I48 + 1, TURN_TS_MAX_I48)
    })
}

#[inline]
fn encode_gen_ds_from_secs(gen_secs: Option<u32>) -> u16 {
    gen_secs.map_or(TURN_GEN_DS_NONE, |g| {
        g.saturating_mul(10).min((TURN_GEN_DS_NONE - 1) as u32) as u16
    })
}

#[inline]
fn encode_gen_ds(gen_ds: Option<u16>) -> u16 {
    gen_ds.map_or(TURN_GEN_DS_NONE, |d| d.min(TURN_GEN_DS_NONE - 1))
}

#[inline]
const fn pack_ts_and_gen(ts_i48: i64, gen_ds_raw: u16) -> u64 {
    ((ts_i48 as u64) << TURN_TS_SHIFT) | (gen_ds_raw as u64)
}

#[inline]
fn pack_step_and_flags(step: i64, flags: u8) -> u32 {
    let clamped = step.clamp(TURN_STEP_MIN_I24 as i64, TURN_STEP_MAX_I24 as i64) as i32;
    ((clamped as u32) << 8) | (flags as u32)
}

/// Bounds-checked lookup of a turn's `StrId` tool slice from a session's `tool_pool`.
#[inline]
pub fn turn_tool_ids_from_pool<'a>(pool: &'a [StrId], t: &TurnRecord) -> &'a [StrId] {
    let len = t.tool_count();
    if len == 0 {
        return &[];
    }
    let start = t.tool_start() as usize;
    let Some(end) = start.checked_add(len) else {
        return &[];
    };
    pool.get(start..end).unwrap_or(&[])
}

/// Appends `tools` into `pool` and returns `(tool_start, tool_len)` safely clamped to `u32`/`u16`.
#[inline]
pub fn push_tools_into_pool(pool: &mut Vec<StrId>, tools: &[StrId]) -> (u32, u16) {
    if tools.is_empty() {
        return (0, 0);
    }
    let Ok(start) = u32::try_from(pool.len()) else {
        return (0, 0);
    };
    let take = tools.len().min(u16::MAX as usize);
    pool.extend_from_slice(&tools[..take]);
    (start, take as u16)
}

impl TurnRecord {
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn new(
        step_index: i64,
        timestamp_utc: Option<DateTime<Utc>>,
        model: StrId,
        is_checkpoint: bool,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cache_write_1h_tokens: u64,
        output_tokens: u64,
        reasoning_tokens: u64,
        tool_start: u32,
        tool_len: u16,
        thinking_chars: u64,
        gen_secs: Option<u32>,
        cost: CostBreakdown,
    ) -> Self {
        let mut flags = 0u8;
        if is_checkpoint {
            flags |= TURN_FLAG_CHECKPOINT;
        }
        if cost.unpriced_calls > 0 {
            flags |= TURN_FLAG_UNPRICED;
        }
        Self {
            ts_and_gen: pack_ts_and_gen(
                encode_ts_i48(timestamp_utc),
                encode_gen_ds_from_secs(gen_secs),
            ),
            step_and_flags: pack_step_and_flags(step_index, flags),
            input_tokens: sat_u32(input_tokens),
            cache_read_tokens: sat_u32(cache_read_tokens),
            cache_write_tokens: sat_u32(cache_write_tokens),
            cache_write_1h_tokens: sat_u32(cache_write_1h_tokens),
            output_tokens: sat_u32(output_tokens),
            reasoning_tokens: sat_u32(reasoning_tokens),
            thinking_chars: sat_u32(thinking_chars),
            tool_start: if tool_len == 0 { 0 } else { tool_start },
            cost_input_usd: cost.input_usd as f32,
            cost_cache_read_usd: cost.cache_read_usd as f32,
            cost_cache_write_usd: cost.cache_write_usd as f32,
            cost_output_usd: cost.output_usd as f32,
            cost_cache_saved_usd: cost.cache_saved_usd as f32,
            native_cost_usd: 0.0,
            model,
            tool_len,
        }
    }

    #[inline]
    fn flags(&self) -> u8 {
        (self.step_and_flags & 0xFF) as u8
    }

    #[inline]
    fn set_flag(&mut self, bit: u8, enabled: bool) {
        if enabled {
            self.step_and_flags |= bit as u32;
        } else {
            self.step_and_flags &= !(bit as u32);
        }
    }

    #[inline]
    pub fn step_index(&self) -> i64 {
        ((self.step_and_flags as i32) >> 8) as i64
    }

    #[inline]
    pub fn timestamp_ms(&self) -> Option<i64> {
        let ts = (self.ts_and_gen as i64) >> TURN_TS_SHIFT;
        (ts != TURN_TS_MIN_I48).then_some(ts)
    }

    #[inline]
    pub fn timestamp_utc(&self) -> Option<DateTime<Utc>> {
        self.timestamp_ms().and_then(DateTime::from_timestamp_millis)
    }

    #[inline]
    pub fn model_id(&self) -> StrId {
        self.model
    }

    #[inline]
    pub fn model_str(&self) -> &'static str {
        self.model.as_str()
    }

    #[inline]
    pub fn model_arc(&self) -> Arc<str> {
        intern_str(self.model.as_str())
    }

    #[inline]
    pub fn is_checkpoint(&self) -> bool {
        (self.flags() & TURN_FLAG_CHECKPOINT) != 0
    }

    #[inline]
    pub fn is_unpriced(&self) -> bool {
        (self.flags() & TURN_FLAG_UNPRICED) != 0
    }

    #[inline]
    pub fn has_native_cost(&self) -> bool {
        (self.flags() & TURN_FLAG_HAS_NATIVE_COST) != 0
    }

    #[inline]
    pub fn native_cost_usd(&self) -> Option<f64> {
        self.has_native_cost().then_some(self.native_cost_usd as f64).filter(|v| v.is_finite() && *v >= 0.0)
    }

    #[inline]
    pub fn set_native_cost_usd(&mut self, usd: Option<f64>) {
        if let Some(v) = usd.filter(|x| x.is_finite() && *x >= 0.0 && (*x as f32).is_finite()) {
            self.native_cost_usd = v as f32;
            self.set_flag(TURN_FLAG_HAS_NATIVE_COST, true);
        } else {
            self.native_cost_usd = 0.0;
            self.set_flag(TURN_FLAG_HAS_NATIVE_COST, false);
        }
    }

    /// `true` when `gen_ds` / `output_tps()` was derived from streaming decode chunks
    /// (TTFT deducted, e.g. Claude Code JSONL multi-chunk assistant events) rather than
    /// end-to-end wall-clock turn duration (which includes prefill/TTFT & thinking).
    #[inline]
    pub fn is_stream_decode_tps(&self) -> bool {
        (self.flags() & TURN_FLAG_STREAM_DECODE_TPS) != 0
    }

    #[inline]
    pub fn set_stream_decode_tps(&mut self, stream: bool) {
        self.set_flag(TURN_FLAG_STREAM_DECODE_TPS, stream);
    }

    #[inline]
    pub fn input_tokens(&self) -> u64 {
        self.input_tokens as u64
    }

    #[inline]
    pub fn cache_read_tokens(&self) -> u64 {
        self.cache_read_tokens as u64
    }

    #[inline]
    pub fn cache_write_tokens(&self) -> u64 {
        self.cache_write_tokens as u64
    }

    #[inline]
    pub fn cache_write_1h_tokens(&self) -> u64 {
        self.cache_write_1h_tokens as u64
    }

    #[inline]
    pub fn output_tokens(&self) -> u64 {
        self.output_tokens as u64
    }

    #[inline]
    pub fn reasoning_tokens(&self) -> u64 {
        self.reasoning_tokens as u64
    }

    #[inline]
    pub fn thinking_chars(&self) -> u64 {
        self.thinking_chars as u64
    }

    /// Estimated generation duration in deciseconds (0.1 s units), avoiding integer-second truncation bias.
    #[inline]
    pub fn gen_ds(&self) -> Option<u16> {
        let raw = (self.ts_and_gen & 0xFFFF) as u16;
        (raw != TURN_GEN_DS_NONE).then_some(raw)
    }

    /// Estimated generation duration in fractional seconds (0.1 s precision).
    #[inline]
    pub fn gen_secs_f64(&self) -> Option<f64> {
        self.gen_ds().map(|ds| ds as f64 / 10.0)
    }

    /// Rounded whole-second generation duration (backward-compatible accessor).
    #[inline]
    pub fn gen_secs(&self) -> Option<u32> {
        self.gen_ds().map(|ds| ((ds as u32) + 5) / 10)
    }

    #[inline]
    pub fn tool_start(&self) -> u32 {
        self.tool_start
    }

    #[inline]
    pub fn tool_count(&self) -> usize {
        self.tool_len as usize
    }

    #[inline]
    pub fn has_tools(&self) -> bool {
        self.tool_len > 0
    }

    #[inline]
    pub fn cost_breakdown(&self) -> CostBreakdown {
        CostBreakdown {
            input_usd: self.cost_input_usd as f64,
            cache_read_usd: self.cost_cache_read_usd as f64,
            cache_write_usd: self.cost_cache_write_usd as f64,
            output_usd: self.cost_output_usd as f64,
            cache_saved_usd: self.cost_cache_saved_usd as f64,
            unpriced_calls: u64::from(self.is_unpriced()),
        }
    }

    #[inline]
    pub fn cost_total_usd(&self) -> f64 {
        self.cost_input_usd as f64
            + self.cost_cache_read_usd as f64
            + self.cost_cache_write_usd as f64
            + self.cost_output_usd as f64
    }

    #[inline]
    pub fn set_cost(&mut self, cost: CostBreakdown) {
        self.cost_input_usd = cost.input_usd as f32;
        self.cost_cache_read_usd = cost.cache_read_usd as f32;
        self.cost_cache_write_usd = cost.cache_write_usd as f32;
        self.cost_output_usd = cost.output_usd as f32;
        self.cost_cache_saved_usd = cost.cache_saved_usd as f32;
        self.set_flag(TURN_FLAG_UNPRICED, cost.unpriced_calls > 0);
    }

    #[inline]
    pub fn with_cost(mut self, cost: CostBreakdown) -> Self {
        self.set_cost(cost);
        self
    }

    #[inline]
    pub fn set_gen_ds(&mut self, gen_ds: Option<u16>) {
        let ts_i48 = (self.ts_and_gen as i64) >> TURN_TS_SHIFT;
        self.ts_and_gen = pack_ts_and_gen(ts_i48, encode_gen_ds(gen_ds));
    }

    #[inline]
    pub fn set_gen_secs(&mut self, gen_secs: Option<u32>) {
        let ts_i48 = (self.ts_and_gen as i64) >> TURN_TS_SHIFT;
        self.ts_and_gen = pack_ts_and_gen(ts_i48, encode_gen_ds_from_secs(gen_secs));
    }

    #[inline]
    pub fn set_tool_span(&mut self, start: u32, len: u16) {
        self.tool_start = if len == 0 { 0 } else { start };
        self.tool_len = len;
    }

    #[inline]
    pub fn clear_tools(&mut self) {
        self.tool_start = 0;
        self.tool_len = 0;
    }

    #[inline]
    pub fn set_step_index(&mut self, step: i64) {
        let flags = self.flags();
        self.step_and_flags = pack_step_and_flags(step, flags);
    }

    #[inline]
    pub fn set_timestamp_utc(&mut self, ts: Option<DateTime<Utc>>) {
        let gen_raw = (self.ts_and_gen & 0xFFFF) as u16;
        self.ts_and_gen = pack_ts_and_gen(encode_ts_i48(ts), gen_raw);
    }

    #[inline]
    pub fn set_model(&mut self, model: StrId) {
        self.model = model;
    }

    #[inline]
    pub fn set_checkpoint(&mut self, cp: bool) {
        self.set_flag(TURN_FLAG_CHECKPOINT, cp);
    }

    #[inline]
    pub fn set_input_tokens(&mut self, v: u64) {
        self.input_tokens = sat_u32(v);
    }

    #[inline]
    pub fn set_cache_read_tokens(&mut self, v: u64) {
        self.cache_read_tokens = sat_u32(v);
    }

    #[inline]
    pub fn set_cache_write_tokens(&mut self, v: u64) {
        self.cache_write_tokens = sat_u32(v);
    }

    #[inline]
    pub fn set_cache_write_1h_tokens(&mut self, v: u64) {
        self.cache_write_1h_tokens = sat_u32(v);
    }

    #[inline]
    pub fn set_output_tokens(&mut self, v: u64) {
        self.output_tokens = sat_u32(v);
    }

    #[inline]
    pub fn set_reasoning_tokens(&mut self, v: u64) {
        self.reasoning_tokens = sat_u32(v);
    }

    #[inline]
    pub fn set_thinking_chars(&mut self, v: u64) {
        self.thinking_chars = sat_u32(v);
    }

    /// Whether this turn involved model thinking/reasoning (plaintext chars or token count).
    #[inline]
    pub fn has_thinking(&self) -> bool {
        self.thinking_chars > 0 || self.reasoning_tokens > 0
    }

    /// Output generation speed (tokens/s) using 0.1 s decisecond precision.
    ///   - End-to-end turns (e.g. Antigravity): requires `>= 3.0 s` and `>= 160` output tokens (TTFT & thinking included).
    ///   - Streaming decode turns (e.g. Claude Code multi-chunk): requires `>= 1.5 s` and `>= 64` output tokens (TTFT deducted).
    #[inline]
    pub fn output_tps(&self) -> Option<f64> {
        let ds = self.gen_ds()?;
        let out = self.output_tokens();
        let (min_ds, min_out) = if self.is_stream_decode_tps() {
            (TPS_MIN_STREAM_GEN_DS, TPS_MIN_STREAM_OUTPUT_TOKENS)
        } else {
            (TPS_MIN_GEN_DS, TPS_MIN_OUTPUT_TOKENS)
        };
        if ds < min_ds || out < min_out {
            return None;
        }
        Some(out as f64 / (ds as f64 / 10.0))
    }

    #[inline]
    pub fn total_input(&self) -> u64 {
        (self.input_tokens as u64)
            .saturating_add(self.cache_read_tokens as u64)
            .saturating_add(self.cache_write_tokens as u64)
    }

    #[inline]
    pub fn total_tokens(&self) -> u64 {
        self.total_input().saturating_add(self.output_tokens as u64)
    }

    #[inline]
    pub fn cache_hit_rate(&self) -> f64 {
        let d = self.total_input();
        if d == 0 {
            0.0
        } else {
            (self.cache_read_tokens as f64 / d as f64) * 100.0
        }
    }
}

/// Prices a `TurnRecord` using `CostCalcMode::Auto` (prefer native log `costUSD` when present,
/// else local catalog with `cache_write_1h_tokens` at 2.0x base input).
pub fn price_turn_record(
    pricing: &PricingCatalog,
    eff_model: &str,
    t: &TurnRecord,
    local_date: Option<NaiveDate>,
) -> CostBreakdown {
    price_turn_record_with_mode(pricing, CostCalcMode::Auto, eff_model, t, local_date)
}

/// Prices a `TurnRecord` under the explicit [`CostCalcMode`] (`Auto` / `Calculate` / `Display`),
/// honoring `cache_write_1h_tokens` at 2.0x base input when computing from catalog rates.
pub fn price_turn_record_with_mode(
    pricing: &PricingCatalog,
    mode: CostCalcMode,
    eff_model: &str,
    t: &TurnRecord,
    local_date: Option<NaiveDate>,
) -> CostBreakdown {
    let cw = t.cache_write_tokens();
    let cw_1h = t.cache_write_1h_tokens().min(cw);
    match mode {
        CostCalcMode::Display => {
            return match t.native_cost_usd() {
                Some(native) => pricing.breakdown_from_native_usd(
                    eff_model,
                    t.input_tokens(),
                    t.cache_read_tokens(),
                    cw,
                    cw_1h,
                    t.output_tokens(),
                    local_date,
                    native,
                ),
                None => CostBreakdown::unpriced(),
            };
        }
        CostCalcMode::Auto => {
            if let Some(native) = t.native_cost_usd() {
                return pricing.breakdown_from_native_usd(
                    eff_model,
                    t.input_tokens(),
                    t.cache_read_tokens(),
                    cw,
                    cw_1h,
                    t.output_tokens(),
                    local_date,
                    native,
                );
            }
        }
        CostCalcMode::Calculate => {}
    }

    if cw_1h == 0 {
        return pricing.price_turn(
            eff_model,
            t.input_tokens(),
            t.cache_read_tokens(),
            cw,
            t.output_tokens(),
            local_date,
        );
    }
    let ctx = t.total_input();
    let Some(rate) = pricing.resolve_rate(eff_model, ctx, local_date) else {
        return CostBreakdown::unpriced();
    };
    let cw_5m = cw.saturating_sub(cw_1h);
    let mut cost = rate.calculate(
        t.input_tokens(),
        t.cache_read_tokens(),
        cw_5m,
        t.output_tokens(),
    );
    cost.cache_write_usd += (cw_1h as f64 / 1_000_000.0) * (rate.input * 2.0);
    cost
}

/// Dominant model by token volume, preferring real named models over compaction checkpoints.
pub fn compute_primary_model(turns: &[TurnRecord]) -> Arc<str> {
    let mut by_m: Vec<(StrId, bool, u64)> = Vec::with_capacity(4);
    for t in turns {
        let mid = t.model_id();
        let cp = t.is_checkpoint();
        let tok = t.total_tokens();
        if let Some(entry) = by_m.iter_mut().find(|(m, _, _)| *m == mid) {
            entry.1 &= cp;
            entry.2 = entry.2.saturating_add(tok);
        } else {
            by_m.push((mid, cp, tok));
        }
    }
    by_m.into_iter()
        .max_by(|(id_a, cp_a, tok_a), (id_b, cp_b, tok_b)| {
            // Non-checkpoint models always rank above pure checkpoint buckets
            cp_b.cmp(cp_a)
                .then_with(|| tok_a.cmp(tok_b))
                .then_with(|| id_a.as_str().cmp(id_b.as_str()))
        })
        .map(|(m, _, _)| intern_str(m.as_str()))
        .unwrap_or_else(|| intern_str("-"))
}

/// Effective active duration in seconds (sums consecutive turn intervals capped at 10 min idle).
/// Uses a zero-allocation single-pass fast path when timestamps are monotonic.
pub fn compute_active_duration_secs(turns: &[TurnRecord]) -> u64 {
    let mut count = 0usize;
    let mut prev: Option<i64> = None;
    let mut secs: u64 = 0;
    let mut out_of_order = false;
    for t in turns {
        let Some(ts) = t.timestamp_ms() else { continue };
        count += 1;
        if let Some(p) = prev {
            if ts < p {
                out_of_order = true;
                break;
            }
            let delta = (ts - p) / 1000;
            if delta > 0 {
                secs = secs.saturating_add((delta as u64).min(600));
            }
        }
        prev = Some(ts);
    }
    if !out_of_order {
        return if count == 0 {
            0
        } else if count == 1 {
            15
        } else {
            secs.max(15)
        };
    }

    let mut times: Vec<i64> = turns.iter().filter_map(TurnRecord::timestamp_ms).collect();
    if times.is_empty() {
        return 0;
    }
    times.sort_unstable();
    if times.len() == 1 {
        return 15;
    }
    let mut secs: u64 = 0;
    for w in times.windows(2) {
        let delta = (w[1] - w[0]) / 1000;
        if delta > 0 {
            secs = secs.saturating_add((delta as u64).min(600));
        }
    }
    secs.max(15)
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub conversation_id: String,
    pub title: String,
    pub workspace: String,
    pub source: SourceKind,
    pub is_archived: bool,
    pub is_subagent: bool,
    pub parent_id: Option<String>,
    pub parent_title: String,
    pub turns: Arc<[TurnRecord]>,
    /// Flat per-session pool of interned tool IDs indexed by each turn's `(tool_start, tool_len)`.
    pub tool_pool: Arc<[StrId]>,
    pub counts: TokenCounts,
    pub models: BTreeSet<String>,
    pub first_time: Option<DateTime<Local>>,
    pub last_time: Option<DateTime<Local>>,
    pub last_file_mtime_utc: Option<DateTime<Utc>>,
    pub is_running_hint: bool,
    pub primary_model: Arc<str>,
    pub active_duration_secs: u64,
    pub compaction_count: u32,
    pub thinking_turns: u32,
}

impl SessionInfo {
    /// Recomputes precomputed summary fields (`primary_model`, `active_duration_secs`,
    /// `compaction_count`, `thinking_turns`) from `self.turns`.
    pub fn recompute_summary(&mut self) {
        self.primary_model = compute_primary_model(&self.turns);
        self.active_duration_secs = compute_active_duration_secs(&self.turns);
        self.compaction_count = self.turns.iter().filter(|t| t.is_checkpoint()).count() as u32;
        self.thinking_turns = self.turns.iter().filter(|t| t.has_thinking()).count() as u32;
    }

    /// Dominant model by token volume, preferring real named models over compaction checkpoints.
    #[inline]
    pub fn primary_model(&self) -> &str {
        &self.primary_model
    }

    #[allow(dead_code)]
    pub fn workspace_short(&self) -> String {
        workspace_short_name(&self.workspace)
    }

    #[inline]
    pub fn compaction_count(&self) -> usize {
        self.compaction_count as usize
    }

    /// Returns the `StrId` slice of tools invoked in turn `t` (bounds-checked, empty if out of range).
    #[inline]
    pub fn turn_tool_ids(&self, t: &TurnRecord) -> &[StrId] {
        turn_tool_ids_from_pool(&self.tool_pool, t)
    }

    /// Iterates over the canonical `&'static str` tool names invoked in turn `t`.
    #[inline]
    pub fn turn_tool_names(&self, t: &TurnRecord) -> impl Iterator<Item = &'static str> + '_ {
        self.turn_tool_ids(t).iter().map(|id| id.as_str())
    }

    /// Joins the tool names invoked in turn `t` with `sep` (zero allocation when empty).
    pub fn join_turn_tools(&self, t: &TurnRecord, sep: &str) -> String {
        let ids = self.turn_tool_ids(t);
        if ids.is_empty() {
            return String::new();
        }
        let mut cap = sep.len().saturating_mul(ids.len().saturating_sub(1));
        for id in ids {
            cap = cap.saturating_add(id.as_str().len());
        }
        let mut out = String::with_capacity(cap);
        for (i, id) in ids.iter().enumerate() {
            if i > 0 {
                out.push_str(sep);
            }
            out.push_str(id.as_str());
        }
        out
    }

    /// Count & uncached input volume of significant multi-turn prompt cache misses (>=30K ctx, <50% hit).
    pub fn cache_miss_stats(&self) -> (usize, u64) {
        let mut count = 0usize;
        let mut uncached = 0u64;
        for (idx, t) in self.turns.iter().enumerate() {
            if idx == 0 || t.is_checkpoint() {
                continue;
            }
            let ctx = t.total_input();
            if ctx >= 30_000 && t.cache_hit_rate() < 50.0 {
                count += 1;
                uncached = uncached.saturating_add(t.input_tokens());
            }
        }
        (count, uncached)
    }

    /// Current live context size (most recent turn's total input tokens).
    pub fn latest_context(&self) -> u64 {
        self.turns.last().map(TurnRecord::total_input).unwrap_or(0)
    }

    /// Effective active duration in seconds (sums consecutive turn intervals capped at 10 min idle).
    #[inline]
    pub fn active_duration_secs(&self) -> u64 {
        self.active_duration_secs
    }

    #[inline]
    pub fn thinking_turns(&self) -> usize {
        self.thinking_turns as usize
    }

    pub fn total_thinking_chars(&self) -> u64 {
        self.turns.iter().map(TurnRecord::thinking_chars).sum()
    }

    pub fn tool_counts(&self) -> BTreeMap<String, u64> {
        let mut map: BTreeMap<String, u64> = BTreeMap::new();
        for t in self.turns.iter() {
            for name in self.turn_tool_names(t) {
                if let Some(cnt) = map.get_mut(name) {
                    *cnt += 1;
                } else {
                    map.insert(name.to_string(), 1);
                }
            }
        }
        map
    }
}

/// Formats a sub-second (0.1 s decisecond) turn duration concisely:
/// e.g. `39` -> `"3.9s"`, `100` -> `"10s"`, `1250` -> `"2m05s"`.
pub fn fmt_gen_ds_short(ds: u16) -> String {
    let secs = ds as u64 / 10;
    let frac = ds as u64 % 10;
    if secs < 60 {
        if frac == 0 {
            format!("{secs}s")
        } else {
            format!("{secs}.{frac}s")
        }
    } else {
        fmt_duration_short(((ds as u64) + 5) / 10)
    }
}

pub fn fmt_duration_short(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", (secs + 30) / 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h{m:02}m")
    }
}

pub fn fmt_gap(secs: i64) -> String {
    if secs < 0 {
        return String::new();
    }
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

pub fn workspace_short_name(workspace: &str) -> String {
    let trimmed = workspace.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed == "(未知工作区)" || trimmed == "(unknown)" {
        return String::new();
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

pub const COMPACTION_MODEL_LABEL: &str = "(上下文压缩)";

pub fn is_compaction_model(model: &str) -> bool {
    model == COMPACTION_MODEL_LABEL || model == "compaction"
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ModelCacheStats {
    pub miss_count: usize,
    pub miss_uncached_tokens: u64,
    pub multi_turn_calls: u64,
    pub multi_turn_input: u64,
    pub multi_turn_cache_read: u64,
    /// Output tokens / generation time over calls with a trustworthy speed estimate.
    pub speed_output_tokens: u64,
    pub speed_gen_secs: u64,
    pub speed_gen_ds: u64,
    pub speed_calls: u64,
    pub speed_stream_calls: u64,
}

impl ModelCacheStats {
    /// Token-weighted output speed (tok/s) with 0.1 s decisecond precision.
    pub fn output_tps(&self) -> Option<f64> {
        if self.speed_gen_ds > 0 {
            Some(self.speed_output_tokens as f64 / (self.speed_gen_ds as f64 / 10.0))
        } else if self.speed_gen_secs > 0 {
            Some(self.speed_output_tokens as f64 / self.speed_gen_secs as f64)
        } else {
            None
        }
    }

    /// `true` when most speed samples for this model are streaming decode measurements (TTFT deducted).
    pub fn is_mostly_stream_decode(&self) -> bool {
        self.speed_calls > 0 && self.speed_stream_calls * 2 >= self.speed_calls
    }

    pub fn multi_turn_hit_rate(&self) -> Option<f64> {
        if self.multi_turn_calls == 0 || self.multi_turn_input == 0 {
            None
        } else {
            Some((self.multi_turn_cache_read as f64 / self.multi_turn_input as f64) * 100.0)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AggregatedStats {
    pub total: TokenCounts,
    pub by_day: BTreeMap<String, TokenCounts>,
    pub by_week: BTreeMap<String, TokenCounts>,
    pub week_active_days: HashMap<String, usize>,
    pub by_month: BTreeMap<String, TokenCounts>,
    pub by_hour: [TokenCounts; 24],
    pub by_model: BTreeMap<String, TokenCounts>,
    pub by_model_cache: HashMap<String, ModelCacheStats>,
    pub by_workspace: BTreeMap<String, (usize, TokenCounts)>,
    pub by_tool: BTreeMap<String, u64>,
    pub by_source: BTreeMap<SourceKind, (usize, TokenCounts)>,
    pub by_agent: BTreeMap<AgentFamily, (usize, TokenCounts)>,
    pub total_thinking_turns: u64,
    pub total_active_secs: u64,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ScanSnapshot {
    pub data_dir: PathBuf,
    pub data_dirs: Vec<(SourceKind, PathBuf)>,
    pub sessions: Vec<SessionInfo>,
    pub agg: AggregatedStats,
    pub statusline: Option<StatuslineSnapshot>,
    pub statusline_changed: bool,
    pub quota_providers: Vec<ProviderQuotaSnapshot>,
    pub budget: BudgetConfig,
    pub budget_changed: bool,
    pub budget_path: Option<PathBuf>,
    pub session_meta: HashMap<String, SessionUserMeta>,
    pub session_meta_changed: bool,
    pub session_meta_path: Option<PathBuf>,
    pub archived_sessions_count: usize,
    pub archive_enabled: bool,
    pub archive_path: Option<PathBuf>,
    pub model_rate_labels: HashMap<String, String>,
    pub pricing_rows: Vec<PricingTableRow>,
    pub pricing_path: Option<PathBuf>,
    pub custom_pricing_count: usize,
    pub pricing_changed: bool,
    pub skipped_empty: usize,
    pub skipped_lines: usize,
    pub files_cached: usize,
    pub files_reparsed: usize,
    pub scan_ms: f64,
    pub warning: Option<String>,
}

impl ScanSnapshot {
    /// Returns `true` if any scanned session or configured source belongs to a non-Antigravity agent.
    pub fn has_non_antigravity(&self) -> bool {
        self.sessions
            .iter()
            .any(|s| s.source.agent_family() != AgentFamily::Antigravity)
            || self
                .data_dirs
                .iter()
                .any(|(k, _)| k.agent_family() != AgentFamily::Antigravity)
    }

    /// Returns the most relevant active Antigravity model name for quota-bucket selection:
    /// prefers the freshest active local Antigravity session if it has newer activity than the
    /// statusline snapshot (e.g. swarm workers running while coordinator sleeps), otherwise falls
    /// back cleanly to `statusline.model_display`.
    pub fn active_antigravity_model_hint(&self) -> Option<&str> {
        let sl_captured = self.statusline.as_ref().map(|s| s.captured_at_utc);
        let sl_has_model = self
            .statusline
            .as_ref()
            .is_some_and(|s| QuotaFamily::from_model_name(&s.model_display) != QuotaFamily::Other);

        let mut best: Option<(bool, DateTime<Utc>, &str)> = None;
        for s in &self.sessions {
            if s.source.agent_family() != AgentFamily::Antigravity {
                continue;
            }
            let model = s
                .turns
                .last()
                .map(|t| t.model_str())
                .filter(|m| QuotaFamily::from_model_name(m) != QuotaFamily::Other)
                .unwrap_or_else(|| s.primary_model());
            if QuotaFamily::from_model_name(model) == QuotaFamily::Other {
                continue;
            }
            let ts = s
                .last_time
                .map(|t| t.with_timezone(&Utc))
                .or(s.last_file_mtime_utc);
            let Some(ts_utc) = ts else { continue };
            let key = (s.is_running_hint, ts_utc);
            if best.is_none_or(|(br, bt, _)| key > (br, bt)) {
                best = Some((s.is_running_hint, ts_utc, model));
            }
        }
        if let Some((running, ts_utc, model)) = best {
            if !sl_has_model
                || running
                || sl_captured.is_none_or(|cap| ts_utc > cap)
            {
                return Some(model);
            }
        }
        self.statusline
            .as_ref()
            .map(|s| s.model_display.as_str())
            .filter(|m| !m.is_empty())
    }

    /// Returns the preferred official quota provider matching the currently active (running or
    /// freshest) agent session, or `None` to fall back to freshest live official telemetry.
    pub fn preferred_quota_provider(&self) -> Option<QuotaProviderKind> {
        let mut best: Option<(bool, DateTime<Utc>, QuotaProviderKind)> = None;
        for s in &self.sessions {
            let kind = match s.source.agent_family() {
                AgentFamily::Antigravity => QuotaProviderKind::Antigravity,
                AgentFamily::Codex => QuotaProviderKind::Codex,
                AgentFamily::ClaudeCode => QuotaProviderKind::ClaudeCode,
                AgentFamily::GeminiCli => QuotaProviderKind::GeminiCli,
                AgentFamily::GrokBuild => continue,
            };
            if !self.quota_providers.iter().any(|p| p.provider == kind) {
                continue;
            }
            let Some(ts) = s
                .last_time
                .map(|t| t.with_timezone(&Utc))
                .or(s.last_file_mtime_utc)
            else {
                continue;
            };
            let key = (s.is_running_hint, ts);
            if best.is_none_or(|(br, bt, _)| key > (br, bt)) {
                best = Some((s.is_running_hint, ts, kind));
            }
        }
        best.map(|(_, _, k)| k)
    }

    /// Returns `true` if any official quota provider (Antigravity `/statusline`, Codex `rate_limits`,
    /// etc.) currently has active non-expired buckets.
    pub fn has_any_official_quota(&self, now_utc: DateTime<Utc>) -> bool {
        if self
            .quota_providers
            .iter()
            .any(|p| p.provenance(now_utc) != QuotaProvenance::LocalEstimate)
        {
            return true;
        }
        self.statusline
            .as_ref()
            .is_some_and(|s| s.provenance(now_utc) != QuotaProvenance::LocalEstimate)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateScope {
    Today,
    Days7,
    Days30,
    All,
    Custom,
}

impl DateScope {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => DateScope::Today,
            1 => DateScope::Days7,
            2 => DateScope::Days30,
            3 => DateScope::All,
            4 => DateScope::Custom,
            _ => DateScope::Today,
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            DateScope::Today => 0,
            DateScope::Days7 => 1,
            DateScope::Days30 => 2,
            DateScope::All => 3,
            DateScope::Custom => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSort {
    Recent,
    Cost,
    TotalTokens,
    FreshInput,
    Output,
    HitRateLow,
}

#[derive(Debug, Default, Clone)]
pub struct ScanHints {
    pub paths: Vec<PathBuf>,
    pub overflow: bool,
    pub has_companion_change: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanDelta {
    pub changed: bool,
    pub running_changed: bool,
    pub files_reparsed: usize,
}

/// Boxed incremental companion/expiry payload for [`ScanPatch::Incremental`] so the enum stays compact.
pub struct IncrementalScanPatch {
    pub expired_running: Vec<(AgentFamily, String)>,
    pub date_rolled_pricing: Option<(HashMap<String, String>, Vec<PricingTableRow>)>,
    pub statusline_changed: bool,
    pub statusline: Option<(Option<StatuslineSnapshot>, Vec<ProviderQuotaSnapshot>)>,
    pub budget_changed: bool,
    pub budget: Option<BudgetConfig>,
    pub session_meta_changed: bool,
    pub session_meta: Option<HashMap<String, SessionUserMeta>>,
    pub files_cached: usize,
    pub scan_ms: f64,
}

/// Detached scan result produced by a background worker thread so the Win32 UI thread
/// never blocks on transcript parsing or archive persistence while keeping `ScanSnapshot`
/// continuously available for painting.
pub enum ScanPatch {
    Full(Box<ScanSnapshot>),
    Idle {
        expired_running: Vec<(AgentFamily, String)>,
        scan_ms: f64,
    },
    Incremental(Box<IncrementalScanPatch>),
}

impl ScanPatch {
    pub fn apply_to(self, current: &mut ScanSnapshot) {
        match self {
            ScanPatch::Full(snap) => {
                *current = *snap;
            }
            ScanPatch::Idle {
                expired_running,
                scan_ms,
            } => {
                clear_expired_running_in_snapshot(current, &expired_running);
                current.files_reparsed = 0;
                current.scan_ms = scan_ms;
            }
            ScanPatch::Incremental(inc) => {
                let IncrementalScanPatch {
                    expired_running,
                    date_rolled_pricing,
                    statusline_changed,
                    statusline,
                    budget_changed,
                    budget,
                    session_meta_changed,
                    session_meta,
                    files_cached,
                    scan_ms,
                } = *inc;
                clear_expired_running_in_snapshot(current, &expired_running);
                if let Some((labels, rows)) = date_rolled_pricing {
                    current.model_rate_labels = labels;
                    current.pricing_rows = rows;
                }
                current.statusline_changed = statusline_changed;
                if let Some((sl, providers)) = statusline {
                    current.quota_providers = providers;
                    current.statusline = sl;
                }
                current.budget_changed = budget_changed;
                if let Some(b) = budget {
                    current.budget = b;
                }
                current.session_meta_changed = session_meta_changed;
                if let Some(sm) = session_meta {
                    current.session_meta = sm;
                }
                current.pricing_changed = false;
                current.files_cached = files_cached;
                current.files_reparsed = 0;
                current.scan_ms = scan_ms;
            }
        }
    }
}

fn clear_expired_running_in_snapshot(
    current: &mut ScanSnapshot,
    expired: &[(AgentFamily, String)],
) {
    if expired.is_empty() {
        return;
    }
    for (family, cid) in expired {
        for s in &mut current.sessions {
            if s.is_running_hint
                && s.source.agent_family() == *family
                && s.conversation_id == *cid
            {
                s.is_running_hint = false;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct CachedPricedSession {
    pricing_gen: u64,
    last_step_running: bool,
    summary: Option<Arc<SessionSummaryData>>,
    session: Arc<SessionInfo>,
}

#[derive(Debug, Default)]
struct AdapterScanCache {
    found_root: bool,
    skipped_empty: usize,
    skipped_lines: usize,
    files_cached: usize,
    sessions: HashMap<String, CachedPricedSession>,
}

#[derive(Debug, Clone)]
struct ActiveRunningEntry {
    family: AgentFamily,
    cid: String,
    last_step_running: bool,
    mtime_utc: Option<DateTime<Utc>>,
}

pub struct IncrementalScanner {
    sources: Vec<(SourceKind, PathBuf)>,
    adapters: Vec<Box<dyn SourceAdapter>>,
    adapter_caches: Vec<AdapterScanCache>,
    pricing: PricingCatalog,
    builtin_pricing: PricingCatalog,
    cost_calc_mode: CostCalcMode,
    pricing_gen: u64,
    pricing_dirty: bool,
    statusline: StatuslineReader,
    claude_statusline: ClaudeCodeQuotaProvider,
    budget: BudgetStore,
    budget_dirty: bool,
    archive: UsageArchive,
    archive_filter: SourceDiscoveryFilter,
    session_meta: SessionMetaStore,
    summary_only: bool,
    has_scanned: bool,
    has_persisted_archive: bool,
    last_archive_persist: Option<Instant>,
    last_full_sessions: Vec<Arc<SessionInfo>>,
    last_full_summaries: Vec<Option<Arc<SessionSummaryData>>>,
    last_agg: AggregatedStats,
    active_running: Vec<ActiveRunningEntry>,
    last_archived_count: usize,
    last_skipped_empty: usize,
    last_skipped_lines: usize,
    last_files_cached: usize,
    last_found_any_root: bool,
    last_warning: Option<String>,
    cached_model_rate_labels: HashMap<String, String>,
    cached_pricing_rows: Vec<PricingTableRow>,
    cached_pricing_date: Option<NaiveDate>,
}

impl Drop for IncrementalScanner {
    fn drop(&mut self) {
        self.flush_archive();
    }
}

impl IncrementalScanner {
    #[allow(dead_code)]
    pub fn new(data_dir: PathBuf) -> Self {
        Self::new_with_pricing(data_dir, PricingCatalog::default_override_path())
    }

    pub fn new_with_pricing(data_dir: PathBuf, pricing_override: Option<PathBuf>) -> Self {
        let kind = SourceKind::infer_from_path(&data_dir);
        Self::new_multi(
            vec![(kind, data_dir)],
            pricing_override,
            None,
            None,
            None,
            false,
        )
    }

    /// Creates a completely inert scanner for zero-disk `--demo` mode (touches zero host paths).
    pub fn new_demo() -> Self {
        Self {
            sources: vec![(SourceKind::Custom, PathBuf::from("(Demo Mode)"))],
            adapters: Vec::new(),
            adapter_caches: Vec::new(),
            pricing: PricingCatalog::new(None),
            builtin_pricing: PricingCatalog::new(None),
            cost_calc_mode: CostCalcMode::Auto,
            pricing_gen: 1,
            pricing_dirty: false,
            statusline: StatuslineReader::new(None),
            claude_statusline: ClaudeCodeQuotaProvider::new(None),
            budget: BudgetStore::new(None),
            budget_dirty: false,
            archive: UsageArchive::new(None, false),
            archive_filter: SourceDiscoveryFilter::All,
            session_meta: SessionMetaStore::new(None),
            summary_only: false,
            has_scanned: true,
            has_persisted_archive: false,
            last_archive_persist: None,
            last_full_sessions: Vec::new(),
            last_full_summaries: Vec::new(),
            last_agg: AggregatedStats::default(),
            active_running: Vec::new(),
            last_archived_count: 0,
            last_skipped_empty: 0,
            last_skipped_lines: 0,
            last_files_cached: 0,
            last_found_any_root: true,
            last_warning: None,
            cached_model_rate_labels: HashMap::new(),
            cached_pricing_rows: Vec::new(),
            cached_pricing_date: None,
        }
    }

    pub fn new_multi(
        sources: Vec<(SourceKind, PathBuf)>,
        pricing_override: Option<PathBuf>,
        statusline_path: Option<PathBuf>,
        budget_path: Option<PathBuf>,
        archive_path: Option<PathBuf>,
        archive_enabled: bool,
    ) -> Self {
        let sources = if sources.is_empty() {
            vec![(SourceKind::Cli, Self::default_data_dir())]
        } else {
            sources
        };
        let adapters: Vec<Box<dyn SourceAdapter>> = sources
            .iter()
            .map(|(kind, path)| build_adapter(*kind, path.clone()))
            .collect();
        let adapter_caches = (0..adapters.len())
            .map(|_| AdapterScanCache::default())
            .collect();
        Self {
            sources,
            adapters,
            adapter_caches,
            pricing: PricingCatalog::new(pricing_override),
            builtin_pricing: PricingCatalog::new(None),
            cost_calc_mode: CostCalcMode::Auto,
            pricing_gen: 1,
            pricing_dirty: false,
            statusline: StatuslineReader::new(statusline_path),
            claude_statusline: ClaudeCodeQuotaProvider::new(None),
            budget: BudgetStore::new(budget_path),
            budget_dirty: false,
            archive: UsageArchive::new(archive_path, archive_enabled),
            archive_filter: SourceDiscoveryFilter::All,
            session_meta: SessionMetaStore::new(None),
            summary_only: false,
            has_scanned: false,
            has_persisted_archive: false,
            last_archive_persist: None,
            last_full_sessions: Vec::new(),
            last_full_summaries: Vec::new(),
            last_agg: AggregatedStats::default(),
            active_running: Vec::new(),
            last_archived_count: 0,
            last_skipped_empty: 0,
            last_skipped_lines: 0,
            last_files_cached: 0,
            last_found_any_root: false,
            last_warning: None,
            cached_model_rate_labels: HashMap::new(),
            cached_pricing_rows: Vec::new(),
            cached_pricing_date: None,
        }
    }

    pub fn default_data_dir() -> PathBuf {
        default_antigravity_cli_dir()
    }

    /// Discovers all installed local Tier-1 pure-text agent directories (Antigravity + Claude Code + Codex + Gemini CLI).
    pub fn default_data_dirs() -> Vec<(SourceKind, PathBuf)> {
        discover_default_sources(&SourceDiscoveryFilter::All)
    }

    /// Discovers only Antigravity family directories (CLI, 2.0 App, IDE) — used by `agy-statusline.exe`.
    pub fn default_antigravity_dirs() -> Vec<(SourceKind, PathBuf)> {
        discover_antigravity_sources()
    }

    /// Discovers local Tier-1 agent directories matching `filter` (`All`, `AgyOnly`, or `Families(...)`).
    pub fn discover_data_dirs(filter: &SourceDiscoveryFilter) -> Vec<(SourceKind, PathBuf)> {
        discover_default_sources(filter)
    }

    #[allow(dead_code)]
    pub fn data_dir(&self) -> &Path {
        &self.sources[0].1
    }

    pub fn upsert_pricing_rule(&mut self, model: &str, rate: ModelRate) -> Result<(), String> {
        let res = self.pricing.upsert_custom_rule(model, rate);
        if res.is_ok() {
            self.pricing_dirty = true;
        }
        res
    }

    pub fn remove_pricing_rule(&mut self, model: &str) -> Result<bool, String> {
        let res = self.pricing.remove_custom_rule(model);
        if matches!(res, Ok(true)) {
            self.pricing_dirty = true;
        }
        res
    }

    pub fn save_budget(&mut self, cfg: BudgetConfig) -> Result<(), String> {
        let res = self.budget.save(cfg);
        if res.is_ok() {
            self.budget_dirty = true;
        }
        res
    }

    pub fn with_session_meta(mut self, session_meta_path: Option<PathBuf>) -> Self {
        self.session_meta = SessionMetaStore::new(session_meta_path);
        self
    }

    /// Attaches an optional companion `claude_statusline_state.json` path for Claude Code's
    /// zero-credential `/statusline` quota bridge (`QuotaProviderKind::ClaudeCode`).
    pub fn with_claude_statusline_path(mut self, path: Option<PathBuf>) -> Self {
        self.claude_statusline = ClaudeCodeQuotaProvider::new(path);
        self
    }

    /// Attaches an optional offline LiteLLM `model_prices_and_context_window.json` path.
    pub fn with_litellm_pricing_path(mut self, path: Option<PathBuf>) -> Self {
        self.pricing.set_litellm_path(path);
        self.pricing_gen = self.pricing_gen.wrapping_add(1);
        self.has_scanned = false;
        self
    }

    /// Configures how log-reported native costs vs local catalog pricing are resolved (`auto` / `calculate` / `display`).
    pub fn with_cost_calc_mode(mut self, mode: CostCalcMode) -> Self {
        self.cost_calc_mode = mode;
        self.archive.set_cost_calc_mode(mode);
        self.pricing_gen = self.pricing_gen.wrapping_add(1);
        self.has_scanned = false;
        self
    }

    pub fn with_archive_filter(mut self, filter: SourceDiscoveryFilter) -> Self {
        self.archive_filter = filter;
        self.has_scanned = false;
        self
    }

    /// Configures archive access as strictly read-only (reads backfill shards / legacy `archive.json`
    /// without ever writing, migrating, or deleting any files on disk). Used by CLI reports.
    pub fn with_archive_read_only(mut self, read_only: bool) -> Self {
        self.archive.set_read_only(read_only);
        self
    }

    pub fn toggle_session_pin(&mut self, cid: &str) -> Result<bool, String> {
        self.session_meta.toggle_pin(cid)
    }

    pub fn set_session_pinned(&mut self, cid: &str, pinned: bool) -> Result<bool, String> {
        self.session_meta.set_pinned(cid, pinned)
    }

    pub fn clear_session_meta(&mut self, cid: &str) -> Result<bool, String> {
        self.session_meta.clear_entry(cid)
    }

    pub fn reload_session_meta(&mut self) -> bool {
        self.session_meta.force_reload()
    }

    /// Enables lightweight `summary_only` pill mode (default `false`):
    /// streams transcripts without allocating historical `TurnRecord` arrays or `tool_names`
    /// slices, retaining at most the single latest turn (empty `tool_names`) for `latest_context()`
    /// plus compact per-session summary buckets (~200 B/session) and streaming raw-JSON pass-through
    /// `archive.json` persistence. Keeps `SessionInfo` and `ScanSnapshot` field layouts unchanged.
    pub fn set_summary_only(&mut self, enabled: bool) {
        if self.summary_only != enabled {
            self.summary_only = enabled;
            for adapter in &mut self.adapters {
                adapter.set_summary_only(enabled);
            }
            for cache in &mut self.adapter_caches {
                *cache = AdapterScanCache::default();
            }
            self.archive.set_summary_only(enabled);
            self.last_full_sessions.clear();
            self.last_full_summaries.clear();
            self.last_agg = AggregatedStats::default();
            self.active_running.clear();
            self.has_scanned = false;
            self.has_persisted_archive = false;
            self.last_archive_persist = None;
        }
    }

    pub fn is_summary_only(&self) -> bool {
        self.summary_only
    }

    /// Immediately persists any debounced archive changes to disk (with `sync_data`).
    pub fn flush_archive(&mut self) {
        let flushed = if self.summary_only {
            let scan_now_utc = Utc::now();
            let live_pairs: Vec<(&SessionInfo, Option<&SessionSummaryData>)> = self
                .last_full_sessions
                .iter()
                .zip(self.last_full_summaries.iter())
                .map(|(s, sum)| (s.as_ref(), sum.as_deref()))
                .collect();
            let live_lookup: HashMap<(AgentFamily, &str), &SessionInfo> = live_pairs
                .iter()
                .filter(|(s, _)| !s.is_archived)
                .map(|(s, _)| ((s.source.agent_family(), s.conversation_id.as_str()), *s))
                .collect();
            let adapters = &mut self.adapters;
            self.archive.flush_summary(&live_pairs, true, |fam, cid| {
                load_full_archived_session(adapters, &live_lookup, fam, cid, scan_now_utc)
            })
        } else {
            self.archive.flush(&self.last_full_sessions, true)
        };
        if flushed {
            self.last_archive_persist = Some(Instant::now());
            self.has_persisted_archive = true;
        }
    }

    /// Returns deduplicated whitelisted directories to monitor with `ReadDirectoryChangesW`.
    /// Never includes SQLite WAL directories (such as `~/.gemini/.../conversations/`).
    pub fn watched_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut push_unique = |p: PathBuf| {
            let key = if cfg!(windows) {
                p.to_string_lossy().to_ascii_lowercase()
            } else {
                p.to_string_lossy().into_owned()
            };
            if seen.insert(key) {
                dirs.push(p);
            }
        };
        for adapter in &self.adapters {
            for d in adapter.watched_dirs() {
                push_unique(d);
            }
        }
        for opt_path in [
            self.pricing.override_path(),
            self.pricing.litellm_path(),
            self.statusline.path(),
            self.claude_statusline.path(),
            self.budget.path(),
            self.session_meta.path(),
        ] {
            if let Some(parent) = opt_path.and_then(Path::parent) {
                if parent.is_dir() {
                    push_unique(parent.to_path_buf());
                }
            }
        }
        dirs
    }

    /// Zero-syscall O(active) check that clears expired `is_running_hint` badges in place.
    /// Returns `true` if any session's running status flipped `true -> false`.
    pub fn expire_running_hints_only(&mut self, current: &mut ScanSnapshot) -> bool {
        self.refresh_running_hints_in_place(Utc::now(), Some(current))
    }

    /// Targeted event-driven refresh driven by `ReadDirectoryChangesW` hints.
    /// - On `hints.overflow` or before initial scan: falls back cleanly to `scan_if_changed`.
    /// - On companion-only hints (`statusline_state.json`, `pricing.json`, `budget.json`,
    ///   `session_meta.json`): refreshes only companion configs in place (`< 0.1 ms`, 0 adapter calls).
    /// - On targeted agent paths: invokes `SourceAdapter::poll_hinted` so single-file appends only
    ///   stat & tail the 1 modified file instead of walking all 220+ sessions.
    pub fn scan_with_hints(&mut self, current: &mut ScanSnapshot, hints: &ScanHints) -> ScanDelta {
        let (delta, patch) = self.scan_with_hints_detached(hints);
        patch.apply_to(current);
        delta
    }

    /// Background-safe variant of `scan_with_hints` that computes a `ScanPatch` without borrowing
    /// the UI thread's `ScanSnapshot`.
    pub fn scan_with_hints_detached(&mut self, hints: &ScanHints) -> (ScanDelta, ScanPatch) {
        let started = Instant::now();
        let scan_now_utc = Utc::now();
        if !self.has_scanned || hints.overflow {
            return self.scan_if_changed_detached();
        }
        if !hints.has_companion_change
            && hints.paths.is_empty()
            && !self.pricing_dirty
            && !self.budget_dirty
        {
            self.maybe_flush_debounced_archive();
            let expired_running = self.refresh_running_hints_collect(scan_now_utc);
            let running_changed = !expired_running.is_empty();
            let scan_ms = started.elapsed().as_secs_f64() * 1000.0;
            return (
                ScanDelta {
                    changed: false,
                    running_changed,
                    files_reparsed: 0,
                },
                ScanPatch::Idle {
                    expired_running,
                    scan_ms,
                },
            );
        }

        let mut check_companion =
            hints.has_companion_change || self.pricing_dirty || self.budget_dirty;
        let mut per_adapter: Vec<Vec<PathBuf>> = vec![Vec::new(); self.adapters.len()];

        for p in &hints.paths {
            let is_companion = [
                self.pricing.override_path(),
                self.pricing.litellm_path(),
                self.statusline.path(),
                self.claude_statusline.path(),
                self.budget.path(),
                self.session_meta.path(),
            ]
            .into_iter()
            .flatten()
            .any(|cp| path_eq_platform(cp, p));
            if is_companion {
                check_companion = true;
                continue;
            }
            let mut matched_adapter = false;
            for (idx, adapter) in self.adapters.iter().enumerate() {
                if relative_components_under(adapter.root(), p).is_some() {
                    per_adapter[idx].push(p.clone());
                    matched_adapter = true;
                    break;
                }
            }
            if !matched_adapter {
                return self.scan_if_changed_detached();
            }
        }

        let (pricing_changed, statusline_changed, budget_changed, session_meta_changed) =
            if check_companion {
                let pc = self.pricing.refresh() || std::mem::take(&mut self.pricing_dirty);
                if pc {
                    self.pricing_gen = self.pricing_gen.wrapping_add(1);
                }
                let sc_agy = self.statusline.refresh();
                let sc_claude = self.claude_statusline.refresh();
                let sc = sc_agy || sc_claude;
                let bc = self.budget.refresh() || std::mem::take(&mut self.budget_dirty);
                let smc = self.session_meta.refresh();
                (pc, sc, bc, smc)
            } else {
                (false, false, false, false)
            };

        let mut any_adapter_changed = false;
        let mut files_reparsed = 0usize;
        let mut tz_cache: Option<LocalTzCache> = None;

        for idx in 0..self.adapters.len() {
            if !per_adapter[idx].is_empty() {
                let poll = self.adapters[idx]
                    .poll_hinted(&per_adapter[idx], scan_now_utc)
                    .unwrap_or_else(|| self.adapters[idx].poll_changes(scan_now_utc));
                let (changed, reparsed) =
                    self.apply_adapter_poll(idx, poll, pricing_changed, &mut tz_cache);
                if changed {
                    any_adapter_changed = true;
                }
                files_reparsed += reparsed;
            } else if pricing_changed {
                self.reprice_adapter_cache(idx, &mut tz_cache);
            }
        }

        let files_cached: usize = self.adapter_caches.iter().map(|c| c.files_cached).sum();
        self.last_files_cached = files_cached;

        if any_adapter_changed || pricing_changed {
            let prev_running: HashSet<(AgentFamily, String)> = self
                .active_running
                .iter()
                .map(|e| (e.family, e.cid.clone()))
                .collect();

            self.rebuild_sessions_and_agg(scan_now_utc);

            let new_running: HashSet<(AgentFamily, String)> = self
                .active_running
                .iter()
                .map(|e| (e.family, e.cid.clone()))
                .collect();
            let running_changed = prev_running != new_running;

            let snap = self.build_snapshot(
                started,
                pricing_changed,
                statusline_changed,
                budget_changed,
                session_meta_changed,
                files_reparsed,
            );
            return (
                ScanDelta {
                    changed: true,
                    running_changed,
                    files_reparsed,
                },
                ScanPatch::Full(Box::new(snap)),
            );
        }

        // Fast companion-only or unchanged-hint path: zero session/agg rebuilds!
        self.maybe_flush_debounced_archive();
        let expired_running = self.refresh_running_hints_collect(scan_now_utc);
        let running_changed = !expired_running.is_empty();

        let today_local = Local::now().date_naive();
        let date_rolled = self.cached_pricing_date != Some(today_local);
        let date_rolled_pricing = if date_rolled {
            self.refresh_pricing_tables(today_local);
            Some((
                self.cached_model_rate_labels.clone(),
                self.cached_pricing_rows.clone(),
            ))
        } else {
            None
        };

        let statusline = if statusline_changed {
            let sl = self.build_projected_statusline(scan_now_utc);
            let providers = self.build_provider_quotas(sl.as_ref(), scan_now_utc);
            Some((sl, providers))
        } else {
            None
        };
        let budget = budget_changed.then(|| self.budget.config());
        let session_meta = session_meta_changed.then(|| self.session_meta.entries().clone());
        let scan_ms = started.elapsed().as_secs_f64() * 1000.0;

        (
            ScanDelta {
                changed: statusline_changed || budget_changed || session_meta_changed || date_rolled,
                running_changed,
                files_reparsed: 0,
            },
            ScanPatch::Incremental(Box::new(IncrementalScanPatch {
                expired_running,
                date_rolled_pricing,
                statusline_changed,
                statusline,
                budget_changed,
                budget,
                session_meta_changed,
                session_meta,
                files_cached,
                scan_ms,
            })),
        )
    }

    /// Polls all sources incrementally and updates `current` in place when anything changed.
    /// When no files or configs changed, performs zero `SessionInfo` / `TurnRecord` / `AggregatedStats`
    /// allocations and only expires active `is_running_hint` badges or flushes a due debounced archive.
    pub fn scan_if_changed(&mut self, current: &mut ScanSnapshot) -> ScanDelta {
        let (delta, patch) = self.scan_if_changed_detached();
        patch.apply_to(current);
        delta
    }

    /// Background-safe variant of `scan_if_changed` that computes a `ScanPatch` without borrowing
    /// the UI thread's `ScanSnapshot`.
    pub fn scan_if_changed_detached(&mut self) -> (ScanDelta, ScanPatch) {
        let started = Instant::now();
        let scan_now_utc = Utc::now();
        if !self.has_scanned {
            let snap = self.scan();
            let reparsed = snap.files_reparsed;
            return (
                ScanDelta {
                    changed: true,
                    running_changed: true,
                    files_reparsed: reparsed,
                },
                ScanPatch::Full(Box::new(snap)),
            );
        }

        let pricing_changed = self.pricing.refresh() || std::mem::take(&mut self.pricing_dirty);
        if pricing_changed {
            self.pricing_gen = self.pricing_gen.wrapping_add(1);
        }
        let sc_agy = self.statusline.refresh();
        let sc_claude = self.claude_statusline.refresh();
        let statusline_changed = sc_agy || sc_claude;
        let budget_changed = self.budget.refresh() || std::mem::take(&mut self.budget_dirty);
        let session_meta_changed = self.session_meta.refresh();

        let (any_adapter_changed, files_reparsed, files_cached) =
            self.poll_adapters(scan_now_utc, pricing_changed);

        if any_adapter_changed || pricing_changed {
            let prev_running: HashSet<(AgentFamily, String)> = self
                .active_running
                .iter()
                .map(|e| (e.family, e.cid.clone()))
                .collect();

            self.rebuild_sessions_and_agg(scan_now_utc);

            let new_running: HashSet<(AgentFamily, String)> = self
                .active_running
                .iter()
                .map(|e| (e.family, e.cid.clone()))
                .collect();
            let running_changed = prev_running != new_running;

            let snap = self.build_snapshot(
                started,
                pricing_changed,
                statusline_changed,
                budget_changed,
                session_meta_changed,
                files_reparsed,
            );
            return (
                ScanDelta {
                    changed: true,
                    running_changed,
                    files_reparsed,
                },
                ScanPatch::Full(Box::new(snap)),
            );
        }

        // Fast idle path: zero adapter changes and zero pricing changes.
        self.maybe_flush_debounced_archive();
        let expired_running = self.refresh_running_hints_collect(scan_now_utc);
        let running_changed = !expired_running.is_empty();

        let today_local = Local::now().date_naive();
        let date_rolled = self.cached_pricing_date != Some(today_local);
        let date_rolled_pricing = if date_rolled {
            self.refresh_pricing_tables(today_local);
            Some((
                self.cached_model_rate_labels.clone(),
                self.cached_pricing_rows.clone(),
            ))
        } else {
            None
        };

        let statusline = if statusline_changed {
            let sl = self.build_projected_statusline(scan_now_utc);
            let providers = self.build_provider_quotas(sl.as_ref(), scan_now_utc);
            Some((sl, providers))
        } else {
            None
        };
        let budget = budget_changed.then(|| self.budget.config());
        let session_meta = session_meta_changed.then(|| self.session_meta.entries().clone());
        let scan_ms = started.elapsed().as_secs_f64() * 1000.0;

        (
            ScanDelta {
                changed: statusline_changed || budget_changed || session_meta_changed || date_rolled,
                running_changed,
                files_reparsed: 0,
            },
            ScanPatch::Incremental(Box::new(IncrementalScanPatch {
                expired_running,
                date_rolled_pricing,
                statusline_changed,
                statusline,
                budget_changed,
                budget,
                session_meta_changed,
                session_meta,
                files_cached,
                scan_ms,
            })),
        )
    }

    pub fn scan(&mut self) -> ScanSnapshot {
        let started = Instant::now();
        let scan_now_utc = Utc::now();
        let pricing_changed = self.pricing.refresh() || std::mem::take(&mut self.pricing_dirty);
        if pricing_changed {
            self.pricing_gen = self.pricing_gen.wrapping_add(1);
        }
        let sc_agy = self.statusline.refresh();
        let sc_claude = self.claude_statusline.refresh();
        let statusline_changed = sc_agy || sc_claude;
        let budget_changed = self.budget.refresh() || std::mem::take(&mut self.budget_dirty);
        let session_meta_changed = self.session_meta.refresh();

        let (any_adapter_changed, files_reparsed, _files_cached) =
            self.poll_adapters(scan_now_utc, pricing_changed);

        if !self.has_scanned || any_adapter_changed || pricing_changed {
            self.rebuild_sessions_and_agg(scan_now_utc);
        } else {
            self.maybe_flush_debounced_archive();
            self.refresh_running_hints_in_place(scan_now_utc, None);
            let today_local = Local::now().date_naive();
            if self.cached_pricing_date != Some(today_local) {
                self.refresh_pricing_tables(today_local);
            }
        }

        self.build_snapshot(
            started,
            pricing_changed,
            statusline_changed,
            budget_changed,
            session_meta_changed,
            files_reparsed,
        )
    }

    fn reprice_adapter_cache(&mut self, idx: usize, tz_cache: &mut Option<LocalTzCache>) {
        if self.adapter_caches[idx].sessions.is_empty() {
            return;
        }
        let tz = tz_cache.get_or_insert_with(LocalTzCache::new);
        let pricing_gen = self.pricing_gen;
        let cost_mode = self.cost_calc_mode;
        for (cid, cached) in self.adapter_caches[idx].sessions.iter_mut() {
            if cached.pricing_gen != pricing_gen {
                if let Some(ref sum) = cached.summary {
                    let sess = Arc::make_mut(&mut cached.session);
                    reprice_session_summary(sess, sum, &self.pricing, cost_mode, tz);
                    cached.pricing_gen = pricing_gen;
                } else {
                    let old_turns = Arc::clone(&cached.session.turns);
                    let sess = Arc::make_mut(&mut cached.session);
                    reprice_session_info(sess, &self.pricing, cost_mode, tz);
                    cached.pricing_gen = pricing_gen;
                    self.adapters[idx].adopt_priced_turns(cid, &old_turns, &sess.turns);
                }
            }
        }
    }

    fn apply_adapter_poll(
        &mut self,
        idx: usize,
        poll: AdapterPoll,
        pricing_changed: bool,
        tz_cache: &mut Option<LocalTzCache>,
    ) -> (bool, usize) {
        let summary_only = self.summary_only;
        let cost_mode = self.cost_calc_mode;
        match poll {
            AdapterPoll::Unchanged {
                found_root,
                files_cached,
                skipped_empty,
                skipped_lines,
            } => {
                {
                    let cache = &mut self.adapter_caches[idx];
                    cache.found_root = found_root;
                    cache.files_cached = files_cached;
                    cache.skipped_empty = skipped_empty;
                    cache.skipped_lines = skipped_lines;
                }
                if pricing_changed {
                    self.reprice_adapter_cache(idx, tz_cache);
                }
                (false, 0)
            }
            AdapterPoll::Delta {
                updated_sessions,
                removed_cids,
                files_cached,
                files_reparsed,
                skipped_empty,
                skipped_lines,
            } => {
                let tz = tz_cache.get_or_insert_with(LocalTzCache::new);
                let pricing_gen = self.pricing_gen;
                let mut touched_cids: HashSet<String> =
                    HashSet::with_capacity(updated_sessions.len());

                for cid in removed_cids {
                    self.adapter_caches[idx].sessions.remove(&cid);
                }
                for mut parsed in updated_sessions {
                    let cid = parsed.conversation_id.clone();
                    let empty = parsed
                        .summary
                        .as_ref()
                        .map_or(parsed.turns.is_empty(), |s| s.turns_count == 0);
                    if empty {
                        self.adapter_caches[idx].sessions.remove(&cid);
                        continue;
                    }
                    touched_cids.insert(cid.clone());
                    let reuse = self.adapter_caches[idx].sessions.get(&cid).is_some_and(|prev| {
                        prev.pricing_gen == pricing_gen
                            && Arc::ptr_eq(&prev.session.turns, &parsed.turns)
                            && Arc::ptr_eq(&prev.session.tool_pool, &parsed.tool_pool)
                            && prev.summary.is_some() == summary_only
                    });
                    if reuse {
                        if let Some(prev) = self.adapter_caches[idx].sessions.get_mut(&cid) {
                            let s = Arc::make_mut(&mut prev.session);
                            s.title = parsed.title;
                            s.workspace = parsed.workspace;
                            s.source = parsed.source;
                            s.is_subagent = parsed.is_subagent;
                            s.parent_id = parsed.parent_id;
                            s.parent_title = parsed.parent_title;
                            s.last_file_mtime_utc = parsed.last_file_mtime_utc;
                            s.is_running_hint = parsed.is_running_hint;
                            prev.last_step_running = parsed.last_step_running;
                        }
                    } else if summary_only {
                        let sum = parsed.summary.take().unwrap_or_else(|| {
                            let s = Arc::new(SessionSummaryData::from_turns(&parsed.turns, tz));
                            parsed.turns = retain_latest_turn_for_summary(&parsed.turns);
                            parsed.tool_pool = Arc::from([]);
                            s
                        });
                        let released =
                            self.adapters[idx].release_turns_for_pricing(&cid, &parsed.turns);
                        let old_turns = (!released).then(|| Arc::clone(&parsed.turns));
                        let last_step_running = parsed.last_step_running;
                        let sess = build_priced_session_summary(parsed, &sum, &self.pricing, cost_mode, tz);
                        if released {
                            self.adapters[idx].restore_priced_turns(&cid, &sess.turns);
                        } else if let Some(old) = old_turns {
                            self.adapters[idx].adopt_priced_turns(&cid, &old, &sess.turns);
                        }
                        self.adapter_caches[idx].sessions.insert(
                            cid,
                            CachedPricedSession {
                                pricing_gen,
                                last_step_running,
                                summary: Some(sum),
                                session: Arc::new(sess),
                            },
                        );
                    } else {
                        let released =
                            self.adapters[idx].release_turns_for_pricing(&cid, &parsed.turns);
                        let old_turns = (!released).then(|| Arc::clone(&parsed.turns));
                        let last_step_running = parsed.last_step_running;
                        let sess = build_priced_session(parsed, &self.pricing, cost_mode, tz);
                        // Hand single shared priced Arc<[TurnRecord]> back to adapter immediately.
                        if released {
                            self.adapters[idx].restore_priced_turns(&cid, &sess.turns);
                        } else if let Some(old) = old_turns {
                            self.adapters[idx].adopt_priced_turns(&cid, &old, &sess.turns);
                        }
                        self.adapter_caches[idx].sessions.insert(
                            cid,
                            CachedPricedSession {
                                pricing_gen,
                                last_step_running,
                                summary: None,
                                session: Arc::new(sess),
                            },
                        );
                    }
                }
                if pricing_changed {
                    for (cid, cached) in self.adapter_caches[idx].sessions.iter_mut() {
                        if !touched_cids.contains(cid) && cached.pricing_gen != pricing_gen {
                            if let Some(ref sum) = cached.summary {
                                let sess = Arc::make_mut(&mut cached.session);
                                reprice_session_summary(sess, sum, &self.pricing, cost_mode, tz);
                                cached.pricing_gen = pricing_gen;
                            } else {
                                let old_turns = Arc::clone(&cached.session.turns);
                                let sess = Arc::make_mut(&mut cached.session);
                                reprice_session_info(sess, &self.pricing, cost_mode, tz);
                                cached.pricing_gen = pricing_gen;
                                self.adapters[idx].adopt_priced_turns(cid, &old_turns, &sess.turns);
                            }
                        }
                    }
                }
                let cache = &mut self.adapter_caches[idx];
                cache.found_root = true;
                cache.files_cached = files_cached;
                cache.skipped_empty = skipped_empty;
                cache.skipped_lines = skipped_lines;
                (true, files_reparsed)
            }
            AdapterPoll::Changed(res) => {
                let tz = tz_cache.get_or_insert_with(LocalTzCache::new);
                let pricing_gen = self.pricing_gen;
                let mut prev_map = std::mem::take(&mut self.adapter_caches[idx].sessions);
                let mut next_map: HashMap<String, CachedPricedSession> =
                    HashMap::with_capacity(res.sessions.len());
                let mut extra_empty = 0usize;

                for mut parsed in res.sessions {
                    let empty = parsed
                        .summary
                        .as_ref()
                        .map_or(parsed.turns.is_empty(), |s| s.turns_count == 0);
                    if empty {
                        extra_empty += 1;
                        continue;
                    }
                    let cid = parsed.conversation_id.clone();
                    let priced_entry = match prev_map.remove(&cid) {
                        Some(mut prev)
                            if prev.pricing_gen == pricing_gen
                                && Arc::ptr_eq(&prev.session.turns, &parsed.turns)
                                && Arc::ptr_eq(&prev.session.tool_pool, &parsed.tool_pool)
                                && prev.summary.is_some() == summary_only =>
                        {
                            // Turns and pricing unchanged: update metadata only, zero turn clones!
                            let s = Arc::make_mut(&mut prev.session);
                            s.title = parsed.title;
                            s.workspace = parsed.workspace;
                            s.source = parsed.source;
                            s.is_subagent = parsed.is_subagent;
                            s.parent_id = parsed.parent_id;
                            s.parent_title = parsed.parent_title;
                            s.last_file_mtime_utc = parsed.last_file_mtime_utc;
                            s.is_running_hint = parsed.is_running_hint;
                            prev.last_step_running = parsed.last_step_running;
                            prev
                        }
                        _ if summary_only => {
                            let sum = parsed.summary.take().unwrap_or_else(|| {
                                let s = Arc::new(SessionSummaryData::from_turns(&parsed.turns, tz));
                                parsed.turns = retain_latest_turn_for_summary(&parsed.turns);
                                parsed.tool_pool = Arc::from([]);
                                s
                            });
                            let released =
                                self.adapters[idx].release_turns_for_pricing(&cid, &parsed.turns);
                            let old_turns = (!released).then(|| Arc::clone(&parsed.turns));
                            let last_step_running = parsed.last_step_running;
                            let sess =
                                build_priced_session_summary(parsed, &sum, &self.pricing, cost_mode, tz);
                            if released {
                                self.adapters[idx].restore_priced_turns(&cid, &sess.turns);
                            } else if let Some(old) = old_turns {
                                self.adapters[idx].adopt_priced_turns(&cid, &old, &sess.turns);
                            }
                            CachedPricedSession {
                                pricing_gen,
                                last_step_running,
                                summary: Some(sum),
                                session: Arc::new(sess),
                            }
                        }
                        _ => {
                            let released =
                                self.adapters[idx].release_turns_for_pricing(&cid, &parsed.turns);
                            let old_turns = (!released).then(|| Arc::clone(&parsed.turns));
                            let last_step_running = parsed.last_step_running;
                            let sess = build_priced_session(parsed, &self.pricing, cost_mode, tz);
                            // Adopt priced Arc<[TurnRecord]> back into adapter so zero duplicate
                            // unpriced turn buffers remain in RAM (~4.5 MiB saved!).
                            if released {
                                self.adapters[idx].restore_priced_turns(&cid, &sess.turns);
                            } else if let Some(old) = old_turns {
                                self.adapters[idx].adopt_priced_turns(&cid, &old, &sess.turns);
                            }
                            CachedPricedSession {
                                pricing_gen,
                                last_step_running,
                                summary: None,
                                session: Arc::new(sess),
                            }
                        }
                    };

                    let replace = match next_map.get(&cid) {
                        None => true,
                        Some(existing) => {
                            priced_entry.session.counts.calls > existing.session.counts.calls
                                || (priced_entry.session.counts.calls
                                    == existing.session.counts.calls
                                    && priced_entry.session.last_time
                                        > existing.session.last_time)
                        }
                    };
                    if replace {
                        next_map.insert(cid, priced_entry);
                    }
                }

                next_map.shrink_to_fit();
                let cache = &mut self.adapter_caches[idx];
                cache.found_root = res.found_root;
                cache.skipped_empty = res.skipped_empty + extra_empty;
                cache.skipped_lines = res.skipped_lines;
                cache.files_cached = res.files_cached;
                cache.sessions = next_map;
                (true, res.files_reparsed)
            }
        }
    }

    fn poll_adapters(
        &mut self,
        scan_now_utc: DateTime<Utc>,
        pricing_changed: bool,
    ) -> (bool, usize, usize) {
        let mut any_changed = false;
        let mut total_reparsed = 0usize;
        let mut tz_cache: Option<LocalTzCache> = None;

        let polls: Vec<AdapterPoll> = if self.adapters.len() > 1 {
            std::thread::scope(|scope| {
                let handles: Vec<_> = self
                    .adapters
                    .iter_mut()
                    .map(|adapter| scope.spawn(move || adapter.poll_changes(scan_now_utc)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or(AdapterPoll::Unchanged {
                            found_root: false,
                            files_cached: 0,
                            skipped_empty: 0,
                            skipped_lines: 0,
                        })
                    })
                    .collect()
            })
        } else {
            self.adapters
                .iter_mut()
                .map(|adapter| adapter.poll_changes(scan_now_utc))
                .collect()
        };

        for (idx, poll) in polls.into_iter().enumerate() {
            let (changed, reparsed) =
                self.apply_adapter_poll(idx, poll, pricing_changed, &mut tz_cache);
            if changed {
                any_changed = true;
            }
            total_reparsed += reparsed;
        }

        let total_cached: usize = self.adapter_caches.iter().map(|c| c.files_cached).sum();
        self.last_files_cached = total_cached;
        (any_changed, total_reparsed, total_cached)
    }

    fn rebuild_sessions_and_agg(&mut self, scan_now_utc: DateTime<Utc>) {
        let mut sessions_by_key: HashMap<
            (AgentFamily, String),
            (Arc<SessionInfo>, Option<Arc<SessionSummaryData>>, bool),
        > = HashMap::new();
        let mut skipped_empty = 0usize;
        let mut skipped_lines = 0usize;
        let mut files_cached = 0usize;
        let mut found_any_root = false;

        for cache in &self.adapter_caches {
            if cache.found_root {
                found_any_root = true;
            }
            skipped_empty += cache.skipped_empty;
            skipped_lines += cache.skipped_lines;
            files_cached += cache.files_cached;

            for cached in cache.sessions.values() {
                let mut sess = Arc::clone(&cached.session);
                // Keep running hint accurate even for unchanged adapters whose files aged out.
                if sess.is_running_hint {
                    let still = compute_running_hint(
                        cached.last_step_running,
                        sess.last_file_mtime_utc,
                        scan_now_utc,
                    );
                    if !still {
                        Arc::make_mut(&mut sess).is_running_hint = false;
                    }
                }
                let family = sess.source.agent_family();
                let key = (family, sess.conversation_id.clone());
                let replace = match sessions_by_key.get(&key) {
                    None => true,
                    Some((prev, _, _)) => {
                        sess.counts.calls > prev.counts.calls
                            || (sess.counts.calls == prev.counts.calls
                                && sess.last_time > prev.last_time)
                    }
                };
                if replace {
                    sessions_by_key.insert(
                        key,
                        (sess, cached.summary.clone(), cached.last_step_running),
                    );
                }
            }
        }

        let mut live_pairs: Vec<(Arc<SessionInfo>, Option<Arc<SessionSummaryData>>)> =
            Vec::with_capacity(sessions_by_key.len());
        let mut active_running: Vec<ActiveRunningEntry> = Vec::new();
        for ((family, cid), (sess, summary, last_step_running)) in sessions_by_key {
            if sess.is_running_hint {
                active_running.push(ActiveRunningEntry {
                    family,
                    cid,
                    last_step_running,
                    mtime_utc: sess.last_file_mtime_utc,
                });
            }
            live_pairs.push((sess, summary));
        }

        // Link subagent sessions to their parent within the SAME AgentFamily so they inherit
        // workspace and parent title without ever cross-linking across different agents.
        if live_pairs.iter().any(|(s, _)| s.is_subagent) {
            let parent_lookup: HashMap<(AgentFamily, String), (String, String)> = live_pairs
                .iter()
                .map(|(s, _)| {
                    (
                        (s.source.agent_family(), s.conversation_id.clone()),
                        (s.title.clone(), s.workspace.clone()),
                    )
                })
                .collect();
            for (sess_arc, _) in &mut live_pairs {
                if !sess_arc.is_subagent {
                    continue;
                }
                let Some(pid) = sess_arc.parent_id.clone() else { continue };
                let family = sess_arc.source.agent_family();
                let resolved = if let Some((ptitle, pws)) = parent_lookup.get(&(family, pid.clone()))
                {
                    Some((ptitle.clone(), pws.clone()))
                } else {
                    let mut found = None;
                    for adapter in &mut self.adapters {
                        if adapter.kind().agent_family() != family {
                            continue;
                        }
                        if let Some(hint) = adapter.lookup_session_hint(&pid) {
                            found = Some(hint);
                            break;
                        }
                    }
                    found
                };
                if let Some((ptitle, pws)) = resolved {
                    let need_pt = !ptitle.is_empty() && sess_arc.parent_title.is_empty();
                    let need_ws = (sess_arc.workspace.is_empty()
                        || sess_arc.workspace == "(未知工作区)"
                        || sess_arc.workspace == "(unknown)")
                        && !pws.is_empty()
                        && pws != "(未知工作区)"
                        && pws != "(unknown)";
                    let need_title = (sess_arc.title == "(子会话)"
                        || sess_arc.title == "(未命名会话)")
                        && !ptitle.is_empty();
                    if need_pt || need_ws || need_title {
                        let s = Arc::make_mut(sess_arc);
                        if need_pt {
                            s.parent_title = ptitle.clone();
                        }
                        if need_ws {
                            s.workspace = pws;
                        }
                        if need_title {
                            s.title = format!("子任务 · {}", ptitle);
                        }
                    }
                }
            }
        }

        // If any previously-live session disappeared from disk while debounced archive changes
        // were pending in memory, flush the previous live set first so zero turns are lost.
        let any_vanished = if self.last_full_sessions.iter().any(|s| !s.is_archived) {
            let new_keys: HashSet<(AgentFamily, &str)> = live_pairs
                .iter()
                .map(|(s, _)| (s.source.agent_family(), s.conversation_id.as_str()))
                .collect();
            self.last_full_sessions
                .iter()
                .filter(|old| !old.is_archived)
                .any(|old| !new_keys.contains(&(old.source.agent_family(), old.conversation_id.as_str())))
        } else {
            false
        };
        if any_vanished && self.archive.is_dirty() {
            let flushed = if self.summary_only {
                let prev_pairs: Vec<(&SessionInfo, Option<&SessionSummaryData>)> = self
                    .last_full_sessions
                    .iter()
                    .zip(self.last_full_summaries.iter())
                    .map(|(s, sum)| (s.as_ref(), sum.as_deref()))
                    .collect();
                let prev_lookup: HashMap<(AgentFamily, &str), &SessionInfo> = prev_pairs
                    .iter()
                    .filter(|(s, _)| !s.is_archived)
                    .map(|(s, _)| ((s.source.agent_family(), s.conversation_id.as_str()), *s))
                    .collect();
                let adapters = &mut self.adapters;
                self.archive.flush_summary(&prev_pairs, false, |fam, cid| {
                    load_full_archived_session(adapters, &prev_lookup, fam, cid, scan_now_utc)
                })
            } else {
                self.archive.flush(&self.last_full_sessions, false)
            };
            if flushed {
                self.last_archive_persist = Some(Instant::now());
                self.has_persisted_archive = true;
            }
        }

        // Debounce periodic archive writes to 120s; persist immediately on first dirty scan or removal.
        let allow_persist = !self.has_persisted_archive
            || any_vanished
            || self
                .last_archive_persist
                .map(|t| t.elapsed() >= ARCHIVE_PERSIST_DEBOUNCE)
                .unwrap_or(true);

        let was_dirty_before = self.archive.is_dirty();
        let archived_sessions_count: usize;
        let mut combined_pairs: Vec<(Arc<SessionInfo>, Option<Arc<SessionSummaryData>>)> =
            live_pairs;

        if self.summary_only {
            let live_refs: Vec<(&SessionInfo, Option<&SessionSummaryData>)> = combined_pairs
                .iter()
                .map(|(s, sum)| (s.as_ref(), sum.as_deref()))
                .collect();
            let live_lookup: HashMap<(AgentFamily, &str), &SessionInfo> = live_refs
                .iter()
                .filter(|(s, _)| !s.is_archived)
                .map(|(s, _)| ((s.source.agent_family(), s.conversation_id.as_str()), *s))
                .collect();
            let adapters = &mut self.adapters;
            let archived_backfill = self.archive.sync_and_backfill_summary(
                &live_refs,
                &self.pricing,
                self.pricing_gen,
                allow_persist,
                false,
                &self.archive_filter,
                |fam, cid| {
                    load_full_archived_session(adapters, &live_lookup, fam, cid, scan_now_utc)
                },
            );
            archived_sessions_count = archived_backfill.len();
            for (s, sum) in archived_backfill {
                combined_pairs.push((Arc::new(s), Some(sum)));
            }
        } else {
            let live_arcs: Vec<Arc<SessionInfo>> =
                combined_pairs.iter().map(|(s, _)| Arc::clone(s)).collect();
            let archived_backfill = self.archive.sync_and_backfill_cached(
                &live_arcs,
                &self.pricing,
                self.pricing_gen,
                allow_persist,
                false,
                &self.archive_filter,
            );
            archived_sessions_count = archived_backfill.len();
            for s in archived_backfill {
                combined_pairs.push((Arc::new(s), None));
            }
        }

        if allow_persist
            && (was_dirty_before || !self.has_persisted_archive)
            && !self.archive.is_dirty()
        {
            self.last_archive_persist = Some(Instant::now());
            self.has_persisted_archive = true;
        }

        combined_pairs.sort_by(|a, b| b.0.last_time.cmp(&a.0.last_time));

        let mut sessions: Vec<Arc<SessionInfo>> = Vec::with_capacity(combined_pairs.len());
        let mut summaries: Vec<Option<Arc<SessionSummaryData>>> = if self.summary_only {
            Vec::with_capacity(combined_pairs.len())
        } else {
            Vec::new()
        };
        for (s, sum) in combined_pairs {
            sessions.push(s);
            if self.summary_only {
                summaries.push(sum);
            }
        }

        let agg = if self.summary_only {
            aggregate_sessions_summary(&sessions, &summaries, &self.pricing, self.cost_calc_mode)
        } else {
            aggregate_sessions_iter(sessions.iter().map(Arc::as_ref))
        };

        let warning = if !found_any_root && archived_sessions_count == 0 {
            if self.sources.len() == 1
                && self.sources[0].0.agent_family() == AgentFamily::Antigravity
            {
                Some(format!(
                    "未找到目录: {}",
                    self.sources[0].1.join("brain").display()
                ))
            } else {
                Some(format!(
                    "未找到可用的本地日志目录（已检查 {} 个来源）",
                    self.sources.len()
                ))
            }
        } else if skipped_lines > 0 {
            Some(format!(
                "已跳过 {skipped_lines} 行未写完/异常 JSONL（活跃写入时属正常现象）"
            ))
        } else {
            None
        };

        self.last_full_sessions = sessions;
        self.last_full_summaries = summaries;
        self.last_agg = agg;
        self.active_running = active_running;
        self.last_archived_count = archived_sessions_count;
        self.last_skipped_empty = skipped_empty;
        self.last_skipped_lines = skipped_lines;
        self.last_files_cached = files_cached;
        self.last_found_any_root = found_any_root;
        self.last_warning = warning;
        self.has_scanned = true;

        let today_local = Local::now().date_naive();
        self.refresh_pricing_tables(today_local);
    }

    fn refresh_pricing_tables(&mut self, today_local: NaiveDate) {
        let mut model_rate_labels = HashMap::new();
        let mut observed_ranked: Vec<(String, u64)> = self
            .last_agg
            .by_model
            .iter()
            .filter(|(name, _)| !is_compaction_model(name) && name.as_str() != "unknown")
            .map(|(name, c)| (name.clone(), c.total_tokens()))
            .collect();
        observed_ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let observed_names: Vec<String> = observed_ranked.into_iter().map(|(n, _)| n).collect();
        for name in self.last_agg.by_model.keys() {
            if let Some(lbl) = self.pricing.rate_label(name, Some(today_local)) {
                model_rate_labels.insert(name.clone(), lbl);
            }
        }
        self.cached_pricing_rows = self.pricing.build_table(&observed_names, today_local);
        self.cached_model_rate_labels = model_rate_labels;
        self.cached_pricing_date = Some(today_local);
    }

    fn maybe_flush_debounced_archive(&mut self) {
        if self.archive.is_dirty()
            && self
                .last_archive_persist
                .map(|t| t.elapsed() >= ARCHIVE_PERSIST_DEBOUNCE)
                .unwrap_or(true)
        {
            let flushed = if self.summary_only {
                let scan_now_utc = Utc::now();
                let live_pairs: Vec<(&SessionInfo, Option<&SessionSummaryData>)> = self
                    .last_full_sessions
                    .iter()
                    .zip(self.last_full_summaries.iter())
                    .map(|(s, sum)| (s.as_ref(), sum.as_deref()))
                    .collect();
                let live_lookup: HashMap<(AgentFamily, &str), &SessionInfo> = live_pairs
                    .iter()
                    .filter(|(s, _)| !s.is_archived)
                    .map(|(s, _)| ((s.source.agent_family(), s.conversation_id.as_str()), *s))
                    .collect();
                let adapters = &mut self.adapters;
                self.archive.flush_summary(&live_pairs, false, |fam, cid| {
                    load_full_archived_session(adapters, &live_lookup, fam, cid, scan_now_utc)
                })
            } else {
                self.archive.flush(&self.last_full_sessions, false)
            };
            if flushed {
                self.last_archive_persist = Some(Instant::now());
                self.has_persisted_archive = true;
            }
        }
    }

    fn refresh_running_hints_collect(
        &mut self,
        scan_now_utc: DateTime<Utc>,
    ) -> Vec<(AgentFamily, String)> {
        if self.active_running.is_empty() {
            return Vec::new();
        }
        let mut expired: Vec<(AgentFamily, String)> = Vec::new();
        self.active_running.retain(|entry| {
            let still_running =
                compute_running_hint(entry.last_step_running, entry.mtime_utc, scan_now_utc);
            if !still_running {
                expired.push((entry.family, entry.cid.clone()));
            }
            still_running
        });
        if expired.is_empty() {
            return expired;
        }
        for (family, cid) in &expired {
            for s in &mut self.last_full_sessions {
                if s.is_running_hint
                    && s.source.agent_family() == *family
                    && s.conversation_id == *cid
                {
                    Arc::make_mut(s).is_running_hint = false;
                }
            }
        }
        expired
    }

    fn refresh_running_hints_in_place(
        &mut self,
        scan_now_utc: DateTime<Utc>,
        current: Option<&mut ScanSnapshot>,
    ) -> bool {
        let expired = self.refresh_running_hints_collect(scan_now_utc);
        if expired.is_empty() {
            return false;
        }
        if let Some(snap) = current {
            clear_expired_running_in_snapshot(snap, &expired);
        }
        true
    }

    /// Computes cumulative local Antigravity canonical burn units (builtin rates, ignoring user
    /// `pricing.json` overrides) for `fam` across all local calendar dates `d >= anchor_day_key`.
    /// Works in O(recent sessions) with zero extra RAM in both `summary_only` pill mode and full mode.
    fn compute_antigravity_family_burn_from_date(
        &self,
        anchor_day_key: &str,
        fam: QuotaFamily,
    ) -> Option<f64> {
        if fam == QuotaFamily::Other {
            return None;
        }
        let anchor_day = NaiveDate::parse_from_str(anchor_day_key, "%Y-%m-%d").ok()?;
        let cutoff_day = anchor_day.pred_opt().unwrap_or(anchor_day);
        let mut tz_cache: Option<LocalTzCache> = None;
        let mut total = 0.0_f64;

        for (idx, sess_arc) in self.last_full_sessions.iter().enumerate() {
            let s = sess_arc.as_ref();
            if s.source.agent_family() != AgentFamily::Antigravity {
                continue;
            }
            if s.last_time.is_some_and(|dt| dt.date_naive() < cutoff_day) {
                continue;
            }
            if let Some(sum) = self
                .last_full_summaries
                .get(idx)
                .and_then(|opt| opt.as_deref())
            {
                for b in sum.buckets.iter() {
                    if !b.local_date.is_some_and(|d| d >= anchor_day) {
                        continue;
                    }
                    let b_fam = {
                        let f = QuotaFamily::from_model_name(&b.price_model);
                        if f != QuotaFamily::Other {
                            f
                        } else {
                            QuotaFamily::from_model_name(&b.model)
                        }
                    };
                    if b_fam == fam {
                        total += b.price(&self.builtin_pricing).total_usd();
                    }
                }
                continue;
            }

            let fallback_model = dominant_real_model(&s.turns);
            let mut last_real_model: Option<StrId> = None;
            let tz = tz_cache.get_or_insert_with(LocalTzCache::new);
            for t in s.turns.iter() {
                let mid = t.model_id();
                let ms = mid.as_str();
                let eff_model: &str =
                    if !t.is_checkpoint() && !is_compaction_model(ms) && ms != "unknown" {
                        last_real_model = Some(mid);
                        ms
                    } else if !is_compaction_model(ms) && ms != "unknown" {
                        ms
                    } else if let Some(prev) = last_real_model {
                        prev.as_str()
                    } else {
                        fallback_model.map(StrId::as_str).unwrap_or(ms)
                    };
                let local_date = t.timestamp_utc().map(|u| tz.to_local(u).date_naive());
                if local_date.is_some_and(|d| d >= anchor_day)
                    && QuotaFamily::from_model_name(eff_model) == fam
                {
                    total += price_turn_record_with_mode(
                        &self.builtin_pricing,
                        CostCalcMode::Calculate,
                        eff_model,
                        t,
                        local_date,
                    )
                    .total_usd();
                }
            }
        }
        Some(total)
    }

    fn build_projected_statusline(&self, now_utc: DateTime<Utc>) -> Option<StatuslineSnapshot> {
        let mut sl = self.statusline.snapshot()?.clone();
        sl.apply_local_projection(
            |day_key, fam| self.compute_antigravity_family_burn_from_date(day_key, fam),
            now_utc,
        );
        Some(sl)
    }

    fn build_provider_quotas(
        &self,
        statusline: Option<&StatuslineSnapshot>,
        now_utc: DateTime<Utc>,
    ) -> Vec<ProviderQuotaSnapshot> {
        let mut providers: Vec<ProviderQuotaSnapshot> = Vec::new();
        if let Some(sl) = statusline.filter(|s| !s.buckets.is_empty()) {
            providers.push(sl.to_provider_snapshot());
        }
        if let Some(claude_q) = self.claude_statusline.snapshot(now_utc) {
            providers.push(claude_q);
        }
        for adapter in &self.adapters {
            if let Some(q) = adapter.latest_quota_snapshot(now_utc) {
                if let Some(existing) = providers.iter_mut().find(|p| p.provider == q.provider) {
                    if q.captured_at_utc >= existing.captured_at_utc {
                        *existing = q;
                    }
                } else {
                    providers.push(q);
                }
            }
        }
        providers
    }

    fn build_snapshot(
        &self,
        started: Instant,
        pricing_changed: bool,
        statusline_changed: bool,
        budget_changed: bool,
        session_meta_changed: bool,
        files_reparsed: usize,
    ) -> ScanSnapshot {
        let now_utc = Utc::now();
        let statusline = self.build_projected_statusline(now_utc);
        let quota_providers = self.build_provider_quotas(statusline.as_ref(), now_utc);
        ScanSnapshot {
            data_dir: self.sources[0].1.clone(),
            data_dirs: self.sources.clone(),
            sessions: self.last_full_sessions.iter().map(|s| (**s).clone()).collect(),
            agg: self.last_agg.clone(),
            statusline,
            statusline_changed,
            quota_providers,
            budget: self.budget.config(),
            budget_changed,
            budget_path: self.budget.path().map(Path::to_path_buf),
            session_meta: self.session_meta.entries().clone(),
            session_meta_changed,
            session_meta_path: self.session_meta.path().map(Path::to_path_buf),
            archived_sessions_count: self.last_archived_count,
            archive_enabled: self.archive.is_enabled(),
            archive_path: self.archive.path().map(Path::to_path_buf),
            model_rate_labels: self.cached_model_rate_labels.clone(),
            pricing_rows: self.cached_pricing_rows.clone(),
            pricing_path: self.pricing.override_path().map(Path::to_path_buf),
            custom_pricing_count: self.pricing.custom_rules_count(),
            pricing_changed,
            skipped_empty: self.last_skipped_empty,
            skipped_lines: self.last_skipped_lines,
            files_cached: self.last_files_cached,
            files_reparsed,
            scan_ms: started.elapsed().as_secs_f64() * 1000.0,
            warning: self.last_warning.clone(),
        }
    }
}

/// On-demand full-turn loader for a single dirty session during `summary_only` streaming archive
/// flush. Overlays resolved parent-linked metadata from `live_lookup` and drops turns immediately
/// after serialization.
fn load_full_archived_session(
    adapters: &mut [Box<dyn SourceAdapter>],
    live_lookup: &HashMap<(AgentFamily, &str), &SessionInfo>,
    family: AgentFamily,
    cid: &str,
    scan_now_utc: DateTime<Utc>,
) -> Option<ArchivedSession> {
    let live = live_lookup.get(&(family, cid)).copied();
    let preferred_source = live.map(|s| s.source);

    let mut loaded: Option<ParsedSession> = None;
    if let Some(pref) = preferred_source {
        for adapter in adapters.iter_mut() {
            if adapter.kind() == pref {
                if let Some(p) = adapter.load_full_session(cid, scan_now_utc) {
                    loaded = Some(p);
                    break;
                }
            }
        }
    }
    if loaded.is_none() {
        for adapter in adapters.iter_mut() {
            if adapter.kind().agent_family() != family {
                continue;
            }
            if let Some(p) = adapter.load_full_session(cid, scan_now_utc) {
                loaded = Some(p);
                break;
            }
        }
    }

    let parsed = loaded?;
    if parsed.turns.is_empty() {
        return None;
    }
    if let Some(s) = live {
        Some(ArchivedSession {
            conversation_id: s.conversation_id.clone(),
            title: s.title.clone(),
            workspace: s.workspace.clone(),
            source: s.source,
            is_subagent: s.is_subagent,
            parent_id: s.parent_id.clone(),
            parent_title: s.parent_title.clone(),
            turns: parsed.turns,
            tool_pool: parsed.tool_pool,
        })
    } else {
        Some(ArchivedSession {
            conversation_id: parsed.conversation_id,
            title: parsed.title,
            workspace: parsed.workspace,
            source: parsed.source,
            is_subagent: parsed.is_subagent,
            parent_id: parsed.parent_id,
            parent_title: parsed.parent_title,
            turns: parsed.turns,
            tool_pool: parsed.tool_pool,
        })
    }
}

/// Builds a priced `SessionInfo` directly from compact `SessionSummaryData` (~1–3 buckets)
/// without retaining historical `TurnRecord` arrays.
fn build_priced_session_summary(
    mut parsed: ParsedSession,
    summary: &SessionSummaryData,
    pricing: &PricingCatalog,
    cost_mode: CostCalcMode,
    tz_cache: &mut LocalTzCache,
) -> SessionInfo {
    let mut counts = TokenCounts::default();
    for b in summary.buckets.iter() {
        counts.merge(&b.to_token_counts_with_mode(pricing, cost_mode));
    }

    // Price the single retained latest turn (for `latest_context()` / inspection parity).
    if let Some(last_slice) = Arc::get_mut(&mut parsed.turns) {
        if let Some(t) = last_slice.last_mut() {
            let ms = t.model_str();
            let eff = if !t.is_checkpoint() && !is_compaction_model(ms) && ms != "unknown" {
                ms
            } else {
                summary.primary_model.as_ref()
            };
            let local_date = t.timestamp_utc().map(|u| tz_cache.to_local(u).date_naive());
            let cost = price_turn_record_with_mode(pricing, cost_mode, eff, t, local_date);
            t.set_cost(cost);
        }
    }

    let first_time = summary.first_time_utc.map(|u| tz_cache.to_local(u));
    let last_time = summary.last_time_utc.map(|u| tz_cache.to_local(u));

    SessionInfo {
        conversation_id: parsed.conversation_id,
        title: parsed.title,
        workspace: parsed.workspace,
        source: parsed.source,
        is_archived: false,
        is_subagent: parsed.is_subagent,
        parent_id: parsed.parent_id,
        parent_title: parsed.parent_title,
        turns: parsed.turns,
        tool_pool: Arc::from([]),
        counts,
        models: BTreeSet::new(),
        first_time,
        last_time,
        last_file_mtime_utc: parsed.last_file_mtime_utc,
        is_running_hint: parsed.is_running_hint,
        primary_model: Arc::clone(&summary.primary_model),
        active_duration_secs: summary.active_duration_secs,
        compaction_count: summary.compaction_count,
        thinking_turns: summary.thinking_turns,
    }
}

fn reprice_session_summary(
    sess: &mut SessionInfo,
    summary: &SessionSummaryData,
    pricing: &PricingCatalog,
    cost_mode: CostCalcMode,
    tz_cache: &mut LocalTzCache,
) {
    let mut counts = TokenCounts::default();
    for b in summary.buckets.iter() {
        counts.merge(&b.to_token_counts_with_mode(pricing, cost_mode));
    }
    sess.counts = counts;
    if let Some(&last) = sess.turns.last() {
        let mut updated = last;
        let ms = updated.model_str();
        let eff = if !updated.is_checkpoint() && !is_compaction_model(ms) && ms != "unknown" {
            ms
        } else {
            summary.primary_model.as_ref()
        };
        let local_date = updated
            .timestamp_utc()
            .map(|u| tz_cache.to_local(u).date_naive());
        let cost = price_turn_record_with_mode(pricing, cost_mode, eff, &updated, local_date);
        updated.set_cost(cost);
        sess.turns = Arc::from([updated]);
    }
}

fn build_priced_session(
    mut parsed: ParsedSession,
    pricing: &PricingCatalog,
    cost_mode: CostCalcMode,
    tz_cache: &mut LocalTzCache,
) -> SessionInfo {
    let mut counts = TokenCounts::default();
    let mut models = BTreeSet::new();
    let mut first_time: Option<DateTime<Local>> = None;
    let mut last_time: Option<DateTime<Local>> = None;
    let mut compaction_count: u32 = 0;
    let mut thinking_turns: u32 = 0;

    let fallback_model = dominant_real_model(&parsed.turns);
    let mut last_real_model: Option<StrId> = None;

    // Fast path: mutate `Arc<[TurnRecord]>` directly in place when uniquely owned (zero cloning);
    // fall back cleanly to `to_vec()` if shared.
    let mut owned_fallback: Option<Vec<TurnRecord>> = None;
    let turns_slice: &mut [TurnRecord] = match Arc::get_mut(&mut parsed.turns) {
        Some(slice) => slice,
        None => owned_fallback.insert(parsed.turns.to_vec()).as_mut_slice(),
    };

    for t in turns_slice.iter_mut() {
        let mid = t.model_id();
        let ms = mid.as_str();
        let eff_model: &str = if !t.is_checkpoint() && !is_compaction_model(ms) && ms != "unknown" {
            last_real_model = Some(mid);
            ms
        } else if !is_compaction_model(ms) && ms != "unknown" {
            ms
        } else if let Some(prev) = last_real_model {
            prev.as_str()
        } else {
            fallback_model.map(StrId::as_str).unwrap_or(ms)
        };

        let ts_local = t.timestamp_utc().map(|u| tz_cache.to_local(u));
        let local_date = ts_local.map(|dt| dt.date_naive());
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
            compaction_count = compaction_count.saturating_add(1);
        }
        if t.has_thinking() {
            thinking_turns = thinking_turns.saturating_add(1);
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

    let primary_model = compute_primary_model(turns_slice);
    let active_duration_secs = compute_active_duration_secs(turns_slice);
    let turns: Arc<[TurnRecord]> = match owned_fallback {
        Some(v) => v.into(),
        None => parsed.turns,
    };

    SessionInfo {
        conversation_id: parsed.conversation_id,
        title: parsed.title,
        workspace: parsed.workspace,
        source: parsed.source,
        is_archived: false,
        is_subagent: parsed.is_subagent,
        parent_id: parsed.parent_id,
        parent_title: parsed.parent_title,
        turns,
        tool_pool: parsed.tool_pool,
        counts,
        models,
        first_time,
        last_time,
        last_file_mtime_utc: parsed.last_file_mtime_utc,
        is_running_hint: parsed.is_running_hint,
        primary_model,
        active_duration_secs,
        compaction_count,
        thinking_turns,
    }
}

fn reprice_session_info(
    sess: &mut SessionInfo,
    pricing: &PricingCatalog,
    cost_mode: CostCalcMode,
    tz_cache: &mut LocalTzCache,
) {
    let fallback_model = dominant_real_model(&sess.turns);
    let mut last_real_model: Option<StrId> = None;
    let mut priced_turns: Vec<TurnRecord> = sess.turns.to_vec();
    let mut counts = TokenCounts::default();

    for t in &mut priced_turns {
        let mid = t.model_id();
        let ms = mid.as_str();
        let eff_model: &str = if !t.is_checkpoint() && !is_compaction_model(ms) && ms != "unknown" {
            last_real_model = Some(mid);
            ms
        } else if !is_compaction_model(ms) && ms != "unknown" {
            ms
        } else if let Some(prev) = last_real_model {
            prev.as_str()
        } else {
            fallback_model.map(StrId::as_str).unwrap_or(ms)
        };
        let local_date = t.timestamp_utc().map(|u| tz_cache.to_local(u).date_naive());
        let cost = price_turn_record_with_mode(pricing, cost_mode, eff_model, t, local_date);
        t.set_cost(cost);
        counts.add_call_with_cost(
            t.input_tokens(),
            t.cache_read_tokens(),
            t.cache_write_tokens(),
            t.output_tokens(),
            cost,
        );
    }

    sess.turns = priced_turns.into();
    sess.counts = counts;
}

fn dominant_real_model(turns: &[TurnRecord]) -> Option<StrId> {
    let mut by_m: Vec<(StrId, u64)> = Vec::with_capacity(4);
    for t in turns {
        let mid = t.model_id();
        let ms = mid.as_str();
        if t.is_checkpoint() || is_compaction_model(ms) || ms == "unknown" {
            continue;
        }
        let tok = t.total_tokens();
        if let Some(entry) = by_m.iter_mut().find(|(m, _)| *m == mid) {
            entry.1 = entry.1.saturating_add(tok);
        } else {
            by_m.push((mid, tok));
        }
    }
    by_m.into_iter()
        .max_by(|(a, ta), (b, tb)| ta.cmp(tb).then_with(|| a.as_str().cmp(b.as_str())))
        .map(|(m, _)| m)
}

pub fn filter_snapshot(snapshot: &ScanSnapshot, scope: DateScope) -> (Vec<SessionInfo>, AggregatedStats) {
    filter_snapshot_range(snapshot, scope, None, None)
}

pub fn filter_snapshot_range(
    snapshot: &ScanSnapshot,
    scope: DateScope,
    custom_since: Option<NaiveDate>,
    custom_until: Option<NaiveDate>,
) -> (Vec<SessionInfo>, AggregatedStats) {
    let today = Local::now().date_naive();
    let (since, until): (Option<NaiveDate>, Option<NaiveDate>) = match scope {
        DateScope::Today => (Some(today), Some(today)),
        DateScope::Days7 => (today.checked_sub_days(chrono::Days::new(6)), Some(today)),
        DateScope::Days30 => (today.checked_sub_days(chrono::Days::new(29)), Some(today)),
        DateScope::All => (None, None),
        DateScope::Custom => (custom_since, custom_until),
    };

    if since.is_none() && until.is_none() {
        return (snapshot.sessions.clone(), snapshot.agg.clone());
    }
    let mut tz_cache = LocalTzCache::new();
    let mut filtered = Vec::new();
    for s in &snapshot.sessions {
        // O(1) disjoint session prune via cached (first_time, last_time).
        let (Some(s_first), Some(s_last)) = (s.first_time, s.last_time) else {
            continue;
        };
        let first_d = s_first.date_naive();
        let last_d = s_last.date_naive();
        if since.is_some_and(|min_d| last_d < min_d) {
            continue;
        }
        if until.is_some_and(|max_d| first_d > max_d) {
            continue;
        }

        // O(1) whole-session Arc reuse when the entire session lies within [since, until].
        let wholly_in_range = since.map_or(true, |min_d| first_d >= min_d)
            && until.map_or(true, |max_d| last_d <= max_d);
        if wholly_in_range && s.turns.iter().all(|t| t.timestamp_ms().is_some()) {
            filtered.push(s.clone());
            continue;
        }

        let mut turns = Vec::new();
        let mut counts = TokenCounts::default();
        let mut models = BTreeSet::new();
        let mut first_time: Option<DateTime<Local>> = None;
        let mut last_time: Option<DateTime<Local>> = None;
        let mut compaction_count: u32 = 0;
        let mut thinking_turns: u32 = 0;

        for t in s.turns.iter() {
            let Some(ts_utc) = t.timestamp_utc() else { continue };
            let ts_local = tz_cache.to_local(ts_utc);
            let d = ts_local.date_naive();
            if let Some(min_d) = since {
                if d < min_d {
                    continue;
                }
            }
            if let Some(max_d) = until {
                if d > max_d {
                    continue;
                }
            }
            counts.add_call_with_cost(
                t.input_tokens(),
                t.cache_read_tokens(),
                t.cache_write_tokens(),
                t.output_tokens(),
                t.cost_breakdown(),
            );
            let ms = t.model_str();
            if !models.contains(ms) {
                models.insert(ms.to_string());
            }
            if t.is_checkpoint() {
                compaction_count = compaction_count.saturating_add(1);
            }
            if t.has_thinking() {
                thinking_turns = thinking_turns.saturating_add(1);
            }
            first_time = Some(match first_time {
                Some(prev) if prev <= ts_local => prev,
                _ => ts_local,
            });
            last_time = Some(match last_time {
                Some(prev) if prev >= ts_local => prev,
                _ => ts_local,
            });
            turns.push(*t);
        }
        if !turns.is_empty() {
            let primary_model = compute_primary_model(&turns);
            let active_duration_secs = compute_active_duration_secs(&turns);
            filtered.push(SessionInfo {
                conversation_id: s.conversation_id.clone(),
                title: s.title.clone(),
                workspace: s.workspace.clone(),
                source: s.source,
                is_archived: s.is_archived,
                is_subagent: s.is_subagent,
                parent_id: s.parent_id.clone(),
                parent_title: s.parent_title.clone(),
                turns: turns.into(),
                tool_pool: Arc::clone(&s.tool_pool),
                counts,
                models,
                first_time,
                last_time,
                last_file_mtime_utc: s.last_file_mtime_utc,
                is_running_hint: s.is_running_hint,
                primary_model,
                active_duration_secs,
                compaction_count,
                thinking_turns,
            });
        }
    }
    filtered.sort_by(|a, b| b.last_time.cmp(&a.last_time));
    let agg = aggregate_sessions(&filtered);
    (filtered, agg)
}

pub fn aggregate_sessions(sessions: &[SessionInfo]) -> AggregatedStats {
    aggregate_sessions_iter(sessions.iter())
}

fn aggregate_sessions_iter<'a, I: IntoIterator<Item = &'a SessionInfo>>(
    sessions: I,
) -> AggregatedStats {
    let mut agg = AggregatedStats::default();
    let mut tz_cache = LocalTzCache::new();
    let mut by_date: BTreeMap<NaiveDate, TokenCounts> = BTreeMap::new();

    // Compact StrId-keyed tables avoid 60K+ BTreeMap<String> tool lookups and 44K+ model lookups
    // in the inner turn loop (u16 direct array increment for IDs < 512 + HashMap overflow).
    let mut models_vec: Vec<(StrId, TokenCounts, ModelCacheStats)> = Vec::with_capacity(16);
    let mut last_model_id: StrId = StrId::OVERFLOW;
    let mut last_model_idx: usize = usize::MAX;

    const FAST_TOOL_SLOTS: usize = 512;
    let mut fast_tool_counts: Vec<u64> = Vec::with_capacity(64);
    let mut slow_tool_counts: HashMap<StrId, u64> = HashMap::new();

    let mut last_date: Option<NaiveDate> = None;
    let mut last_date_tc = TokenCounts::default();

    for s in sessions {
        agg.total.merge(&s.counts);
        agg.total_active_secs = agg.total_active_secs.saturating_add(s.active_duration_secs());
        if let Some(ws) = agg.by_workspace.get_mut(s.workspace.as_str()) {
            ws.0 += 1;
            ws.1.merge(&s.counts);
        } else {
            agg.by_workspace.insert(s.workspace.clone(), (1, s.counts));
        }
        let src = agg
            .by_source
            .entry(s.source)
            .or_insert((0, TokenCounts::default()));
        src.0 += 1;
        src.1.merge(&s.counts);
        let ag = agg
            .by_agent
            .entry(s.source.agent_family())
            .or_insert((0, TokenCounts::default()));
        ag.0 += 1;
        ag.1.merge(&s.counts);

        let tool_pool = s.tool_pool.as_ref();
        for (idx, t) in s.turns.iter().enumerate() {
            if t.has_thinking() {
                agg.total_thinking_turns += 1;
            }
            for &tool_id in turn_tool_ids_from_pool(tool_pool, t) {
                let tid = tool_id.0 as usize;
                if tid < FAST_TOOL_SLOTS {
                    if tid >= fast_tool_counts.len() {
                        fast_tool_counts.resize(tid + 1, 0);
                    }
                    fast_tool_counts[tid] += 1;
                } else {
                    *slow_tool_counts.entry(tool_id).or_insert(0) += 1;
                }
            }

            let mid = t.model_id();
            let m_idx = if mid == last_model_id && last_model_idx < models_vec.len() {
                last_model_idx
            } else {
                let i = match models_vec.iter().position(|(m, _, _)| *m == mid) {
                    Some(existing) => existing,
                    None => {
                        let new_i = models_vec.len();
                        models_vec.push((
                            mid,
                            TokenCounts::default(),
                            ModelCacheStats::default(),
                        ));
                        new_i
                    }
                };
                last_model_id = mid;
                last_model_idx = i;
                i
            };

            let cost = t.cost_breakdown();
            let in_tok = t.input_tokens();
            let cr_tok = t.cache_read_tokens();
            let cw_tok = t.cache_write_tokens();
            let out_tok = t.output_tokens();

            let (_, mc, mcs) = &mut models_vec[m_idx];
            mc.add_call_with_cost(in_tok, cr_tok, cw_tok, out_tok, cost);
            if t.output_tps().is_some() {
                if let Some(ds) = t.gen_ds() {
                    mcs.speed_calls += 1;
                    if t.is_stream_decode_tps() {
                        mcs.speed_stream_calls += 1;
                    }
                    mcs.speed_output_tokens = mcs.speed_output_tokens.saturating_add(out_tok);
                    mcs.speed_gen_ds = mcs.speed_gen_ds.saturating_add(ds as u64);
                    mcs.speed_gen_secs = (mcs.speed_gen_ds + 5) / 10;
                }
            }
            if idx > 0 && !t.is_checkpoint() {
                let ctx = t.total_input();
                mcs.multi_turn_calls += 1;
                mcs.multi_turn_input = mcs.multi_turn_input.saturating_add(ctx);
                mcs.multi_turn_cache_read = mcs.multi_turn_cache_read.saturating_add(cr_tok);
                if ctx >= 30_000 && t.cache_hit_rate() < 50.0 {
                    mcs.miss_count += 1;
                    mcs.miss_uncached_tokens = mcs.miss_uncached_tokens.saturating_add(in_tok);
                }
            }

            if let Some(ts_utc) = t.timestamp_utc() {
                let ts = tz_cache.to_local(ts_utc);
                let d = ts.date_naive();
                let hour = (ts.hour() as usize).min(23);

                if last_date == Some(d) {
                    last_date_tc.add_call_with_cost(in_tok, cr_tok, cw_tok, out_tok, cost);
                } else {
                    if let Some(prev_d) = last_date {
                        by_date.entry(prev_d).or_default().merge(&last_date_tc);
                    }
                    last_date = Some(d);
                    last_date_tc = TokenCounts::default();
                    last_date_tc.add_call_with_cost(in_tok, cr_tok, cw_tok, out_tok, cost);
                }
                agg.by_hour[hour].add_call_with_cost(in_tok, cr_tok, cw_tok, out_tok, cost);
            }
        }
    }

    if let Some(prev_d) = last_date {
        by_date.entry(prev_d).or_default().merge(&last_date_tc);
    }

    for (tid, cnt) in fast_tool_counts.into_iter().enumerate() {
        if cnt > 0 {
            *agg.by_tool
                .entry(StrId(tid as u16).as_str().to_string())
                .or_insert(0) += cnt;
        }
    }
    for (tool_id, cnt) in slow_tool_counts {
        *agg.by_tool
            .entry(tool_id.as_str().to_string())
            .or_insert(0) += cnt;
    }
    for (model_id, tc, mcs) in models_vec {
        let key = model_id.as_str().to_string();
        agg.by_model.insert(key.clone(), tc);
        agg.by_model_cache.insert(key, mcs);
    }

    // Format day / ISO-week / month strings once per unique NaiveDate (~30 vs 50,000+ allocs).
    for (d, day_tc) in by_date {
        let day_key = format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day());
        let wk_key = iso_week_key(d);
        let month_key = format!("{:04}-{:02}", d.year(), d.month());

        agg.by_day.insert(day_key, day_tc);
        if let Some(wk) = agg.by_week.get_mut(&wk_key) {
            wk.merge(&day_tc);
        } else {
            agg.by_week.insert(wk_key.clone(), day_tc);
        }
        *agg.week_active_days.entry(wk_key).or_insert(0) += 1;
        if let Some(mo) = agg.by_month.get_mut(&month_key) {
            mo.merge(&day_tc);
        } else {
            agg.by_month.insert(month_key, day_tc);
        }
    }

    agg
}

/// Fast summary-mode aggregator (~0.05 ms across 234 sessions): aggregates `by_day`, `by_week`,
/// `by_month`, `total`, `by_model`, `by_workspace`, `by_source`, `by_agent`, `total_thinking_turns`,
/// and `total_active_secs` directly from compact `SummaryBucket`s with exact parity against full scan.
fn aggregate_sessions_summary(
    sessions: &[Arc<SessionInfo>],
    summaries: &[Option<Arc<SessionSummaryData>>],
    pricing: &PricingCatalog,
    cost_mode: CostCalcMode,
) -> AggregatedStats {
    let mut agg = AggregatedStats::default();
    let mut by_date: BTreeMap<NaiveDate, TokenCounts> = BTreeMap::new();
    let mut models_vec: Vec<(Arc<str>, TokenCounts)> = Vec::with_capacity(16);
    let mut tz_cache: Option<LocalTzCache> = None;

    for (idx, sess_arc) in sessions.iter().enumerate() {
        let s = sess_arc.as_ref();
        agg.total.merge(&s.counts);
        agg.total_active_secs = agg.total_active_secs.saturating_add(s.active_duration_secs());
        agg.total_thinking_turns = agg.total_thinking_turns.saturating_add(s.thinking_turns as u64);

        if let Some(ws) = agg.by_workspace.get_mut(s.workspace.as_str()) {
            ws.0 += 1;
            ws.1.merge(&s.counts);
        } else {
            agg.by_workspace.insert(s.workspace.clone(), (1, s.counts));
        }
        let src = agg
            .by_source
            .entry(s.source)
            .or_insert((0, TokenCounts::default()));
        src.0 += 1;
        src.1.merge(&s.counts);
        let ag = agg
            .by_agent
            .entry(s.source.agent_family())
            .or_insert((0, TokenCounts::default()));
        ag.0 += 1;
        ag.1.merge(&s.counts);

        if let Some(Some(sum)) = summaries.get(idx) {
            for b in sum.buckets.iter() {
                let tc = b.to_token_counts_with_mode(pricing, cost_mode);
                if let Some((_, mc)) = models_vec
                    .iter_mut()
                    .find(|(m, _)| Arc::ptr_eq(m, &b.model) || m.as_ref() == b.model.as_ref())
                {
                    mc.merge(&tc);
                } else {
                    models_vec.push((Arc::clone(&b.model), tc));
                }
                if let Some(d) = b.local_date {
                    by_date.entry(d).or_default().merge(&tc);
                }
            }
        } else {
            let tz = tz_cache.get_or_insert_with(LocalTzCache::new);
            for t in s.turns.iter() {
                let ms = t.model_str();
                let cost = t.cost_breakdown();
                if let Some((_, mc)) = models_vec.iter_mut().find(|(m, _)| m.as_ref() == ms) {
                    mc.add_call_with_cost(
                        t.input_tokens(),
                        t.cache_read_tokens(),
                        t.cache_write_tokens(),
                        t.output_tokens(),
                        cost,
                    );
                } else {
                    let mut tc = TokenCounts::default();
                    tc.add_call_with_cost(
                        t.input_tokens(),
                        t.cache_read_tokens(),
                        t.cache_write_tokens(),
                        t.output_tokens(),
                        cost,
                    );
                    models_vec.push((t.model_arc(), tc));
                }
                if let Some(ts_utc) = t.timestamp_utc() {
                    let d = tz.to_local(ts_utc).date_naive();
                    by_date.entry(d).or_default().add_call_with_cost(
                        t.input_tokens(),
                        t.cache_read_tokens(),
                        t.cache_write_tokens(),
                        t.output_tokens(),
                        cost,
                    );
                }
            }
        }
    }

    for (model_arc, tc) in models_vec {
        agg.by_model.insert(model_arc.to_string(), tc);
    }

    for (d, day_tc) in by_date {
        let day_key = format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day());
        let wk_key = iso_week_key(d);
        let month_key = format!("{:04}-{:02}", d.year(), d.month());

        agg.by_day.insert(day_key, day_tc);
        if let Some(wk) = agg.by_week.get_mut(&wk_key) {
            wk.merge(&day_tc);
        } else {
            agg.by_week.insert(wk_key.clone(), day_tc);
        }
        *agg.week_active_days.entry(wk_key).or_insert(0) += 1;
        if let Some(mo) = agg.by_month.get_mut(&month_key) {
            mo.merge(&day_tc);
        } else {
            agg.by_month.insert(month_key, day_tc);
        }
    }

    agg
}

pub fn iso_week_key(d: NaiveDate) -> String {
    let iso = d.iso_week();
    format!("{:04}-W{:02}", iso.year(), iso.week())
}

pub fn iso_week_bounds(week_key: &str) -> Option<(NaiveDate, NaiveDate)> {
    let (y_str, w_str) = week_key.split_once("-W")?;
    let year = y_str.parse::<i32>().ok()?;
    let week = w_str.parse::<u32>().ok()?;
    let mon = NaiveDate::from_isoywd_opt(year, week, chrono::Weekday::Mon)?;
    let sun = NaiveDate::from_isoywd_opt(year, week, chrono::Weekday::Sun)?;
    Some((mon, sun))
}

pub fn iso_week_range_label(week_key: &str) -> String {
    match iso_week_bounds(week_key) {
        Some((m, s)) => format!("{}/{} - {}/{}", m.month(), m.day(), s.month(), s.day()),
        None => week_key.to_string(),
    }
}

pub fn weekday_cn(d: NaiveDate) -> &'static str {
    match d.weekday() {
        chrono::Weekday::Mon => "周一",
        chrono::Weekday::Tue => "周二",
        chrono::Weekday::Wed => "周三",
        chrono::Weekday::Thu => "周四",
        chrono::Weekday::Fri => "周五",
        chrono::Weekday::Sat => "周六",
        chrono::Weekday::Sun => "周日",
    }
}

pub fn fmt_compact(v: u64) -> String {
    if v >= 1_000_000_000 {
        format!("{:.2}B", v as f64 / 1_000_000_000.0)
    } else if v >= 1_000_000 {
        format!("{:.2}M", v as f64 / 1_000_000.0)
    } else if v >= 10_000 {
        format!("{:.1}K", v as f64 / 1_000.0)
    } else if v >= 1_000 {
        format!("{:.2}K", v as f64 / 1_000.0)
    } else {
        v.to_string()
    }
}

pub fn fmt_commas(v: u64) -> String {
    let s = v.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn fmt_num(v: u64, human: bool) -> String {
    if human {
        fmt_compact(v)
    } else {
        fmt_commas(v)
    }
}

/// Builds a rich, deterministic, strictly zero-disk synthetic [`ScanSnapshot`] for `gauge.exe --demo`.
/// Never reads or writes any host directory, registry key, or companion file.
pub fn build_demo_snapshot() -> ScanSnapshot {
    use crate::quota::{
        ClaudeRateLimitWindow, ClaudeStatuslineSnapshot, CodexCreditsSnapshot,
        CodexRateLimitWindow, CodexRateLimitsSnapshot, QuotaBucket,
    };

    let now_utc = Utc::now();
    let pricing = PricingCatalog::new(None);
    let mut tz = LocalTzCache::new();
    let today_local = tz.to_local(now_utc).date_naive();

    struct DemoTurnSpec {
        step: i64,
        offset_mins: i64,
        model: &'static str,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
        thinking_chars: u64,
        gen_ds: Option<u16>,
        stream_tps: bool,
        native_cost: Option<f64>,
        tools: &'static [&'static str],
    }

    let make_session = |cid: &str,
                        title: &str,
                        workspace: &str,
                        source: SourceKind,
                        is_running_hint: bool,
                        specs: &[DemoTurnSpec],
                        tz_cache: &mut LocalTzCache|
     -> SessionInfo {
        let mut tool_pool: Vec<StrId> = Vec::new();
        let mut turns: Vec<TurnRecord> = Vec::with_capacity(specs.len());
        let mut counts = TokenCounts::default();
        let mut models = BTreeSet::new();
        let mut first_time: Option<DateTime<Local>> = None;
        let mut last_time: Option<DateTime<Local>> = None;
        let mut thinking_turns = 0u32;

        for sp in specs {
            let ts = now_utc - chrono::Duration::minutes(sp.offset_mins);
            let ts_local = tz_cache.to_local(ts);
            let tool_ids: Vec<StrId> = sp.tools.iter().map(|s| intern_str_id(s)).collect();
            let (t_start, t_len) = push_tools_into_pool(&mut tool_pool, &tool_ids);
            let mut tr = TurnRecord::new(
                sp.step,
                Some(ts),
                intern_str_id(sp.model),
                false,
                sp.input,
                sp.cache_read,
                sp.cache_write,
                0,
                sp.output,
                0,
                t_start,
                t_len,
                sp.thinking_chars,
                None,
                CostBreakdown::default(),
            );
            if let Some(ds) = sp.gen_ds {
                tr.set_gen_ds(Some(ds));
            }
            if sp.stream_tps {
                tr.set_stream_decode_tps(true);
            }
            if sp.native_cost.is_some() {
                tr.set_native_cost_usd(sp.native_cost);
            }
            let cost = price_turn_record_with_mode(
                &pricing,
                CostCalcMode::Auto,
                sp.model,
                &tr,
                Some(ts_local.date_naive()),
            );
            tr.set_cost(cost);
            counts.add_call_with_cost(
                sp.input,
                sp.cache_read,
                sp.cache_write,
                sp.output,
                cost,
            );
            models.insert(sp.model.to_string());
            if tr.has_thinking() {
                thinking_turns += 1;
            }
            first_time = Some(match first_time {
                Some(p) if p <= ts_local => p,
                _ => ts_local,
            });
            last_time = Some(match last_time {
                Some(p) if p >= ts_local => p,
                _ => ts_local,
            });
            turns.push(tr);
        }

        let primary_model = compute_primary_model(&turns);
        let active_duration_secs = compute_active_duration_secs(&turns);
        let last_mtime = specs
            .last()
            .map(|sp| now_utc - chrono::Duration::minutes(sp.offset_mins));

        SessionInfo {
            conversation_id: cid.to_string(),
            title: title.to_string(),
            workspace: workspace.to_string(),
            source,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: turns.into(),
            tool_pool: tool_pool.into(),
            counts,
            models,
            first_time,
            last_time,
            last_file_mtime_utc: last_mtime,
            is_running_hint,
            primary_model,
            active_duration_secs,
            compaction_count: 0,
            thinking_turns,
        }
    };

    let mut sessions = vec![
        make_session(
            "demo-agy-01",
            "[Demo] Direct2D 仪表盘性能剖析与内存收口",
            r"C:\Demo\workspace\gauge",
            SourceKind::Cli,
            true,
            &[
                DemoTurnSpec {
                    step: 1,
                    offset_mins: 42,
                    model: "gemini-4-neon-xhigh",
                    input: 18_500,
                    cache_read: 215_000,
                    cache_write: 0,
                    output: 1_420,
                    thinking_chars: 1_850,
                    gen_ds: Some(124),
                    stream_tps: false,
                    native_cost: None,
                    tools: &["read_file", "run_command"],
                },
                DemoTurnSpec {
                    step: 2,
                    offset_mins: 24,
                    model: "gemini-4-neon-xhigh",
                    input: 14_200,
                    cache_read: 268_000,
                    cache_write: 0,
                    output: 2_180,
                    thinking_chars: 2_600,
                    gen_ds: Some(186),
                    stream_tps: false,
                    native_cost: None,
                    tools: &["edit_file", "run_command"],
                },
                DemoTurnSpec {
                    step: 3,
                    offset_mins: 2,
                    model: "gemini-4-neon-xhigh",
                    input: 9_800,
                    cache_read: 292_000,
                    cache_write: 0,
                    output: 1_640,
                    thinking_chars: 1_420,
                    gen_ds: Some(142),
                    stream_tps: false,
                    native_cost: None,
                    tools: &["edit_file"],
                },
            ],
            &mut tz,
        ),
        make_session(
            "demo-claude-01",
            "[Demo] Claude Code 官方配额零凭证桥接",
            r"C:\Demo\workspace\gauge",
            SourceKind::ClaudeCode,
            false,
            &[
                DemoTurnSpec {
                    step: 1,
                    offset_mins: 95,
                    model: "claude-opus-4-6",
                    input: 12_400,
                    cache_read: 164_000,
                    cache_write: 28_000,
                    output: 1_850,
                    thinking_chars: 3_100,
                    gen_ds: Some(231),
                    stream_tps: true,
                    native_cost: Some(0.365),
                    tools: &["Read", "Edit", "Bash"],
                },
                DemoTurnSpec {
                    step: 2,
                    offset_mins: 68,
                    model: "claude-sonnet-4-6",
                    input: 8_200,
                    cache_read: 192_000,
                    cache_write: 4_500,
                    output: 1_240,
                    thinking_chars: 980,
                    gen_ds: Some(138),
                    stream_tps: true,
                    native_cost: Some(0.118),
                    tools: &["Bash"],
                },
            ],
            &mut tz,
        ),
        make_session(
            "demo-codex-01",
            "[Demo] Rust 增量索引与单元测试补全",
            r"C:\Demo\workspace\api-server",
            SourceKind::Codex,
            false,
            &[
                DemoTurnSpec {
                    step: 1,
                    offset_mins: 185,
                    model: "gpt-5.3-codex",
                    input: 16_000,
                    cache_read: 148_000,
                    cache_write: 0,
                    output: 2_600,
                    thinking_chars: 0,
                    gen_ds: None,
                    stream_tps: false,
                    native_cost: None,
                    tools: &["shell", "apply_patch"],
                },
                DemoTurnSpec {
                    step: 2,
                    offset_mins: 150,
                    model: "gpt-5.3-codex",
                    input: 11_400,
                    cache_read: 182_000,
                    cache_write: 0,
                    output: 1_920,
                    thinking_chars: 0,
                    gen_ds: None,
                    stream_tps: false,
                    native_cost: None,
                    tools: &["shell"],
                },
            ],
            &mut tz,
        ),
        make_session(
            "demo-hist-01",
            "[Demo] 昨日架构评审与国产模型单价核对",
            r"C:\Demo\workspace\docs-site",
            SourceKind::Cli,
            false,
            &[
                DemoTurnSpec {
                    step: 1,
                    offset_mins: 1_560,
                    model: "deepseek-reasoner",
                    input: 24_000,
                    cache_read: 120_000,
                    cache_write: 0,
                    output: 3_100,
                    thinking_chars: 4_200,
                    gen_ds: Some(360),
                    stream_tps: false,
                    native_cost: None,
                    tools: &["read_file"],
                },
                DemoTurnSpec {
                    step: 2,
                    offset_mins: 3_020,
                    model: "gemini-4-neon-xhigh",
                    input: 19_000,
                    cache_read: 240_000,
                    cache_write: 0,
                    output: 1_750,
                    thinking_chars: 1_600,
                    gen_ds: Some(155),
                    stream_tps: false,
                    native_cost: None,
                    tools: &["edit_file"],
                },
            ],
            &mut tz,
        ),
    ];

    sessions.sort_by(|a, b| b.last_time.cmp(&a.last_time));
    let agg = aggregate_sessions(&sessions);

    let agy_sl = StatuslineSnapshot {
        captured_at_utc: now_utc - chrono::Duration::seconds(25),
        plan_tier: "Google AI Pro (Demo)".to_string(),
        model_display: "Gemini 4 Neon (XHigh)".to_string(),
        agent_state: "working".to_string(),
        context_used_pct: Some(29.0),
        context_window_size: Some(1_048_576),
        official_cost_usd: None,
        buckets: vec![
            QuotaBucket {
                id: "gemini-5h".to_string(),
                label: "Gemini 5h".to_string(),
                remaining_fraction: Some(0.74),
                remaining_amount: None,
                reset_time_utc: Some(now_utc + chrono::Duration::minutes(185)),
                reset_in_seconds: Some(185 * 60),
                window_seconds: Some(5 * 3600),
                disabled: false,
                observed_at_utc: Some(now_utc - chrono::Duration::seconds(25)),
                anchor_day_key: None,
                anchor_day_units: None,
                pct_per_usd: None,
                calib_samples: 0,
                calib_ref_fraction: None,
                calib_ref_day_key: None,
                calib_ref_day_units: None,
                projected_remaining_fraction: None,
                delta_units_since_anchor: 0.0,
                rebound_since_utc: None,
                rebound_count: 0,
            },
            QuotaBucket {
                id: "gemini-weekly".to_string(),
                label: "Gemini 7d".to_string(),
                remaining_fraction: Some(0.88),
                remaining_amount: None,
                reset_time_utc: Some(now_utc + chrono::Duration::days(4)),
                reset_in_seconds: Some(4 * 86_400),
                window_seconds: Some(7 * 86_400),
                disabled: false,
                observed_at_utc: Some(now_utc - chrono::Duration::seconds(25)),
                anchor_day_key: None,
                anchor_day_units: None,
                pct_per_usd: None,
                calib_samples: 0,
                calib_ref_fraction: None,
                calib_ref_day_key: None,
                calib_ref_day_units: None,
                projected_remaining_fraction: None,
                delta_units_since_anchor: 0.0,
                rebound_since_utc: None,
                rebound_count: 0,
            },
        ],
    };

    let claude_sl = ClaudeStatuslineSnapshot {
        captured_at_utc: now_utc - chrono::Duration::seconds(45),
        model_id: "claude-opus-4-6".to_string(),
        model_display: "Opus 4.6".to_string(),
        plan_tier: "Claude Max (Demo)".to_string(),
        context_used_pct: Some(41.0),
        context_window_size: Some(200_000),
        session_cost_usd: Some(0.483),
        total_api_duration_ms: Some(36_900),
        total_duration_ms: Some(210_000),
        five_hour: Some(ClaudeRateLimitWindow {
            used_percentage: 34.0,
            resets_at_utc: Some(now_utc + chrono::Duration::minutes(140)),
        }),
        seven_day: Some(ClaudeRateLimitWindow {
            used_percentage: 16.0,
            resets_at_utc: Some(now_utc + chrono::Duration::days(5)),
        }),
        extra_windows: Vec::new(),
    };

    let codex_sl = CodexRateLimitsSnapshot {
        captured_at_utc: now_utc - chrono::Duration::seconds(90),
        limit_id: Some("codex".to_string()),
        limit_name: None,
        plan_type: Some("pro".to_string()),
        primary: Some(CodexRateLimitWindow {
            used_percent: 21.0,
            window_minutes: Some(300),
            resets_at_utc: Some(now_utc + chrono::Duration::minutes(210)),
            resets_in_seconds: None,
        }),
        secondary: Some(CodexRateLimitWindow {
            used_percent: 8.0,
            window_minutes: Some(10_080),
            resets_at_utc: Some(now_utc + chrono::Duration::days(6)),
            resets_in_seconds: None,
        }),
        credits: Some(CodexCreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: Some("18.40".to_string()),
        }),
    };

    let quota_providers = vec![
        agy_sl.to_provider_snapshot(),
        claude_sl.to_provider_snapshot(now_utc),
        codex_sl.to_provider_snapshot(now_utc),
    ];

    let observed_models: Vec<String> = agg.by_model.keys().cloned().collect();
    let mut model_rate_labels = HashMap::new();
    for m in &observed_models {
        if let Some(lbl) = pricing.rate_label(m, Some(today_local)) {
            model_rate_labels.insert(m.clone(), lbl);
        }
    }
    let pricing_rows = pricing.build_table(&observed_models, today_local);

    ScanSnapshot {
        data_dir: PathBuf::from("(Demo Mode)"),
        data_dirs: vec![
            (SourceKind::Cli, PathBuf::from("(Demo) Antigravity")),
            (SourceKind::ClaudeCode, PathBuf::from("(Demo) Claude Code")),
            (SourceKind::Codex, PathBuf::from("(Demo) OpenAI Codex")),
        ],
        sessions,
        agg,
        statusline: Some(agy_sl),
        statusline_changed: false,
        quota_providers,
        budget: BudgetConfig {
            daily_usd: 25.0,
            weekly_usd: 120.0,
            ..Default::default()
        },
        budget_changed: false,
        budget_path: None,
        session_meta: HashMap::new(),
        session_meta_changed: false,
        session_meta_path: None,
        archived_sessions_count: 0,
        archive_enabled: false,
        archive_path: None,
        model_rate_labels,
        pricing_rows,
        pricing_path: None,
        custom_pricing_count: 0,
        pricing_changed: false,
        skipped_empty: 0,
        skipped_lines: 0,
        files_cached: 0,
        files_reparsed: 0,
        scan_ms: 0.2,
        warning: None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_counts_saturate() {
        let mut counts = TokenCounts::default();
        counts.add_call(u64::MAX, 1, 0, 1);
        counts.merge(&counts.clone());
        assert_eq!((counts.input_tokens, counts.peak_context, counts.output_tokens), (u64::MAX, u64::MAX, 2));
    }
    use super::*;
    use crate::sources::decode_file_uri;
    use std::fs;

    #[test]
    fn test_pbtxt_unescape_octal_and_utf8() {
        assert_eq!(parse_pbtxt_title("title:\"黎曼猜想通俗解释\""), "黎曼猜想通俗解释");
        assert_eq!(parse_pbtxt_title("title:\"\\346\\265\\213\\350\\257\\225\""), "测试");
        assert_eq!(parse_pbtxt_title("title:\"Hello \\\"World\\\"\""), "Hello \"World\"");
    }

    #[test]
    fn test_uri_and_formatting() {
        assert_eq!(decode_file_uri("file:///C:/Users/alice/my%20proj"), "C:/Users/alice/my proj");
        assert_eq!(fmt_compact(1_540_000), "1.54M");
        assert_eq!(fmt_commas(1_234_567), "1,234,567");
    }

    #[test]
    fn test_iso_week() {
        let d = NaiveDate::from_ymd_opt(2026, 11, 21).unwrap();
        assert_eq!(iso_week_key(d), "2026-W47");
        assert_eq!(iso_week_range_label("2026-W47"), "11/16 - 11/22");
        assert_eq!(weekday_cn(d), "周六");
    }

    #[test]
    fn test_source_kind_agent_family_and_path_inference() {
        for (kind, s, fam, fam_lbl) in [
            (SourceKind::Cli, "cli", AgentFamily::Antigravity, "Antigravity"),
            (SourceKind::App, "app", AgentFamily::Antigravity, "Antigravity"),
            (SourceKind::Ide, "ide", AgentFamily::Antigravity, "Antigravity"),
            (SourceKind::ClaudeCode, "claude-code", AgentFamily::ClaudeCode, "Claude Code"),
            (SourceKind::Codex, "codex", AgentFamily::Codex, "Codex CLI"),
            (SourceKind::GeminiCli, "gemini-cli", AgentFamily::GeminiCli, "Gemini CLI"),
            (SourceKind::Custom, "custom", AgentFamily::Antigravity, "Antigravity"),
        ] {
            assert_eq!(kind.as_str(), s);
            assert_eq!(SourceKind::from_str_lossy(s), kind);
            assert_eq!(kind.agent_family(), fam);
            assert_eq!(kind.family_label(), fam_lbl);
        }
        assert_eq!(
            SourceKind::infer_from_path(Path::new(r"C:\Users\alice\.claude")),
            SourceKind::ClaudeCode
        );
        assert_eq!(
            SourceKind::infer_from_path(Path::new(r"C:\Users\alice\.codex")),
            SourceKind::Codex
        );
        assert_eq!(
            SourceKind::infer_from_path(Path::new(r"C:\Users\alice\.gemini\tmp")),
            SourceKind::GeminiCli
        );
        assert_eq!(
            SourceKind::infer_from_path(Path::new(r"C:\Users\alice\.gemini\antigravity-cli")),
            SourceKind::Cli
        );
    }

    #[test]
    fn test_reasoning_tokens_has_thinking_and_by_agent_aggregation() {
        let mk_turn = |model: &str, cw: u64, cw1h: u64, out: u64, rt: u64, th: u64| {
            TurnRecord::new(
                1,
                None,
                intern_str_id(model),
                false,
                1_000,
                0,
                cw,
                cw1h,
                out,
                rt,
                0,
                0,
                th,
                None,
                CostBreakdown::default(),
            )
        };

        let t_codex = mk_turn("gpt-5", 0, 0, 800, 500, 0);
        assert!(t_codex.has_thinking());
        let t_plain = mk_turn("gpt-5", 0, 0, 200, 0, 0);
        assert!(!t_plain.has_thinking());

        // Claude 1h cache write pricing: 1M 5m @ $5.00 + 1M 1h @ $8.00 (2x $4.00 base) = $13.00 cache_write
        let cat = PricingCatalog::new(None);
        let t_claude = mk_turn("claude-opus-5-5", 2_000_000, 1_000_000, 0, 0, 0);
        let c = price_turn_record(&cat, "claude-opus-5-5", &t_claude, None);
        assert!((c.cache_write_usd - 13.0).abs() < 1e-6);

        let mut s_agy = SessionInfo {
            conversation_id: "same-id".into(),
            title: "agy".into(),
            workspace: String::new(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![t_plain].into(),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("-"),
            active_duration_secs: 0,
            compaction_count: 0,
            thinking_turns: 0,
        };
        s_agy.recompute_summary();
        s_agy.counts.add_call(1_000, 0, 0, 200);

        let mut s_codex = SessionInfo {
            conversation_id: "same-id".into(),
            title: "codex".into(),
            workspace: String::new(),
            source: SourceKind::Codex,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![t_codex].into(),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("-"),
            active_duration_secs: 0,
            compaction_count: 0,
            thinking_turns: 0,
        };
        s_codex.recompute_summary();
        s_codex.counts.add_call(1_000, 0, 0, 800);

        assert_eq!(s_codex.thinking_turns(), 1);
        let agg = aggregate_sessions(&[s_agy, s_codex]);
        assert_eq!(agg.total_thinking_turns, 1);
        assert_eq!(agg.by_agent.len(), 2);
        assert_eq!(agg.by_agent[&AgentFamily::Antigravity].0, 1);
        assert_eq!(agg.by_agent[&AgentFamily::Codex].0, 1);
        assert_eq!(agg.by_agent[&AgentFamily::Codex].1.output_tokens, 800);
    }

    #[test]
    fn test_primary_model_and_workspace_short() {
        let mut tool_pool = Vec::new();
        let (ts2, tl2) = push_tools_into_pool(&mut tool_pool, &[intern_str_id("read_file")]);
        let mut s = SessionInfo {
            conversation_id: "abc".into(),
            title: "t".into(),
            workspace: "C:/Users/alice/agent-home/".into(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![
                TurnRecord::new(
                    1,
                    None,
                    intern_str_id("(上下文压缩)"),
                    true,
                    5_000,
                    500_000,
                    0,
                    0,
                    6_000,
                    0,
                    0,
                    0,
                    0,
                    None,
                    CostBreakdown::default(),
                ),
                TurnRecord::new(
                    2,
                    None,
                    intern_str_id("gemini-4-neon-xhigh"),
                    false,
                    1_000,
                    100_000,
                    0,
                    0,
                    500,
                    0,
                    ts2,
                    tl2,
                    80,
                    None,
                    CostBreakdown::default(),
                ),
                TurnRecord::new(
                    3,
                    None,
                    intern_str_id("gemini-4-neon-high"),
                    false,
                    500,
                    10_000,
                    0,
                    0,
                    200,
                    0,
                    0,
                    0,
                    0,
                    None,
                    CostBreakdown::default(),
                ),
            ]
            .into(),
            tool_pool: tool_pool.into(),
            counts: TokenCounts::default(),
            models: BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("-"),
            active_duration_secs: 0,
            compaction_count: 0,
            thinking_turns: 0,
        };
        s.recompute_summary();
        assert_eq!(s.primary_model(), "gemini-4-neon-xhigh");
        assert_eq!(s.workspace_short(), "agent-home");
        assert_eq!(s.compaction_count(), 1);
        assert_eq!(workspace_short_name("(未知工作区)"), "");
        assert_eq!(fmt_gap(42), "42s");
        assert_eq!(fmt_gap(250), "4m10s");
        assert_eq!(fmt_gap(3725), "1h02m");
    }

    #[test]
    fn test_cache_miss_stats() {
        let mut s = SessionInfo {
            conversation_id: "m".into(),
            title: "m".into(),
            workspace: "".into(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![
                // Turn 0 cold start is not counted as a multi-turn miss
                TurnRecord::new(
                    1,
                    None,
                    intern_str_id("m"),
                    false,
                    40_000,
                    0,
                    0,
                    0,
                    500,
                    0,
                    0,
                    0,
                    0,
                    None,
                    CostBreakdown::default(),
                ),
                // Normal high hit
                TurnRecord::new(
                    2,
                    None,
                    intern_str_id("m"),
                    false,
                    2_000,
                    40_000,
                    0,
                    0,
                    500,
                    0,
                    0,
                    0,
                    0,
                    None,
                    CostBreakdown::default(),
                ),
                // Big cache miss (>=30K ctx, <50% hit)
                TurnRecord::new(
                    3,
                    None,
                    intern_str_id("m"),
                    false,
                    180_000,
                    5_000,
                    0,
                    0,
                    800,
                    0,
                    0,
                    0,
                    0,
                    None,
                    CostBreakdown::default(),
                ),
            ]
            .into(),
            tool_pool: Arc::from([]),
            counts: TokenCounts::default(),
            models: BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("-"),
            active_duration_secs: 0,
            compaction_count: 0,
            thinking_turns: 0,
        };
        s.recompute_summary();
        assert_eq!(s.cache_miss_stats(), (1, 180_000));
        assert_eq!(s.latest_context(), 185_000);

        let agg = aggregate_sessions(&[s]);
        let mcs = agg.by_model_cache.get("m").expect("model cache stats");
        assert_eq!(mcs.miss_count, 1);
        assert_eq!(mcs.miss_uncached_tokens, 180_000);
        assert_eq!(mcs.multi_turn_calls, 2);
        let mt_rate = mcs.multi_turn_hit_rate().expect("multi-turn rate");
        // (40_000 + 5_000) / (42_000 + 185_000) = 45_000 / 227_000 ≈ 19.82%
        assert!((mt_rate - 19.8237).abs() < 0.05);
        assert!(is_compaction_model(COMPACTION_MODEL_LABEL));
        assert!(is_compaction_model("compaction"));
        assert!(!is_compaction_model("gemini-4-neon-xhigh"));
    }

    #[test]
    fn test_scanner_pricing_compaction_and_override() {
        let base = std::env::temp_dir().join(format!("agy_gauge_price_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let logs = base
            .join("brain")
            .join("sess-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let jsonl = [
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-22T01:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":1000000,"cache_read_tokens":0,"output_tokens":0}"#,
            r#"{"step_index":2,"type":"CHECKPOINT","status":"DONE","created_at":"2026-11-22T01:05:00Z","input_tokens":1000000,"cache_read_tokens":0,"output_tokens":0}"#,
        ]
        .join("\n");
        fs::write(logs.join("transcript.jsonl"), jsonl).unwrap();

        let pricing_path = base.join("pricing.json");
        let mut scanner = IncrementalScanner::new_with_pricing(base.clone(), Some(pricing_path.clone()));
        let snap1 = scanner.scan();
        // Built-in gemini-4-neon input = $3/M -> 2 turns * $3 = $6.00 (checkpoint inherited neon)
        assert!((snap1.agg.total.cost.total_usd() - 6.0).abs() < 1e-6);
        assert_eq!(snap1.agg.total.cost.unpriced_calls, 0);

        // Drop a pricing.json override and verify hot reload on next scan
        fs::write(
            &pricing_path,
            r#"{"models":{"gemini-4-neon":{"input":10.0,"cache_read":0.5,"output":20.0}}}"#,
        )
        .unwrap();
        let snap2 = scanner.scan();
        assert!(snap2.pricing_changed);
        assert_eq!(snap2.custom_pricing_count, 1);
        assert!((snap2.agg.total.cost.total_usd() - 20.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_generation_time_and_speed_from_tool_step_timestamps() {
        let base = std::env::temp_dir().join(format!("agy_gauge_speed_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let logs = base
            .join("brain")
            .join("sess-s")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let jsonl = [
            // Step 1: 2 tool calls; tools stream out at +4 s and +10 s -> gen 10 s, 1000 out -> 100 tok/s
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-22T01:00:00Z","model":"m-fast","input_tokens":10,"cache_read_tokens":0,"output_tokens":1000,"tool_calls":[{"name":"a"},{"name":"b"}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-22T01:00:04Z","content":"{\"step_index\":9,\"type\":\"GENERIC\",\"created_at\":\"2030-01-01T00:00:00Z\"}"}"#,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-22T01:00:10Z","content":"ok"}"#,
            // Step 4: one tool, gen 2 s -> duration known but too short for a speed estimate
            r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-22T01:00:20Z","model":"m-fast","input_tokens":10,"cache_read_tokens":0,"output_tokens":500,"tool_calls":[{"name":"a"}]}"#,
            r#"{"step_index":5,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-22T01:00:22Z","content":"ok"}"#,
            // Step 6: tool step missing (interleaved error) -> unmeasurable
            r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-22T01:01:00Z","model":"m-fast","input_tokens":10,"cache_read_tokens":0,"output_tokens":800,"tool_calls":[{"name":"a"}]}"#,
            r#"{"step_index":7,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","error":"503","created_at":"2026-11-22T01:01:30Z"}"#,
            // Step 8: pure text reply -> no end marker
            r#"{"step_index":8,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-22T01:02:00Z","model":"m-fast","input_tokens":10,"cache_read_tokens":0,"output_tokens":300,"content":"done"}"#,
        ]
        .join("\n");
        fs::write(logs.join("transcript.jsonl"), jsonl).unwrap();

        let mut scanner = IncrementalScanner::new_with_pricing(base.clone(), None);
        let snap = scanner.scan();
        let turns = &snap.sessions[0].turns;
        let by_step = |s: i64| turns.iter().find(|t| t.step_index() == s).unwrap();
        assert_eq!(by_step(1).gen_secs(), Some(10));
        assert_eq!(by_step(1).output_tps(), Some(100.0));
        assert_eq!(by_step(4).gen_secs(), Some(2));
        assert_eq!(by_step(4).output_tps(), None);
        assert_eq!(by_step(6).gen_secs(), None);
        assert_eq!(by_step(8).gen_secs(), None);

        // Per-model speed is token-weighted over measurable calls only
        let mcs = snap.agg.by_model_cache.get("m-fast").unwrap();
        assert_eq!(mcs.speed_calls, 1);
        assert_eq!(mcs.output_tps(), Some(100.0));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_subagent_parent_linking_and_workspace_inheritance() {
        let base = std::env::temp_dir().join(format!("agy_gauge_subagent_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let parent_id = "8c1095e2-1558-4a06-bfde-446204f978aa";
        let child_id = "14ee4713-eb4d-4a3c-b6a9-6745e2e553e2";
        let p_logs = base
            .join("brain")
            .join(parent_id)
            .join(".system_generated")
            .join("logs");
        let c_logs = base
            .join("brain")
            .join(child_id)
            .join(".system_generated")
            .join("logs");
        let cache = base.join("cache");
        fs::create_dir_all(&p_logs).unwrap();
        fs::create_dir_all(&c_logs).unwrap();
        fs::create_dir_all(&cache).unwrap();

        fs::write(
            cache.join("conversation_metadata.json"),
            format!(
                r#"{{"conversations":{{"{parent_id}":{{"summary":{{"Title":"Subvault Review","WorkspaceURIs":["file:///C:/Users/alice/agent-home"]}}}},"{child_id}":{{"is_internal":true}}}}}}"#
            ),
        )
        .unwrap();
        let parent_lines = [
            r#"{"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"<USER_REQUEST>\nReview SubVault\n</USER_REQUEST>"}"#.to_string(),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-22T14:48:00Z","model":"gemini-4-neon-xhigh","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100}"#.to_string(),
            // Reply SYSTEM_MESSAGE sent from child back to parent must NEVER mark parent as a subagent.
            format!(
                r#"{{"step_index":2,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-22T14:50:00Z sender={child_id} priority=MESSAGE_PRIORITY_HIGH content=Subagent finished\n</SYSTEM_MESSAGE>"}}"#
            ),
        ]
        .join("\n");
        fs::write(p_logs.join("transcript.jsonl"), format!("{parent_lines}\n")).unwrap();
        let child_sys = format!(
            r#"{{"step_index":0,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-22T14:48:47Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=You are executing **Wave 2 · Track A** for `SubVault`.\n</SYSTEM_MESSAGE>"}}"#
        );
        let child_turn = r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-22T14:49:00Z","model":"gemini-4-hydrogen-tiered-xhigh","input_tokens":2000,"cache_read_tokens":5000,"output_tokens":300}"#;
        fs::write(c_logs.join("transcript.jsonl"), format!("{child_sys}\n{child_turn}\n")).unwrap();

        let mut scanner = IncrementalScanner::new_with_pricing(base.clone(), None);
        let snap = scanner.scan();
        assert_eq!(snap.sessions.len(), 2);
        let parent = snap
            .sessions
            .iter()
            .find(|s| s.conversation_id == parent_id)
            .unwrap();
        assert!(!parent.is_subagent);
        assert!(parent.parent_id.is_none());
        let child = snap
            .sessions
            .iter()
            .find(|s| s.conversation_id == child_id)
            .unwrap();
        assert!(child.is_subagent);
        assert_eq!(child.parent_id.as_deref(), Some(parent_id));
        assert_eq!(child.parent_title, "Subvault Review");
        assert_eq!(child.workspace, "C:/Users/alice/agent-home");
        assert_eq!(child.title, "You are executing Wave 2 · Track A for SubVault.");
        // Child's tokens are aggregated under the inherited parent workspace, not "(未知工作区)"
        assert!(!snap.agg.by_workspace.contains_key("(未知工作区)"));
        assert_eq!(
            snap.agg
                .by_workspace
                .get("C:/Users/alice/agent-home")
                .unwrap()
                .0,
            2
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_swarm_worker_board_ping_upgrades_to_step1_assignment_without_meta() {
        let base = std::env::temp_dir().join(format!(
            "agy_gauge_swarm_worker_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let parent_id = "ab159572-c4b8-4bd9-86e4-6b4bb34a5129";
        let worker_sys_id = "a6330233-a6c5-4e24-82dc-24e1795519fe";
        let worker_peer_id = "00b0f7b6-2eb8-40c6-ab17-8382ceef722e";
        let other_worker_id = "def33a67-8eec-4265-be5b-85ee403d56d4";
        let worker_early_id = "11e43752-b1f0-4710-9427-1c78a6b3b92b";

        for cid in [parent_id, worker_sys_id, worker_peer_id, worker_early_id] {
            fs::create_dir_all(
                base.join("brain")
                    .join(cid)
                    .join(".system_generated")
                    .join("logs"),
            )
            .unwrap();
        }
        let cache = base.join("cache");
        fs::create_dir_all(&cache).unwrap();
        // Deliberately omit all swarm workers from conversation_metadata.json to simulate
        // live runs before agy flushes metadata cache.
        fs::write(
            cache.join("conversation_metadata.json"),
            format!(
                r#"{{"conversations":{{"{parent_id}":{{"summary":{{"Title":"Swarm Coordinator","WorkspaceURIs":["file:///C:/Users/alice/agent-home"]}}}}}}}}"#
            ),
        )
        .unwrap();

        fs::write(
            base.join("brain")
                .join(parent_id)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl"),
            concat!(
                r#"{"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"<USER_REQUEST>\n/swarm audit repos\n</USER_REQUEST>"}"#,
                "\n",
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T16:38:00Z","model":"gemini-4-neon-xhigh","input_tokens":1000,"cache_read_tokens":0,"output_tokens":120}"#,
                "\n"
            ),
        )
        .unwrap();

        // Worker 1: step=0 sender=system board ping, step=1 real assignment with coordinator UUID & @verifier
        let w1 = [
            r#"{"step_index":0,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"The following is a <SYSTEM_MESSAGE>\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-25T16:38:11Z sender=system priority=MESSAGE_PRIORITY_HIGH content=[swarm] new board message #5\n</SYSTEM_MESSAGE>"}"#.to_string(),
            format!(
                r#"{{"step_index":1,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"The following is a <SYSTEM_MESSAGE>\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-25T16:38:11Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=You have just started. Your assignment (recorded on the board as #5 for @verifier):\n\nYou are the **independent** `verifier` for all repos.\n</SYSTEM_MESSAGE>"}}"#
            ),
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T16:38:16Z","model":"gemini-4-neon-xhigh","input_tokens":1500,"cache_read_tokens":2000,"output_tokens":200}"#.to_string(),
        ]
        .join("\n");
        fs::write(
            base.join("brain")
                .join(worker_sys_id)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl"),
            format!("{w1}\n"),
        )
        .unwrap();

        // Worker 2: step=0 sender=<other-worker-uuid> board ping, step=1 upgrades to root coordinator UUID
        let w2 = [
            format!(
                r#"{{"step_index":0,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-23T18:40:58Z sender={other_worker_id} priority=MESSAGE_PRIORITY_HIGH content=[swarm] new board message #2\n</SYSTEM_MESSAGE>"}}"#
            ),
            format!(
                r#"{{"step_index":1,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-23T18:40:58Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=You have just started. Your assignment (recorded on the board as #2 for @stack-bench):\n\n# Benchmark Engineer\n</SYSTEM_MESSAGE>"}}"#
            ),
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-23T18:41:05Z","model":"gemini-4-neon-xhigh","input_tokens":800,"cache_read_tokens":1200,"output_tokens":100}"#.to_string(),
        ]
        .join("\n");
        fs::write(
            base.join("brain")
                .join(worker_peer_id)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl"),
            format!("{w2}\n"),
        )
        .unwrap();

        // Worker 3: only step=0 board ping before first turn (no meta, no step=1) -> still subagent, never "(未命名会话)"
        let w3 = [
            r#"{"step_index":0,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-25T16:38:12Z sender=system priority=MESSAGE_PRIORITY_HIGH content=[swarm] new board message #6\n</SYSTEM_MESSAGE>"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T16:38:19Z","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":0,"output_tokens":60}"#,
            // Later runtime SYSTEM_MESSAGE after first turn must NOT hijack title or parent
            r#"{"step_index":2,"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-25T16:41:00Z sender=00000000-0000-0000-0000-000000000000 priority=MESSAGE_PRIORITY_HIGH content=[monitor] tick\n</SYSTEM_MESSAGE>"}"#,
        ]
        .join("\n");
        fs::write(
            base.join("brain")
                .join(worker_early_id)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl"),
            format!("{w3}\n"),
        )
        .unwrap();

        let mut scanner = IncrementalScanner::new_with_pricing(base.clone(), None);
        let snap = scanner.scan();
        assert_eq!(snap.sessions.len(), 4);

        let s1 = snap.sessions.iter().find(|s| s.conversation_id == worker_sys_id).unwrap();
        assert!(s1.is_subagent);
        assert_eq!(s1.parent_id.as_deref(), Some(parent_id));
        assert_eq!(s1.parent_title, "Swarm Coordinator");
        assert_eq!(s1.workspace, "C:/Users/alice/agent-home");
        assert_eq!(s1.title, "@verifier · You are the independent verifier for all repos.");

        let s2 = snap.sessions.iter().find(|s| s.conversation_id == worker_peer_id).unwrap();
        assert!(s2.is_subagent);
        assert_eq!(s2.parent_id.as_deref(), Some(parent_id));
        assert_eq!(s2.workspace, "C:/Users/alice/agent-home");
        assert_eq!(s2.title, "@stack-bench · Benchmark Engineer");

        let s3 = snap.sessions.iter().find(|s| s.conversation_id == worker_early_id).unwrap();
        assert!(s3.is_subagent);
        assert!(s3.parent_id.is_none());
        assert_eq!(s3.title, "[swarm] new board message #6");
        assert_ne!(s3.title, "(未命名会话)");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_multi_source_tools_thinking_and_custom_range() {
        let base = std::env::temp_dir().join(format!("agy_gauge_multi_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let cli_dir = base.join("antigravity-cli");
        let app_dir = base.join("antigravity");
        let s1_logs = cli_dir
            .join("brain")
            .join("sess-cli")
            .join(".system_generated")
            .join("logs");
        let s2_logs = app_dir
            .join("brain")
            .join("sess-app")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&s1_logs).unwrap();
        fs::create_dir_all(&s2_logs).unwrap();

        fs::write(
            s1_logs.join("transcript.jsonl"),
            [
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-20T10:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":1000,"cache_read_tokens":2000,"output_tokens":300,"thinking":"step by step","tool_calls":[{"name":"read_file","args":{}},{"name":"run_command","args":{}}]}"#,
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-20T10:02:00Z","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":3000,"output_tokens":200,"tool_calls":[{"name":"read_file","args":{}}]}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        fs::write(
            s2_logs.join("transcript.jsonl"),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-22T10:00:00Z","model":"claude-opus-5-5","input_tokens":2000,"cache_read_tokens":0,"output_tokens":500}"#,
        )
        .unwrap();

        let mut scanner = IncrementalScanner::new_multi(
            vec![(SourceKind::Cli, cli_dir), (SourceKind::App, app_dir)],
            None,
            None,
            None,
            None,
            false,
        );
        let snap = scanner.scan();
        assert_eq!(snap.sessions.len(), 2);
        assert_eq!(snap.agg.by_source.len(), 2);
        assert_eq!(snap.agg.by_agent.len(), 1);
        assert_eq!(snap.agg.by_agent[&AgentFamily::Antigravity].0, 2);
        assert!(!snap.has_non_antigravity());
        assert_eq!(snap.agg.by_tool.get("read_file"), Some(&2));
        assert_eq!(snap.agg.by_tool.get("run_command"), Some(&1));
        assert_eq!(snap.agg.total_thinking_turns, 1);

        let cli_s = snap
            .sessions
            .iter()
            .find(|s| s.conversation_id == "sess-cli")
            .unwrap();
        assert_eq!(cli_s.source, SourceKind::Cli);
        assert_eq!(cli_s.active_duration_secs(), 120);

        let d_only = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let (filtered, f_agg) =
            filter_snapshot_range(&snap, DateScope::Custom, Some(d_only), Some(d_only));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].conversation_id, "sess-cli");
        assert_eq!(f_agg.by_tool.get("read_file"), Some(&2));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_compute_running_hint_thresholds() {
        let now = DateTime::parse_from_rfc3339("2026-11-24T05:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t_30s = now - chrono::Duration::seconds(30);
        let t_120s = now - chrono::Duration::seconds(120);
        let t_300s = now - chrono::Duration::seconds(300);

        assert!(compute_running_hint(true, Some(t_30s), now));
        assert!(compute_running_hint(false, Some(t_30s), now)); // within ACTIVE_MTIME_WINDOW_SECS
        assert!(compute_running_hint(true, Some(t_120s), now)); // RUNNING within RUNNING_STEP_STALE_SECS
        assert!(!compute_running_hint(false, Some(t_120s), now));
        assert!(!compute_running_hint(true, Some(t_300s), now)); // crashed/stale RUNNING > 180s
        assert!(!compute_running_hint(true, None, now));
    }

    #[test]
    fn test_scanner_running_hint_before_fast_path_and_session_meta_integration() {
        let base =
            std::env::temp_dir().join(format!("agy_gauge_meta_run_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let cid = "99999999-aaaa-bbbb-cccc-000000000001";
        let logs = base
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();

        // Trailing GENERIC line has NO `_tokens` (skipped by fast-path) and `status: RUNNING`
        let jsonl = [
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-24T04:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":1000,"cache_read_tokens":2000,"output_tokens":300,"tool_calls":[{"name":"run_command"}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-11-24T04:00:05Z","content":"running tool"}"#,
        ]
        .join("\n");
        let t_path = logs.join("transcript.jsonl");
        fs::write(&t_path, format!("{jsonl}\n")).unwrap();

        let meta_path = base.join("session_meta.json");
        let mut scanner = IncrementalScanner::new_with_pricing(base.clone(), None)
            .with_session_meta(Some(meta_path.clone()));

        let snap1 = scanner.scan();
        assert_eq!(snap1.sessions.len(), 1);
        assert!(snap1.sessions[0].last_file_mtime_utc.is_some());
        assert!(snap1.sessions[0].is_running_hint);
        assert!(snap1.session_meta.is_empty());
        assert!(!snap1.session_meta_changed);
        assert_eq!(snap1.session_meta_path.as_deref(), Some(meta_path.as_path()));

        // Second scan hits incremental file cache cleanly
        let snap_cached = scanner.scan();
        assert_eq!(snap_cached.files_cached, 1);
        assert_eq!(snap_cached.files_reparsed, 0);

        // Toggle pin via scanner helper -> next scan exposes updated session_meta & changed flag
        assert!(scanner.toggle_session_pin(cid).unwrap());
        let snap2 = scanner.scan();
        assert!(snap2.session_meta_changed);
        assert!(snap2.session_meta.get(cid).is_some_and(|m| m.pinned));

        // Subsequent scan with no changes reports session_meta_changed == false
        let snap3 = scanner.scan();
        assert!(!snap3.session_meta_changed);

        // Unpin auto-GCs the entry
        assert!(!scanner.toggle_session_pin(cid).unwrap());
        let snap4 = scanner.scan();
        assert!(snap4.session_meta_changed);
        assert!(snap4.session_meta.is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_local_tz_cache_and_intern_str() {
        let a = intern_str("gemini-4-neon-xhigh");
        let b = intern_str("gemini-4-neon-xhigh");
        assert!(Arc::ptr_eq(&a, &b));

        let mut tz = LocalTzCache::new();
        for ts_str in [
            "2026-01-15T00:00:00Z",
            "2026-03-08T09:59:59Z",
            "2026-03-08T10:00:00Z",
            "2026-07-01T18:30:45Z",
            "2026-11-01T08:30:00Z",
            "2026-11-27T04:15:12Z",
        ] {
            let utc = DateTime::parse_from_rfc3339(ts_str)
                .unwrap()
                .with_timezone(&Utc);
            assert_eq!(tz.to_local(utc), utc.with_timezone(&Local));
        }
    }

    #[test]
    fn test_scan_if_changed_noop_append_and_running_decay() {
        use std::io::Write;

        let base = std::env::temp_dir().join(format!(
            "agy_gauge_scan_delta_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cid = "delta-sess-1";
        let logs = base
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let t_path = logs.join("transcript.jsonl");
        let line1 = r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-26T04:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":1000,"cache_read_tokens":2000,"output_tokens":300}"#;
        fs::write(&t_path, format!("{line1}\n")).unwrap();

        let meta_path = base.join("session_meta.json");
        let mut scanner = IncrementalScanner::new_with_pricing(base.clone(), None)
            .with_session_meta(Some(meta_path));

        let mut snap = scanner.scan();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.agg.total.calls, 1);
        let turns_ptr_before = Arc::as_ptr(&snap.sessions[0].turns);

        // Zero-change poll -> no-op delta, identical Arc pointer!
        let d_noop = scanner.scan_if_changed(&mut snap);
        assert_eq!(
            d_noop,
            ScanDelta {
                changed: false,
                running_changed: false,
                files_reparsed: 0,
            }
        );
        assert_eq!(Arc::as_ptr(&snap.sessions[0].turns), turns_ptr_before);

        // Pin session via session_meta -> updates in place without reparsing files!
        assert!(scanner.toggle_session_pin(cid).unwrap());
        let d_meta = scanner.scan_if_changed(&mut snap);
        assert!(d_meta.changed);
        assert_eq!(d_meta.files_reparsed, 0);
        assert!(snap.session_meta.get(cid).is_some_and(|m| m.pinned));
        assert_eq!(Arc::as_ptr(&snap.sessions[0].turns), turns_ptr_before);

        // Append turn 2 -> detected via byte-offset tailing, files_reparsed == 1.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&t_path).unwrap();
            writeln!(
                f,
                r#"{{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-26T04:01:00Z","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":3000,"output_tokens":200}}"#
            )
            .unwrap();
        }
        let d_append = scanner.scan_if_changed(&mut snap);
        assert!(d_append.changed);
        assert_eq!(d_append.files_reparsed, 1);
        assert_eq!(snap.agg.total.calls, 2);
        assert_eq!(snap.sessions[0].active_duration_secs(), 60);

        // Simulate running-hint expiry in place without any file modification.
        assert!(snap.sessions[0].is_running_hint);
        scanner.active_running[0].mtime_utc =
            Some(Utc::now() - chrono::Duration::seconds(RUNNING_STEP_STALE_SECS + 60));
        let d_decay = scanner.scan_if_changed(&mut snap);
        assert!(!d_decay.changed);
        assert!(d_decay.running_changed);
        assert_eq!(d_decay.files_reparsed, 0);
        assert!(!snap.sessions[0].is_running_hint);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_archive_debounce_flush_and_watched_dirs() {
        use std::io::Write;

        let base = std::env::temp_dir().join(format!(
            "agy_gauge_debounce_watch_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("antigravity-cli");
        let logs = root
            .join("brain")
            .join("deb-sess")
            .join(".system_generated")
            .join("logs");
        let convs_sqlite_dir = root.join("conversations");
        let companion_dir = base.join("companion");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&convs_sqlite_dir).unwrap();
        fs::create_dir_all(&companion_dir).unwrap();

        let t_path = logs.join("transcript.jsonl");
        let arch_path = companion_dir.join("archive.json");
        let pricing_path = companion_dir.join("pricing.json");
        fs::write(
            &t_path,
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-26T04:00:00Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":1000,\"cache_read_tokens\":0,\"output_tokens\":100}\n",
        )
        .unwrap();

        let mut scanner = IncrementalScanner::new_multi(
            vec![(SourceKind::Cli, root.clone())],
            Some(pricing_path),
            None,
            None,
            Some(arch_path.clone()),
            true,
        );

        // watched_dirs must include brain + companion dir, and NEVER conversations/ (SQLite WAL)!
        let watched = scanner.watched_dirs();
        assert!(watched.iter().any(|p| p == &root.join("brain")));
        assert!(watched.iter().any(|p| p == &companion_dir));
        assert!(!watched.iter().any(|p| p == &convs_sqlite_dir));

        // First dirty scan persists into monthly shard archive/2026-11.json immediately.
        let shard_2026_11 = companion_dir.join("archive").join("2026-11.json");
        let mut snap = scanner.scan();
        assert_eq!(snap.agg.total.calls, 1);
        let raw1: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&shard_2026_11).unwrap()).unwrap();
        assert_eq!(raw1["schema_version"], 1);
        assert_eq!(raw1["sessions"]["deb-sess"]["turns"].as_array().unwrap().len(), 1);

        // Append turn 2 immediately (<120s debounce): in-memory snapshot updates, disk write deferred!
        {
            let mut f = fs::OpenOptions::new().append(true).open(&t_path).unwrap();
            writeln!(
                f,
                r#"{{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-26T04:02:00Z","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":1000,"output_tokens":50}}"#
            )
            .unwrap();
        }
        let d = scanner.scan_if_changed(&mut snap);
        assert!(d.changed);
        assert_eq!(snap.agg.total.calls, 2);
        let raw2: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&shard_2026_11).unwrap()).unwrap();
        assert_eq!(
            raw2["sessions"]["deb-sess"]["turns"].as_array().unwrap().len(),
            1,
            "second write within 120s should be debounced"
        );

        // Explicit flush_archive writes turn 2 immediately!
        scanner.flush_archive();
        let raw3: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&shard_2026_11).unwrap()).unwrap();
        assert_eq!(raw3["sessions"]["deb-sess"]["turns"].as_array().unwrap().len(), 2);

        drop(scanner);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_filter_snapshot_range_pruning_and_arc_reuse() {
        let base = std::env::temp_dir().join(format!(
            "agy_gauge_filter_arc_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let s1_logs = base
            .join("brain")
            .join("sess-whole")
            .join(".system_generated")
            .join("logs");
        let s2_logs = base
            .join("brain")
            .join("sess-straddle")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&s1_logs).unwrap();
        fs::create_dir_all(&s2_logs).unwrap();

        fs::write(
            s1_logs.join("transcript.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-20T06:00:00Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":1000,\"cache_read_tokens\":0,\"output_tokens\":200}\n",
        )
        .unwrap();
        fs::write(
            s2_logs.join("transcript.jsonl"),
            [
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-18T06:00:00Z","model":"claude-opus-5-5","input_tokens":500,"cache_read_tokens":0,"output_tokens":100}"#,
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-20T08:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":800,"cache_read_tokens":0,"output_tokens":150,"thinking":"yes"}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let mut scanner = IncrementalScanner::new_with_pricing(base.clone(), None);
        let snap = scanner.scan();
        let orig_whole = snap
            .sessions
            .iter()
            .find(|s| s.conversation_id == "sess-whole")
            .unwrap();

        let d20 = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let (filtered, f_agg) =
            filter_snapshot_range(&snap, DateScope::Custom, Some(d20), Some(d20));
        assert_eq!(filtered.len(), 2);
        assert_eq!(f_agg.total.calls, 2);

        let f_whole = filtered
            .iter()
            .find(|s| s.conversation_id == "sess-whole")
            .unwrap();
        assert!(
            Arc::ptr_eq(&orig_whole.turns, &f_whole.turns),
            "wholly-in-range session should reuse Arc<[TurnRecord]> without cloning turns"
        );

        let f_straddle = filtered
            .iter()
            .find(|s| s.conversation_id == "sess-straddle")
            .unwrap();
        assert_eq!(f_straddle.turns.len(), 1);
        assert_eq!(f_straddle.primary_model(), "gemini-4-neon-xhigh");
        assert_eq!(f_straddle.thinking_turns(), 1);
        assert_eq!(f_straddle.active_duration_secs(), 15);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_scan_with_hints_single_file_companion_delete_overflow_and_expire_only() {
        use std::io::Write;

        let base = std::env::temp_dir().join(format!(
            "agy_gauge_hints_r2_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("antigravity-cli");
        let s1_logs = root
            .join("brain")
            .join("hint-s1")
            .join(".system_generated")
            .join("logs");
        let s2_logs = root
            .join("brain")
            .join("hint-s2")
            .join(".system_generated")
            .join("logs");
        let ann_dir = root.join("annotations");
        let comp_dir = base.join("companion");
        fs::create_dir_all(&s1_logs).unwrap();
        fs::create_dir_all(&s2_logs).unwrap();
        fs::create_dir_all(&ann_dir).unwrap();
        fs::create_dir_all(&comp_dir).unwrap();

        let t1 = s1_logs.join("transcript.jsonl");
        let t2 = s2_logs.join("transcript.jsonl");
        let sl_path = comp_dir.join("statusline_state.json");
        let meta_path = comp_dir.join("session_meta.json");

        fs::write(
            &t1,
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-27T01:00:00Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":1000,\"cache_read_tokens\":0,\"output_tokens\":200}\n",
        )
        .unwrap();
        fs::write(
            &t2,
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-27T01:05:00Z\",\"model\":\"claude-opus-5-5\",\"input_tokens\":500,\"cache_read_tokens\":0,\"output_tokens\":100}\n",
        )
        .unwrap();

        let mut scanner = IncrementalScanner::new_multi(
            vec![(SourceKind::Cli, root.clone())],
            None,
            Some(sl_path.clone()),
            None,
            None,
            false,
        )
        .with_session_meta(Some(meta_path));

        let mut snap = scanner.scan();
        assert_eq!(snap.sessions.len(), 2);
        assert_eq!(snap.agg.total.calls, 2);
        let s2_turns_ptr = Arc::as_ptr(
            &snap
                .sessions
                .iter()
                .find(|s| s.conversation_id == "hint-s2")
                .unwrap()
                .turns,
        );

        // 1) Companion-only hint (`has_companion_change: true`, empty `paths`):
        // refreshes statusline in place with 0 adapter scans!
        fs::write(
            &sl_path,
            r#"{"schema_version":1,"captured_at":"2026-11-27T01:10:00Z","payload":{"model":{"display_name":"Gemini 4 Neon"},"context_window":{"used_percentage":42.0},"quota":{}}}"#,
        )
        .unwrap();
        let d_comp = scanner.scan_with_hints(
            &mut snap,
            &ScanHints {
                paths: Vec::new(),
                overflow: false,
                has_companion_change: true,
            },
        );
        assert!(d_comp.changed);
        assert_eq!(d_comp.files_reparsed, 0);
        assert!(snap.statusline_changed);
        assert_eq!(
            snap.statusline.as_ref().map(|s| s.model_display.as_str()),
            Some("Gemini 4 Neon")
        );

        // 2) Targeted single-file append hint on s1 -> reparses ONLY s1 via AdapterPoll::Delta,
        // leaving s2's single shared priced Arc<[TurnRecord]> pointer untouched!
        {
            let mut f = fs::OpenOptions::new().append(true).open(&t1).unwrap();
            writeln!(
                f,
                r#"{{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-27T01:12:00Z","model":"gemini-4-neon-xhigh","input_tokens":800,"cache_read_tokens":1000,"output_tokens":150}}"#
            )
            .unwrap();
        }
        let d_single = scanner.scan_with_hints(
            &mut snap,
            &ScanHints {
                paths: vec![t1.clone()],
                overflow: false,
                has_companion_change: false,
            },
        );
        assert!(d_single.changed);
        assert_eq!(d_single.files_reparsed, 1);
        assert_eq!(snap.agg.total.calls, 3);
        let s2_after_ptr = Arc::as_ptr(
            &snap
                .sessions
                .iter()
                .find(|s| s.conversation_id == "hint-s2")
                .unwrap()
                .turns,
        );
        assert_eq!(s2_turns_ptr, s2_after_ptr);

        // 3) Targeted annotation update on s1 -> updates title via Delta with 0 transcript reparses!
        let ann1 = ann_dir.join("hint-s1.pbtxt");
        fs::write(&ann1, "title:\"Hinted Title\"\n").unwrap();
        let d_ann = scanner.scan_with_hints(
            &mut snap,
            &ScanHints {
                paths: vec![ann1],
                overflow: false,
                has_companion_change: false,
            },
        );
        assert!(d_ann.changed);
        assert_eq!(d_ann.files_reparsed, 0);
        assert_eq!(
            snap.sessions
                .iter()
                .find(|s| s.conversation_id == "hint-s1")
                .unwrap()
                .title,
            "Hinted Title"
        );

        // 4) Zero-syscall expire_running_hints_only clears stale running hints in place!
        assert!(snap.sessions.iter().any(|s| s.is_running_hint));
        for e in &mut scanner.active_running {
            e.mtime_utc = Some(Utc::now() - chrono::Duration::seconds(RUNNING_STEP_STALE_SECS + 60));
        }
        assert!(scanner.expire_running_hints_only(&mut snap));
        assert!(snap.sessions.iter().all(|s| !s.is_running_hint));
        assert!(!scanner.expire_running_hints_only(&mut snap));

        // 4.5) Non-whitelisted Antigravity internal files (`messages/*.json`, `swarm/board.jsonl`,
        // `*.metadata.json`, `cache/last_conversations.json`) must be ignored by `poll_hinted`
        // without triggering a full fallback sweep (even if an unhinted file changed on disk!).
        let msg_json = root
            .join("brain")
            .join("hint-s1")
            .join(".system_generated")
            .join("messages")
            .join("read.json");
        let swarm_jsonl = root
            .join("brain")
            .join("hint-s1")
            .join(".system_generated")
            .join("swarm")
            .join("board.jsonl");
        let meta_json = root.join("brain").join("hint-s1").join("plan.md.metadata.json");
        let last_conv_json = root.join("cache").join("last_conversations.json");
        // Mutate s2 on disk without hinting s2: if poll_hinted fell back to full sweep, s2 would reparse!
        {
            let mut f = fs::OpenOptions::new().append(true).open(&t2).unwrap();
            writeln!(
                f,
                r#"{{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-27T01:15:00Z","model":"claude-opus-5-5","input_tokens":100,"cache_read_tokens":0,"output_tokens":50}}"#
            )
            .unwrap();
        }
        let d_noise = scanner.scan_with_hints(
            &mut snap,
            &ScanHints {
                paths: vec![msg_json, swarm_jsonl, meta_json, last_conv_json],
                overflow: false,
                has_companion_change: false,
            },
        );
        assert!(
            !d_noise.changed && d_noise.files_reparsed == 0,
            "non-whitelisted Antigravity files must not trigger a fallback full sweep"
        );
        assert_eq!(snap.agg.total.calls, 3, "unhinted s2 append must NOT have been swept");

        // 5) Deletion hint falls back cleanly to full sweep and evicts deleted s2!
        fs::remove_file(&t2).unwrap();
        let d_del = scanner.scan_with_hints(
            &mut snap,
            &ScanHints {
                paths: vec![t2],
                overflow: false,
                has_companion_change: false,
            },
        );
        assert!(d_del.changed);
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].conversation_id, "hint-s1");

        // 6) Overflow hint falls back cleanly to scan_if_changed (no-op when nothing changed).
        let d_ov = scanner.scan_with_hints(
            &mut snap,
            &ScanHints {
                paths: Vec::new(),
                overflow: true,
                has_companion_change: false,
            },
        );
        assert!(!d_ov.changed);
        assert_eq!(d_ov.files_reparsed, 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_fast_aggregate_non_interned_dups_many_tools_and_tls_intern_identity() {
        // Verify TLS-cached `intern_str` returns globally identical `Arc::ptr_eq` pointers across threads.
        let main_ptr = intern_str("tls-parity-model-v1");
        let worker_ptr = std::thread::spawn(|| intern_str("tls-parity-model-v1"))
            .join()
            .unwrap();
        assert!(Arc::ptr_eq(&main_ptr, &worker_ptr));

        // Build >70 distinct tools AND repeated tool names to verify exact StrId deduplication.
        let ts1 = DateTime::parse_from_rfc3339("2026-11-26T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ts2 = DateTime::parse_from_rfc3339("2026-11-27T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mut pool: Vec<StrId> = Vec::new();
        let mut many_tools: Vec<StrId> = (0..75)
            .map(|i| intern_str_id(&format!("tool_{i:02}")))
            .collect();
        many_tools.push(intern_str_id("tool_00"));
        let (ts_1, tl_1) = push_tools_into_pool(&mut pool, &many_tools);
        let (ts_2, tl_2) = push_tools_into_pool(&mut pool, &[intern_str_id("tool_00")]);

        let t1 = TurnRecord::new(
            1,
            Some(ts1),
            intern_str_id("dup-model-a"),
            false,
            1000,
            5000,
            0,
            0,
            200,
            0,
            ts_1,
            tl_1,
            10,
            Some(4),
            CostBreakdown::default(),
        );
        let t2 = TurnRecord::new(
            2,
            Some(ts2),
            intern_str_id("dup-model-a"),
            false,
            50_000,
            10_000,
            0,
            0,
            300,
            0,
            ts_2,
            tl_2,
            0,
            Some(6),
            CostBreakdown::default(),
        );

        let mut counts = TokenCounts::default();
        counts.add_call(1000, 5000, 0, 200);
        counts.add_call(50_000, 10_000, 0, 300);

        let s = SessionInfo {
            conversation_id: "agg-edge".into(),
            title: "agg".into(),
            workspace: "C:/repo".into(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![t1, t2].into(),
            tool_pool: pool.into(),
            counts,
            models: BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("dup-model-a"),
            active_duration_secs: 600,
            compaction_count: 0,
            thinking_turns: 1,
        };

        let agg = aggregate_sessions(&[s]);
        assert_eq!(agg.by_model.len(), 1);
        assert_eq!(agg.by_model["dup-model-a"].calls, 2);
        assert_eq!(agg.by_model["dup-model-a"].input_tokens, 51_000);
        assert_eq!(agg.by_tool.len(), 75);
        assert_eq!(agg.by_tool["tool_00"], 3);
        assert_eq!(agg.by_tool["tool_74"], 1);
        assert_eq!(agg.by_day.len(), 2);
        assert_eq!(agg.total_thinking_turns, 1);
        let mcs = &agg.by_model_cache["dup-model-a"];
        assert_eq!(mcs.miss_count, 1);
        assert_eq!(mcs.speed_calls, 2);
        assert_eq!(mcs.speed_gen_secs, 10);
        assert_eq!(mcs.speed_output_tokens, 500);
    }

    #[test]
    fn test_compact_turn_record_size_copy_str_id_and_tool_pool_bounds() {
        assert!(
            std::mem::size_of::<TurnRecord>() <= 72,
            "TurnRecord grew to {} bytes (budget <= 72 B)",
            std::mem::size_of::<TurnRecord>()
        );
        assert!(
            !std::mem::needs_drop::<TurnRecord>(),
            "TurnRecord must be Copy with zero drop glue"
        );
        assert_eq!(std::mem::size_of::<StrId>(), 2);

        // Concurrent cross-thread interning & resolution identity
        let a = intern_str_id("phase5-concurrent-model");
        let b = std::thread::spawn(|| {
            let id = intern_str_id("phase5-concurrent-model");
            assert_eq!(id.as_str(), "phase5-concurrent-model");
            id
        })
        .join()
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(a.as_str(), "phase5-concurrent-model");
        assert_eq!(StrId::EMPTY.as_str(), "");
        assert_eq!(StrId::UNKNOWN.as_str(), "unknown");
        assert_eq!(StrId::OVERFLOW.as_str(), "other");

        // Oversized UTF-8 string truncation safety (multi-byte CJK boundary)
        let giant = "测".repeat(150); // 450 bytes > STR_ID_MAX_BYTES (256)
        let gid = intern_str_id(&giant);
        assert!(gid.as_str().len() <= STR_ID_MAX_BYTES);
        assert!(giant.starts_with(gid.as_str()));

        // Out-of-bounds tool span safely yields empty slice without panicking
        let mut bad_turn = TurnRecord::default();
        bad_turn.set_tool_span(999, 5);
        assert!(turn_tool_ids_from_pool(&[a], &bad_turn).is_empty());

        let mut pool = Vec::new();
        let (start, len) = push_tools_into_pool(
            &mut pool,
            &[intern_str_id("read_file"), intern_str_id("edit_file")],
        );
        let mut good_turn = TurnRecord::default();
        good_turn.set_tool_span(start, len);
        let sess = SessionInfo {
            conversation_id: "bounds".into(),
            title: String::new(),
            workspace: String::new(),
            source: SourceKind::Cli,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: vec![good_turn, bad_turn].into(),
            tool_pool: pool.into(),
            counts: TokenCounts::default(),
            models: BTreeSet::new(),
            first_time: None,
            last_time: None,
            last_file_mtime_utc: None,
            is_running_hint: false,
            primary_model: intern_str("-"),
            active_duration_secs: 0,
            compaction_count: 0,
            thinking_turns: 0,
        };
        assert_eq!(sess.join_turn_tools(&sess.turns[0], ", "), "read_file, edit_file");
        assert_eq!(sess.join_turn_tools(&sess.turns[1], ", "), "");
    }

    #[test]
    fn test_summary_only_full_parity_tail_and_reprice() {
        let base = std::env::temp_dir().join(format!(
            "agy_gauge_summary_parity_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        // Session 1: multi-day, tiered >200K gemini-3.1-pro, checkpoint inheriting model, tools + GENERIC gen_secs, thinking
        let s1_logs = base
            .join("brain")
            .join("sess-parent-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&s1_logs).unwrap();
        let now_iso = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let s1_tpath = s1_logs.join("transcript.jsonl");
        let s1_body = format!(
            concat!(
                "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-11-26T02:00:00Z\",\"content\":\"Build feature\"}}\n",
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-26T02:00:10Z\",\"model\":\"gemini-3.1-pro\",\"input_tokens\":50000,\"cache_read_tokens\":100000,\"output_tokens\":800,\"thinking\":\"think-a\",\"tool_calls\":[{{\"name\":\"read_file\",\"args\":{{\"p\":\"a\"}}}}]}}\n",
                "{{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-11-26T02:00:16Z\",\"content\":\"ok\"}}\n",
                "{{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-26T02:05:10Z\",\"model\":\"gemini-3.1-pro\",\"input_tokens\":60000,\"cache_read_tokens\":190000,\"output_tokens\":1200,\"tool_calls\":[{{\"name\":\"edit_file\",\"args\":{{}}}},{{\"name\":\"run_command\",\"args\":{{}}}}]}}\n",
                "{{\"step_index\":4,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-11-26T02:05:15Z\"}}\n",
                "{{\"step_index\":5,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-11-26T02:05:22Z\"}}\n",
                "{{\"step_index\":6,\"type\":\"CHECKPOINT\",\"status\":\"DONE\",\"created_at\":\"2026-11-27T03:00:00Z\",\"model\":null,\"input_tokens\":12000,\"cache_read_tokens\":30000,\"output_tokens\":500}}\n",
                "{{\"step_index\":7,\"type\":\"PLANNER_RESPONSE\",\"status\":\"RUNNING\",\"created_at\":\"{now}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":8000,\"cache_read_tokens\":140000,\"output_tokens\":600,\"thinking\":\"deep\",\"tool_calls\":[{{\"name\":\"write_file\",\"args\":{{}}}}]}}\n"
            ),
            now = now_iso
        );
        fs::write(&s1_tpath, &s1_body).unwrap();

        // Session 2: subagent linked to sess-parent-1
        let s2_logs = base
            .join("brain")
            .join("sess-sub-2")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&s2_logs).unwrap();
        let s2_body = concat!(
            "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"created_at\":\"2026-11-26T02:01:00Z\",\"content\":\"[Message] sender=sess-parent-1 content=Investigate module\"}\n",
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-26T02:01:10Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":2000,\"cache_read_tokens\":10000,\"output_tokens\":300}\n",
        );
        fs::write(s2_logs.join("transcript.jsonl"), s2_body).unwrap();

        // Annotations + metadata
        fs::create_dir_all(base.join("annotations")).unwrap();
        fs::write(
            base.join("annotations").join("sess-parent-1.pbtxt"),
            "title:\"Parent Feature Title\"\n",
        )
        .unwrap();
        fs::create_dir_all(base.join("cache")).unwrap();
        fs::write(
            base.join("cache").join("conversation_metadata.json"),
            r#"{"sess-parent-1":{"title":"Meta Title","workspace":"C:/work/demo"}}"#,
        )
        .unwrap();

        let pricing_path = base.join("pricing_override.json");
        let mut full_scanner = IncrementalScanner::new_multi(
            vec![(SourceKind::Cli, base.clone())],
            Some(pricing_path.clone()),
            None,
            None,
            None,
            false,
        );
        let mut sum_scanner = IncrementalScanner::new_multi(
            vec![(SourceKind::Cli, base.clone())],
            Some(pricing_path),
            None,
            None,
            None,
            false,
        );
        sum_scanner.set_summary_only(true);
        assert!(sum_scanner.is_summary_only());

        let mut full_snap = full_scanner.scan();
        let mut sum_snap = sum_scanner.scan();

        let assert_parity = |a: &ScanSnapshot, b: &ScanSnapshot| {
            assert_eq!(a.sessions.len(), b.sessions.len());
            assert_eq!(a.agg.total.calls, b.agg.total.calls);
            assert_eq!(a.agg.total.input_tokens, b.agg.total.input_tokens);
            assert_eq!(a.agg.total.cache_read_tokens, b.agg.total.cache_read_tokens);
            assert_eq!(a.agg.total.cache_write_tokens, b.agg.total.cache_write_tokens);
            assert_eq!(a.agg.total.output_tokens, b.agg.total.output_tokens);
            assert_eq!(a.agg.total.peak_context, b.agg.total.peak_context);
            assert!(
                (a.agg.total.cost.total_usd() - b.agg.total.cost.total_usd()).abs() < 1e-9,
                "total USD mismatch: full={} sum={}",
                a.agg.total.cost.total_usd(),
                b.agg.total.cost.total_usd()
            );
            assert_eq!(a.agg.by_day.len(), b.agg.by_day.len());
            for (day, tc_a) in &a.agg.by_day {
                let tc_b = &b.agg.by_day[day];
                assert_eq!(tc_a.calls, tc_b.calls, "day {day} calls");
                assert_eq!(tc_a.total_tokens(), tc_b.total_tokens(), "day {day} tokens");
                assert!(
                    (tc_a.cost.total_usd() - tc_b.cost.total_usd()).abs() < 1e-6,
                    "day {day} cost: full={} sum={}",
                    tc_a.cost.total_usd(),
                    tc_b.cost.total_usd()
                );
            }
            assert_eq!(a.agg.by_week.len(), b.agg.by_week.len());
            for (wk, tc_a) in &a.agg.by_week {
                let tc_b = &b.agg.by_week[wk];
                assert_eq!(tc_a.total_tokens(), tc_b.total_tokens(), "week {wk} tokens");
                assert!((tc_a.cost.total_usd() - tc_b.cost.total_usd()).abs() < 1e-6);
            }
            assert_eq!(a.agg.by_model.len(), b.agg.by_model.len());
            assert_eq!(a.agg.total_thinking_turns, b.agg.total_thinking_turns);
            assert_eq!(a.agg.total_active_secs, b.agg.total_active_secs);

            for (sa, sb) in a.sessions.iter().zip(b.sessions.iter()) {
                assert_eq!(sa.conversation_id, sb.conversation_id);
                assert_eq!(sa.title, sb.title);
                assert_eq!(sa.workspace, sb.workspace);
                assert_eq!(sa.is_subagent, sb.is_subagent);
                assert_eq!(sa.parent_id, sb.parent_id);
                assert_eq!(sa.parent_title, sb.parent_title);
                assert_eq!(sa.primary_model, sb.primary_model);
                assert_eq!(sa.first_time, sb.first_time);
                assert_eq!(sa.last_time, sb.last_time);
                assert_eq!(sa.latest_context(), sb.latest_context());
                assert_eq!(sa.is_running_hint, sb.is_running_hint);
                assert_eq!(sa.compaction_count, sb.compaction_count);
                assert_eq!(sa.thinking_turns, sb.thinking_turns);
                assert_eq!(sa.active_duration_secs, sb.active_duration_secs);
                assert_eq!(sa.counts.calls, sb.counts.calls);
                assert!((sa.counts.cost.total_usd() - sb.counts.cost.total_usd()).abs() < 1e-9);
                // Crucial memory invariant: summary_only keeps at most 1 turn with empty tool span!
                assert!(sb.turns.len() <= 1);
                assert!(sb.tool_pool.is_empty());
                if let Some(last) = sb.turns.last() {
                    assert!(!last.has_tools());
                }
            }
        };

        assert_parity(&full_snap, &sum_snap);
        assert!(sum_snap.sessions.iter().any(|s| s.conversation_id == "sess-parent-1" && s.is_running_hint));

        // Incremental tail append on active transcript
        let appended = format!(
            "{s1_body}{{\"step_index\":8,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"{now}\"}}\n{{\"step_index\":9,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{now}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":4000,\"cache_read_tokens\":160000,\"output_tokens\":900}}\n",
            now = now_iso
        );
        fs::write(&s1_tpath, appended).unwrap();
        let d_full = full_scanner.scan_if_changed(&mut full_snap);
        let d_sum = sum_scanner.scan_if_changed(&mut sum_snap);
        assert!(d_full.changed);
        assert!(d_sum.changed);
        assert_parity(&full_snap, &sum_snap);

        // Live custom pricing rule update must reprice summary_only identically!
        let custom_rate = ModelRate::new(10.0, 1.0, 10.0, 40.0);
        full_scanner
            .upsert_pricing_rule("gemini-4-neon-xhigh", custom_rate)
            .unwrap();
        sum_scanner
            .upsert_pricing_rule("gemini-4-neon-xhigh", custom_rate)
            .unwrap();
        let _ = full_scanner.scan_if_changed(&mut full_snap);
        let _ = sum_scanner.scan_if_changed(&mut sum_snap);
        assert_parity(&full_snap, &sum_snap);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_summary_only_streaming_archive_passthrough_lossless() {
        let base = std::env::temp_dir().join(format!(
            "agy_gauge_summary_arch_pt_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        let hist_logs = base
            .join("brain")
            .join("hist-1")
            .join(".system_generated")
            .join("logs");
        let active_logs = base
            .join("brain")
            .join("active-2")
            .join(".system_generated")
            .join("logs");
        let pruned_logs = base
            .join("brain")
            .join("pruned-3")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&hist_logs).unwrap();
        fs::create_dir_all(&active_logs).unwrap();
        fs::create_dir_all(&pruned_logs).unwrap();

        fs::write(
            hist_logs.join("transcript.jsonl"),
            concat!(
                "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-25T01:00:00Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":1000,\"cache_read_tokens\":5000,\"output_tokens\":200,\"thinking\":\"abcde\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{}},{\"name\":\"edit_file\",\"args\":{}}]}\n",
                "{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-11-25T01:00:04Z\"}\n",
                "{\"step_index\":3,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-11-25T01:00:09Z\"}\n",
                "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-25T01:01:00Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":1500,\"cache_read_tokens\":8000,\"output_tokens\":350,\"tool_calls\":[{\"name\":\"run_command\",\"args\":{}}]}\n",
                "{\"step_index\":5,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-11-25T01:01:06Z\"}\n",
            ),
        )
        .unwrap();
        let active_path = active_logs.join("transcript.jsonl");
        let active_v1 = "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-27T02:00:00Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":500,\"cache_read_tokens\":2000,\"output_tokens\":100,\"tool_calls\":[{\"name\":\"read_file\",\"args\":{}}]}\n";
        fs::write(&active_path, active_v1).unwrap();
        fs::write(
            pruned_logs.join("transcript.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-20T01:00:00Z\",\"model\":\"claude-opus-5-5\",\"input_tokens\":3000,\"cache_read_tokens\":9000,\"output_tokens\":400,\"tool_calls\":[{\"name\":\"search_web\",\"args\":{}}]}\n",
        )
        .unwrap();

        let archive_path = base.join("archive.json");
        // Seed initial archive.json using full-turn scanner, then prune `pruned-3` from disk.
        {
            let mut seed = IncrementalScanner::new_multi(
                vec![(SourceKind::Cli, base.clone())],
                None,
                None,
                None,
                Some(archive_path.clone()),
                true,
            );
            let _ = seed.scan();
            seed.flush_archive();
        }
        fs::remove_dir_all(base.join("brain").join("pruned-3")).unwrap();

        // Now run in `summary_only` pill mode: verify backfill + clean initial state + dirty append flush!
        {
            let mut pill = IncrementalScanner::new_multi(
                vec![(SourceKind::Cli, base.clone())],
                None,
                None,
                None,
                Some(archive_path.clone()),
                true,
            );
            pill.set_summary_only(true);
            let mut snap = pill.scan();
            assert_eq!(snap.sessions.len(), 3);
            assert_eq!(snap.archived_sessions_count, 1);
            for s in &snap.sessions {
                assert!(s.turns.len() <= 1, "summary_only must not retain historical turns");
                assert!(s.tool_pool.is_empty());
                if let Some(t) = s.turns.last() {
                    assert!(!t.has_tools());
                }
            }
            // Append a second turn with a tool call to `active-2`, scan, and flush via streaming pass-through!
            let active_v2 = format!(
                "{active_v1}{{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-11-27T02:02:00Z\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":700,\"cache_read_tokens\":4000,\"output_tokens\":250,\"tool_calls\":[{{\"name\":\"write_file\",\"args\":{{}}}}]}}\n"
            );
            fs::write(&active_path, active_v2).unwrap();
            let delta = pill.scan_if_changed(&mut snap);
            assert!(delta.changed);
            pill.flush_archive();
        }

        // Verify the resulting `archive.json` in a full-turn UsageArchive (empty live set -> loads ALL 3!)
        let pricing = PricingCatalog::new(None);
        let mut verify_arch = UsageArchive::new(Some(archive_path), true);
        let all = verify_arch.sync_and_backfill(&[], &pricing, false);
        assert_eq!(all.len(), 3);

        let h1 = all.iter().find(|s| s.conversation_id == "hist-1").unwrap();
        assert_eq!(h1.turns.len(), 2);
        assert_eq!(h1.turns[0].thinking_chars(), 5);
        assert_eq!(h1.turns[0].gen_secs(), Some(9));
        assert_eq!(h1.turns[0].tool_count(), 2);
        assert_eq!(h1.turns[1].gen_secs(), Some(6));
        assert_eq!(
            h1.turn_tool_names(&h1.turns[1]).collect::<Vec<_>>(),
            vec!["run_command"]
        );

        let p3 = all.iter().find(|s| s.conversation_id == "pruned-3").unwrap();
        assert_eq!(p3.turns.len(), 1);
        assert_eq!(
            p3.turn_tool_names(&p3.turns[0]).collect::<Vec<_>>(),
            vec!["search_web"]
        );
        assert_eq!(p3.turns[0].output_tokens(), 400);

        let a2 = all.iter().find(|s| s.conversation_id == "active-2").unwrap();
        assert_eq!(a2.turns.len(), 2);
        assert_eq!(
            a2.turn_tool_names(&a2.turns[0]).collect::<Vec<_>>(),
            vec!["read_file"]
        );
        assert_eq!(
            a2.turn_tool_names(&a2.turns[1]).collect::<Vec<_>>(),
            vec!["write_file"]
        );
        assert_eq!(a2.turns[1].output_tokens(), 250);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_scanner_live_quota_projection_summary_vs_full_parity() {
        let base = std::env::temp_dir().join(format!(
            "gauge_scanner_quota_proj_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cli_root = base.join("antigravity-cli");
        let coord_logs = cli_root
            .join("brain")
            .join("coord-1")
            .join(".system_generated")
            .join("logs");
        let worker_logs = cli_root
            .join("brain")
            .join("worker-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&coord_logs).unwrap();
        fs::create_dir_all(&worker_logs).unwrap();

        let now_utc = Utc::now();
        let today_key = Local::now().date_naive().format("%Y-%m-%d").to_string();
        let ts = now_utc.to_rfc3339();
        let reset_ts = (now_utc + chrono::Duration::hours(4)).to_rfc3339();

        // Coordinator turn: 500k input @ $3/M = $1.50 builtin canonical units.
        fs::write(
            coord_logs.join("transcript.jsonl"),
            format!(
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{ts}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":500000,\"cache_read_tokens\":0,\"output_tokens\":0}}\n"
            ),
        )
        .unwrap();

        // Statusline anchored right after coordinator turn (`anchor_day_units = 1.50`, `pct_per_usd = 4.0`, official `50%`).
        let sl_path = base.join("statusline_state.json");
        fs::write(
            &sl_path,
            format!(
                r#"{{"schema_version":1,"captured_at":"{ts}","payload":{{"plan_tier":"Google AI Pro","model":{{"display_name":"Gemini 4 Neon (XHigh)"}},"agent_state":"working","quota":{{"gemini-5h":{{"remaining_fraction":0.50,"reset_time":"{reset_ts}","observed_at":"{ts}","anchor_day_key":"{today_key}","anchor_day_units":1.5,"pct_per_usd":4.0,"calib_samples":2}}}}}}}}"#
            ),
        )
        .unwrap();

        // Custom pricing.json overrides gemini-4-neon to $0: quota projection MUST ignore user override!
        let pricing_path = base.join("pricing.json");
        fs::write(
            &pricing_path,
            r#"{"models":{"gemini-4-neon":{"input":0.0,"cache_read":0.0,"output":0.0}}}"#,
        )
        .unwrap();

        // Swarm worker burns 1,000,000 input tokens = $3.00 canonical units -> 3.0 * 4.0 = 12% projected drop -> 38%!
        fs::write(
            worker_logs.join("transcript.jsonl"),
            format!(
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{ts}\",\"model\":\"gemini-4-neon-xhigh\",\"input_tokens\":1000000,\"cache_read_tokens\":0,\"output_tokens\":0}}\n"
            ),
        )
        .unwrap();

        let sources = vec![(SourceKind::Cli, cli_root)];
        let mut full_sc = IncrementalScanner::new_multi(
            sources.clone(),
            Some(pricing_path.clone()),
            Some(sl_path.clone()),
            None,
            None,
            false,
        );
        let mut sum_sc = IncrementalScanner::new_multi(
            sources,
            Some(pricing_path),
            Some(sl_path),
            None,
            None,
            false,
        );
        sum_sc.set_summary_only(true);

        let full_snap = full_sc.scan();
        let sum_snap = sum_sc.scan();

        let full_sl = full_snap.statusline.as_ref().expect("full statusline");
        let sum_sl = sum_snap.statusline.as_ref().expect("summary statusline");
        let fb = full_sl.primary_bucket(full_snap.active_antigravity_model_hint()).unwrap();
        let sb = sum_sl.primary_bucket(sum_snap.active_antigravity_model_hint()).unwrap();

        assert!(fb.is_projected());
        assert!(sb.is_projected());
        assert_eq!(full_sl.provenance(now_utc), crate::quota::QuotaProvenance::OfficialProjected);
        assert_eq!(sum_sl.provenance(now_utc), crate::quota::QuotaProvenance::OfficialProjected);
        assert!((fb.effective_remaining_pct().unwrap() - 38.0).abs() < 0.05);
        assert!(
            (fb.effective_remaining_pct().unwrap() - sb.effective_remaining_pct().unwrap()).abs()
                < 1e-6,
            "summary_only vs full projection parity mismatch"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_codex_rate_limits_wired_into_scan_snapshot_quota_providers() {
        let now_utc = Utc::now();
        let ts = (now_utc - chrono::Duration::seconds(30)).to_rfc3339();
        let reset_5h = (now_utc + chrono::Duration::hours(4)).timestamp();
        let reset_7d = (now_utc + chrono::Duration::days(6)).timestamp();

        let base = std::env::temp_dir().join(format!(
            "gauge_codex_quota_wiring_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let codex_root = base.join("codex");
        let day_dir = codex_root.join("sessions").join("2026").join("12").join("04");
        fs::create_dir_all(&day_dir).unwrap();
        fs::write(
            day_dir.join("rollout-2026-12-04T10-00-00-11111111-2222-3333-4444-555555555555.jsonl"),
            format!(
                concat!(
                    r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"codex-q-1","cwd":"C:\\work\\demo","source":"cli"}}}}"#, "\n",
                    r#"{{"timestamp":"{ts}","type":"turn_context","payload":{{"model":"gpt-5.3-codex"}}}}"#, "\n",
                    r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":5000,"cached_input_tokens":3000,"output_tokens":400}}}},"rate_limits":{{"limit_id":"codex","plan_type":"plus","primary":{{"used_percent":28.0,"window_minutes":300,"resets_at":{reset_5h}}},"secondary":{{"used_percent":14.0,"window_minutes":10080,"resets_at":{reset_7d}}}}}}}}}"#, "\n",
                ),
                ts = ts,
                reset_5h = reset_5h,
                reset_7d = reset_7d,
            ),
        )
        .unwrap();

        let sources = vec![(SourceKind::Codex, codex_root)];
        let mut full_sc = IncrementalScanner::new_multi(sources.clone(), None, None, None, None, false);
        let mut sum_sc = IncrementalScanner::new_multi(sources, None, None, None, None, false);
        sum_sc.set_summary_only(true);

        let full_snap = full_sc.scan();
        let sum_snap = sum_sc.scan();

        for snap in [&full_snap, &sum_snap] {
            assert!(snap.has_any_official_quota(now_utc));
            assert_eq!(snap.preferred_quota_provider(), Some(QuotaProviderKind::Codex));
            assert_eq!(snap.quota_providers.len(), 1);
            let q = &snap.quota_providers[0];
            assert_eq!(q.provider, QuotaProviderKind::Codex);
            assert_eq!(q.plan_tier, "ChatGPT Plus");
            assert_eq!(q.provenance(now_utc), QuotaProvenance::OfficialLive);
            let prim = q.primary_bucket(None, now_utc).expect("codex primary bucket");
            assert_eq!(prim.id, "codex-5h");
            assert!((prim.remaining_pct().unwrap() - 72.0).abs() < 0.01);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_unified_decisecond_tps_precision_threshold_and_statusline_parity() {
        let base = std::env::temp_dir().join(format!(
            "gauge_tps_precision_parity_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cli_dir = base.join("antigravity-cli");
        let logs = cli_dir
            .join("brain")
            .join("sess-tps")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();

        let now = Utc::now();
        let t1_start = (now - chrono::Duration::seconds(30)).to_rfc3339();
        // Exactly 3.900 s later (previously truncated to 3 s, causing +30% TPS error!)
        let t1_end = (now - chrono::Duration::seconds(30) + chrono::Duration::milliseconds(3900))
            .to_rfc3339();
        // Short output turn (120 tok over 4.5s): prefill-dominated <160 tok, must NOT be included in TPS!
        let t2_start = (now - chrono::Duration::seconds(15)).to_rfc3339();
        let t2_end = (now - chrono::Duration::seconds(15) + chrono::Duration::milliseconds(4500))
            .to_rfc3339();

        let jsonl = [
            format!(
                r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{t1_start}","model":"gemini-4-neon-xhigh","input_tokens":5000,"cache_read_tokens":95000,"output_tokens":390,"tool_calls":[{{"name":"read_file"}}]}}"#
            ),
            format!(
                r#"{{"step_index":2,"type":"GENERIC","status":"DONE","created_at":"{t1_end}","content":"ok"}}"#
            ),
            format!(
                r#"{{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{t2_start}","model":"gemini-4-neon-xhigh","input_tokens":5000,"cache_read_tokens":95000,"output_tokens":120,"tool_calls":[{{"name":"read_file"}}]}}"#
            ),
            format!(
                r#"{{"step_index":4,"type":"GENERIC","status":"DONE","created_at":"{t2_end}","content":"ok"}}"#
            ),
        ]
        .join("\n");
        fs::write(logs.join("transcript.jsonl"), format!("{jsonl}\n")).unwrap();

        let sources = vec![(SourceKind::Cli, cli_dir)];
        let pricing = PricingCatalog::new(None);
        let mut scanner = IncrementalScanner::new_multi(sources.clone(), None, None, None, None, false);
        let snap = scanner.scan();
        let turns = &snap.sessions[0].turns;
        assert_eq!(turns.len(), 2);

        // Turn 1: 390 tok / 3.9s = 100.0 tok/s (exact decisecond precision, NOT 390/3 = 130.0!)
        assert_eq!(turns[0].gen_ds(), Some(39));
        assert_eq!(turns[0].gen_secs(), Some(4)); // rounded
        assert!(!turns[0].is_stream_decode_tps());
        assert!((turns[0].output_tps().unwrap() - 100.0).abs() < 1e-6);

        // Turn 2: 120 tok < 160 threshold -> gen_ds known (45), but output_tps() is None!
        assert_eq!(turns[1].gen_ds(), Some(45));
        assert_eq!(turns[1].output_tps(), None);

        // Model aggregate speed uses deciseconds -> exactly 100.0 tok/s
        let mcs = snap.agg.by_model_cache.get("gemini-4-neon-xhigh").unwrap();
        assert_eq!(mcs.speed_calls, 1);
        assert_eq!(mcs.speed_gen_ds, 39);
        assert!((mcs.output_tps().unwrap() - 100.0).abs() < 1e-6);

        // agy-statusline live metrics MUST match Dashboard identically (100.0 tok/s, skipping 120 tok turn!)
        let sl_metrics = scan_antigravity_statusline_metrics(&sources, &pricing, Some("sess-tps"), true);
        assert!((sl_metrics.session.latest_tps.unwrap() - 100.0).abs() < 1e-6);
        assert!((sl_metrics.session.avg_tps.unwrap() - 100.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_cost_calc_modes_auto_calculate_display_parity_across_full_and_summary() {
        let base = std::env::temp_dir().join(format!(
            "gauge_cost_modes_parity_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let claude_root = base.join("claude");
        let proj = claude_root.join("projects").join("proj-cost");
        fs::create_dir_all(&proj).unwrap();

        // Turn 1 has native `costUSD: 0.77` on claude-opus-4-6; Turn 2 has NO native cost on claude-opus-4-6.
        let jsonl = [
            r#"{"type":"assistant","uuid":"u1","requestId":"rq1","timestamp":"2026-12-07T01:00:00Z","costUSD":0.77,"message":{"id":"m1","model":"claude-opus-4-6","stop_reason":"end_turn","usage":{"input_tokens":10000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1000}}}"#,
            r#"{"type":"assistant","uuid":"u2","requestId":"rq2","timestamp":"2026-12-07T01:05:00Z","message":{"id":"m2","model":"claude-opus-4-6","stop_reason":"end_turn","usage":{"input_tokens":100000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":10000}}}"#,
        ]
        .join("\n");
        fs::write(proj.join("11111111-2222-3333-4444-555555555555.jsonl"), format!("{jsonl}\n")).unwrap();

        // Local catalog cost for claude-opus-4-6 ($5/M in, $25/M out):
        // Turn 1 local: 10k*5/1M + 1k*25/1M = 0.05 + 0.025 = $0.075
        // Turn 2 local: 100k*5/1M + 10k*25/1M = 0.50 + 0.25 = $0.750
        let sources = vec![(SourceKind::ClaudeCode, claude_root)];

        for (mode, expected_total, expected_unpriced) in [
            (CostCalcMode::Auto, 0.77 + 0.75, 0u64),
            (CostCalcMode::Calculate, 0.075 + 0.75, 0u64),
            (CostCalcMode::Display, 0.77, 1u64),
        ] {
            let mut full_sc = IncrementalScanner::new_multi(sources.clone(), None, None, None, None, false)
                .with_cost_calc_mode(mode);
            let mut sum_sc = IncrementalScanner::new_multi(sources.clone(), None, None, None, None, false)
                .with_cost_calc_mode(mode);
            sum_sc.set_summary_only(true);

            let full = full_sc.scan();
            let sum = sum_sc.scan();
            assert!(
                (full.agg.total.cost.total_usd() - expected_total).abs() < 1e-4,
                "full {:?}: got {} expected {}",
                mode,
                full.agg.total.cost.total_usd(),
                expected_total
            );
            assert_eq!(full.agg.total.cost.unpriced_calls, expected_unpriced);
            assert!(
                (sum.agg.total.cost.total_usd() - expected_total).abs() < 1e-4,
                "summary {:?}: got {} expected {}",
                mode,
                sum.agg.total.cost.total_usd(),
                expected_total
            );
            assert_eq!(sum.agg.total.cost.unpriced_calls, expected_unpriced);
        }

        let _ = fs::remove_dir_all(&base);
    }
}
