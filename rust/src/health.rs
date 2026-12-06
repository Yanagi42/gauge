//! Streaming Active Session Avalanche Guard Radar (活跃会话防雪崩护航雷达).
//!
//! Strictly honors Gauge's `summary_only` low-memory redline:
//!   - Each active session only retains a fixed 12-turn stack ring buffer (`HealthTail`, ~392 B);
//!     historical sessions older than 6 hours retain `None` (0 heap bytes).
//!   - Detects four high-leverage cost/context avalanche hazards on the currently active session:
//!       1. 5m prompt-cache expiry countdown & cold-reheat cliff (`CacheCliffStatus`)
//!       2. Consecutive high-input low-output spin loops (`BurnLoopInfo`)
//!       3. Context compaction / tiered long-context pricing cliff pressure (`CompactionStatus`)
//!       4. Concrete next-10-turn Token & USD savings estimates for `/compact` vs opening a new session.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{json, Value};

use crate::pricing::{fmt_usd_compact, normalize_model_key, ModelRate, PricingCatalog};
use crate::quota::AlertSeverity;
use crate::stats::{fmt_compact, SessionInfo, SourceKind, TurnRecord};

/// Maximum number of recent turns retained in the O(1) streaming health ring buffer.
pub const HEALTH_TAIL_CAP: usize = 12;

/// An active session is eligible for live desktop radar alerts if its latest activity is within 30 minutes.
pub const ACTIVE_HEALTH_WINDOW_SECS: i64 = 1_800;

/// Sessions whose files are older than 6 hours drop their `HealthTail` box in `summary_only` mode.
pub const HEALTH_TAIL_RETAIN_SECS: i64 = 6 * 3_600;

/// Default forward horizon (turns) used for `/compact` vs New Session savings estimates.
pub const SAVINGS_HORIZON_TURNS: u32 = 10;

const SAMPLE_TS_NONE: i64 = i64::MIN;
const SAMPLE_FLAG_CHECKPOINT: u8 = 1 << 0;
const SAMPLE_FLAG_CACHE_1H: u8 = 1 << 1;

/// Compact 32-byte `Copy` sample of a single turn for streaming active-session health diagnosis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthTurnSample {
    pub ts_ms: i64,
    pub input_tokens: u32,
    pub cache_read_tokens: u32,
    pub cache_write_tokens: u32,
    pub output_tokens: u32,
    pub flags: u8,
}

impl Default for HealthTurnSample {
    #[inline]
    fn default() -> Self {
        Self {
            ts_ms: SAMPLE_TS_NONE,
            input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            flags: 0,
        }
    }
}

impl HealthTurnSample {
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn new(
        timestamp_utc: Option<DateTime<Utc>>,
        is_checkpoint: bool,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cache_write_1h_tokens: u64,
        output_tokens: u64,
    ) -> Self {
        let ts_ms = timestamp_utc.map_or(SAMPLE_TS_NONE, |dt| {
            let ms = dt.timestamp_millis();
            if ms == SAMPLE_TS_NONE {
                SAMPLE_TS_NONE + 1
            } else {
                ms
            }
        });
        let mut flags = 0u8;
        if is_checkpoint {
            flags |= SAMPLE_FLAG_CHECKPOINT;
        }
        if cache_write_1h_tokens > 0 {
            flags |= SAMPLE_FLAG_CACHE_1H;
        }
        Self {
            ts_ms,
            input_tokens: input_tokens.min(u32::MAX as u64) as u32,
            cache_read_tokens: cache_read_tokens.min(u32::MAX as u64) as u32,
            cache_write_tokens: cache_write_tokens.min(u32::MAX as u64) as u32,
            output_tokens: output_tokens.min(u32::MAX as u64) as u32,
            flags,
        }
    }

    #[inline]
    pub fn from_turn(t: &TurnRecord) -> Self {
        Self::new(
            t.timestamp_utc(),
            t.is_checkpoint(),
            t.input_tokens(),
            t.cache_read_tokens(),
            t.cache_write_tokens(),
            t.cache_write_1h_tokens(),
            t.output_tokens(),
        )
    }

    #[inline]
    pub fn timestamp_utc(&self) -> Option<DateTime<Utc>> {
        if self.ts_ms == SAMPLE_TS_NONE {
            None
        } else {
            DateTime::from_timestamp_millis(self.ts_ms)
        }
    }

    #[inline]
    pub fn is_checkpoint(&self) -> bool {
        (self.flags & SAMPLE_FLAG_CHECKPOINT) != 0
    }

    #[inline]
    pub fn has_1h_cache(&self) -> bool {
        (self.flags & SAMPLE_FLAG_CACHE_1H) != 0
    }

    #[inline]
    pub fn total_input(&self) -> u64 {
        (self.input_tokens as u64)
            .saturating_add(self.cache_read_tokens as u64)
            .saturating_add(self.cache_write_tokens as u64)
    }

    #[inline]
    pub fn uncached_and_write(&self) -> u64 {
        (self.input_tokens as u64).saturating_add(self.cache_write_tokens as u64)
    }

    #[inline]
    pub fn cache_hit_rate(&self) -> f64 {
        let denom = self.total_input();
        if denom == 0 {
            0.0
        } else {
            (self.cache_read_tokens as f64 / denom as f64) * 100.0
        }
    }
}

/// Fixed-capacity O(1)-memory ring buffer of the latest `HEALTH_TAIL_CAP` turns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthTail {
    slots: [HealthTurnSample; HEALTH_TAIL_CAP],
    len: u8,
    head: u8, // Next write index
}

impl HealthTail {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn push(&mut self, sample: HealthTurnSample) {
        let idx = (self.head as usize) % HEALTH_TAIL_CAP;
        self.slots[idx] = sample;
        self.head = ((idx + 1) % HEALTH_TAIL_CAP) as u8;
        if (self.len as usize) < HEALTH_TAIL_CAP {
            self.len += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn push_fields(
        &mut self,
        timestamp_utc: Option<DateTime<Utc>>,
        is_checkpoint: bool,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cache_write_1h_tokens: u64,
        output_tokens: u64,
    ) {
        self.push(HealthTurnSample::new(
            timestamp_utc,
            is_checkpoint,
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cache_write_1h_tokens,
            output_tokens,
        ));
    }

    pub fn from_turns(turns: &[TurnRecord]) -> Self {
        let mut tail = Self::new();
        let start = turns.len().saturating_sub(HEALTH_TAIL_CAP);
        for t in &turns[start..] {
            tail.push(HealthTurnSample::from_turn(t));
        }
        tail
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Copies the ring contents chronologically (oldest -> newest) onto the stack with zero heap allocations.
    pub fn ordered_samples(&self) -> ([HealthTurnSample; HEALTH_TAIL_CAP], usize) {
        let n = (self.len as usize).min(HEALTH_TAIL_CAP);
        let mut out = [HealthTurnSample::default(); HEALTH_TAIL_CAP];
        if n == 0 {
            return (out, 0);
        }
        let start = if n < HEALTH_TAIL_CAP {
            0
        } else {
            (self.head as usize) % HEALTH_TAIL_CAP
        };
        for (i, slot) in out.iter_mut().take(n).enumerate() {
            *slot = self.slots[(start + i) % HEALTH_TAIL_CAP];
        }
        (out, n)
    }
}

/// Model-aware context window, compaction alert thresholds, and long-context pricing cliff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextLimits {
    pub window: u64,
    pub warn_ctx: u64,
    pub crit_ctx: u64,
    pub tier_cliff: Option<u64>,
}

/// Resolves practical context limits and pricing-tier cliffs for `model`.
/// Automatically scales up `window` when `observed_ctx` exceeds standard 200K/272K tiers (e.g. 1M beta)
/// so utilization percentages remain physically meaningful.
pub fn context_limits_for_model(model: &str, observed_ctx: u64) -> ContextLimits {
    let m = normalize_model_key(model);

    // Gemini 4 / 3 / 2.5 / 2.0 (1M context; Pro tiers double price above 200K)
    if m.starts_with("gemini-") {
        let tier_cliff = if m.starts_with("gemini-3-1-pro")
            || m.starts_with("gemini-3-0-pro")
            || m.starts_with("gemini-3-pro")
            || m.starts_with("gemini-2-5-pro")
        {
            Some(200_000)
        } else {
            None
        };
        return ContextLimits {
            window: 1_000_000,
            warn_ctx: 400_000,
            crit_ctx: 700_000,
            tier_cliff,
        };
    }

    // Claude 5.5 Opus/Sonnet (1M unified pricing)
    if m.starts_with("claude-opus-5-5") || m.starts_with("claude-sonnet-5-5") {
        return ContextLimits {
            window: 1_000_000,
            warn_ctx: 350_000,
            crit_ctx: 650_000,
            tier_cliff: None,
        };
    }

    // Claude Haiku 5.5 (5x pricing cliff above 100K)
    if m.starts_with("claude-haiku-5-5") {
        let (window, warn_ctx, crit_ctx) = if observed_ctx > 210_000 {
            (1_000_000, 350_000, 650_000)
        } else {
            (200_000, 145_000, 175_000)
        };
        return ContextLimits {
            window,
            warn_ctx,
            crit_ctx,
            tier_cliff: Some(100_000),
        };
    }

    // Standard Claude models (200K default; upscale cleanly if 1M beta observed)
    if m.starts_with("claude-") {
        if observed_ctx > 210_000 {
            return ContextLimits {
                window: 1_000_000,
                warn_ctx: 380_000,
                crit_ctx: 680_000,
                tier_cliff: None,
            };
        }
        return ContextLimits {
            window: 200_000,
            warn_ctx: 150_000,
            crit_ctx: 180_000,
            tier_cliff: None,
        };
    }

    // OpenAI GPT-5 / Codex / o3 / o4 (Codex CLI auto-compacts around 200K–256K; 400K/1M upscale)
    if m.starts_with("gpt-5")
        || m.starts_with("codex")
        || m.starts_with("o3")
        || m.starts_with("o4")
    {
        if observed_ctx > 420_000 {
            return ContextLimits {
                window: 1_000_000,
                warn_ctx: 450_000,
                crit_ctx: 750_000,
                tier_cliff: None,
            };
        }
        if observed_ctx > 280_000 {
            return ContextLimits {
                window: 400_000,
                warn_ctx: 280_000,
                crit_ctx: 340_000,
                tier_cliff: None,
            };
        }
        return ContextLimits {
            window: 272_000,
            warn_ctx: 190_000,
            crit_ctx: 235_000,
            tier_cliff: None,
        };
    }

    // xAI Grok family (only Grok 4.7 tiers have a >200K 1.5x/2x pricing cliff in pricing.rs)
    if m.starts_with("grok-") {
        let (window, warn_ctx, crit_ctx) = if observed_ctx > 270_000 {
            (1_000_000, 400_000, 700_000)
        } else {
            (256_000, 175_000, 220_000)
        };
        let tier_cliff = if m.starts_with("grok-4-7") {
            Some(200_000)
        } else {
            None
        };
        return ContextLimits {
            window,
            warn_ctx,
            crit_ctx,
            tier_cliff,
        };
    }

    // Conservative fallback for unknown/custom models
    if observed_ctx > 240_000 {
        ContextLimits {
            window: 1_000_000,
            warn_ctx: 400_000,
            crit_ctx: 700_000,
            tier_cliff: None,
        }
    } else {
        ContextLimits {
            window: 200_000,
            warn_ctx: 160_000,
            crit_ctx: 185_000,
            tier_cliff: None,
        }
    }
}

/// Recorded prompt-cache cliff drop observed on one of the session's final two turns.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheCliffEvent {
    pub gap_secs: u64,
    pub prev_hit_pct: f64,
    pub cur_hit_pct: f64,
    pub reheated_tokens: u64,
    pub wasted_usd: f64,
    pub turn_ts_ms: i64,
}

/// Live or observed 5m/1h prompt-cache cliff status.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CacheCliffStatus {
    Healthy,
    /// Prompt cache TTL is about to expire (<= 90s left) on a warm high-context session.
    ExpiringSoon {
        ttl_secs: u32,
        remaining_secs: u32,
        cold_reheat_usd: f64,
    },
    /// Prompt cache TTL has just expired while idle; the next prompt will pay a cold reheat penalty.
    ExpiredIdle {
        ttl_secs: u32,
        idle_secs: u64,
        cold_reheat_usd: f64,
    },
    /// One of the most recent turns just fell off the prompt cache cliff.
    JustHit(CacheCliffEvent),
}

/// Consecutive high-input, low-output spin-loop diagnostic.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BurnLoopInfo {
    pub streak_turns: u32,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub avg_context: u64,
    pub avg_output: u64,
    pub low_cache_turns: u32,
    pub estimated_streak_usd: f64,
    pub severity: AlertSeverity,
}

/// Context compaction or tiered-pricing pressure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompactionStatus {
    Normal,
    ApproachingTierCliff {
        current_ctx: u64,
        tier_cliff: u64,
        pct: f64,
    },
    /// Context has crossed the model's long-context pricing cliff (paying higher tier rates on every turn).
    ExceededTierCliff {
        current_ctx: u64,
        tier_cliff: u64,
        pct: f64,
    },
    NearCompaction {
        current_ctx: u64,
        limit_ctx: u64,
        pct: f64,
        compactions: u32,
        critical: bool,
    },
}

/// Next-10-turn savings estimate for `/compact` vs opening a fresh session.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SavingsEstimate {
    pub horizon_turns: u32,
    pub has_price: bool,
    pub cold_reheat_usd: f64,
    pub stay_next_usd: f64,
    pub compact_target_ctx: u64,
    pub compact_save_tokens: u64,
    pub compact_save_usd: f64,
    pub new_session_target_ctx: u64,
    pub new_session_save_tokens: u64,
    pub new_session_save_usd: f64,
}

/// Recommended operator intervention from the Avalanche Guard Radar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthAction {
    None,
    /// Cache TTL is expiring soon on an otherwise healthy session: send a turn soon or start fresh.
    KeepWarm { remaining_secs: u32 },
    /// Context is approaching compaction/tier cliff with healthy cache: `/compact` preserves momentum.
    Compact,
    /// Burn loop, critical bloat, or expired cold cache on huge context: open a new session.
    NewSession,
}

impl HealthAction {
    pub fn as_str(self) -> &'static str {
        match self {
            HealthAction::None => "none",
            HealthAction::KeepWarm { .. } => "keep_warm",
            HealthAction::Compact => "compact",
            HealthAction::NewSession => "new_session",
        }
    }

    pub fn label_cn(self) -> &'static str {
        match self {
            HealthAction::None => "保持当前会话",
            HealthAction::KeepWarm { .. } => "尽快续发保活或开新会话",
            HealthAction::Compact => "执行 /compact",
            HealthAction::NewSession => "开新会话",
        }
    }
}

/// Snapshot-resident active session health model (~250 B; one per `ScanSnapshot`).
/// Separates structural turn signals from wall-clock evaluation so `evaluate_live(now_utc)`
/// runs in ~50 ns with zero I/O and zero heap allocations on timer ticks.
#[derive(Debug, Clone)]
pub struct ActiveSessionHealth {
    pub conversation_id: String,
    pub title: String,
    pub source: SourceKind,
    pub is_subagent: bool,
    pub model: String,
    pub is_running: bool,
    pub turns_count: usize,
    pub compaction_count: u32,
    pub latest_context: u64,
    pub peak_context: u64,
    pub limits: ContextLimits,
    pub last_turn_utc: Option<DateTime<Utc>>,
    pub last_activity_utc: Option<DateTime<Utc>>,
    pub cache_ttl_secs: u32,
    pub uses_prompt_cache: bool,
    pub latest_cache_hit_pct: f64,
    pub recent_cliff: Option<CacheCliffEvent>,
    pub burn_loop: Option<BurnLoopInfo>,
    pub cur_rate: Option<ModelRate>,
    pub compact_rate: Option<ModelRate>,
    pub fresh_rate: Option<ModelRate>,
}

/// Time-evaluated active session health diagnosis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HealthAssessment {
    pub is_live_active: bool,
    pub idle_secs: Option<u64>,
    pub severity: AlertSeverity,
    pub action: HealthAction,
    pub cache_cliff: CacheCliffStatus,
    pub burn_loop: Option<BurnLoopInfo>,
    pub compaction: CompactionStatus,
    pub savings: SavingsEstimate,
}

impl Default for HealthAssessment {
    fn default() -> Self {
        Self {
            is_live_active: false,
            idle_secs: None,
            severity: AlertSeverity::Normal,
            action: HealthAction::None,
            cache_cliff: CacheCliffStatus::Healthy,
            burn_loop: None,
            compaction: CompactionStatus::Normal,
            savings: SavingsEstimate::default(),
        }
    }
}

fn rate_for_ctx(
    pricing: &PricingCatalog,
    model: &str,
    ctx: u64,
    date: Option<NaiveDate>,
) -> Option<ModelRate> {
    if model.is_empty() || model == "-" || model == "unknown" {
        return None;
    }
    pricing.resolve_rate(model, ctx, date)
}

fn cold_reheat_penalty_usd(ctx: u64, rate: Option<ModelRate>) -> f64 {
    let Some(r) = rate else { return 0.0 };
    if ctx == 0 {
        return 0.0;
    }
    // Cold turn pays max(input, cache_write) instead of cache_read on the cached prefix (~90% of ctx).
    let prefix = (ctx as f64) * 0.90;
    let cold_unit = r.input.max(r.cache_write);
    let delta = (cold_unit - r.cache_read).max(0.0);
    (prefix / 1_000_000.0) * delta
}

fn detect_recent_cache_cliff(
    samples: &[HealthTurnSample],
    rate: Option<ModelRate>,
) -> Option<CacheCliffEvent> {
    if samples.len() < 2 {
        return None;
    }
    // Compaction checkpoints intentionally reset the prompt prefix; never compare across a checkpoint
    // or a fresh post-`/compact` turn will false-positive as a cache cliff.
    let post_cp = match samples.iter().rposition(|s| s.is_checkpoint()) {
        Some(cp_idx) => &samples[cp_idx + 1..],
        None => samples,
    };
    let mut recent: Vec<HealthTurnSample> = post_cp
        .iter()
        .copied()
        .filter(|s| s.total_input() > 0)
        .collect();
    if recent.len() < 2 {
        return None;
    }
    if recent.len() > 4 {
        let cut = recent.len() - 4;
        recent.drain(..cut);
    }

    let check_start = recent.len().saturating_sub(2).max(1);
    for idx in (check_start..recent.len()).rev() {
        let cur = recent[idx];
        let prev = recent[idx - 1];
        let cur_ctx = cur.total_input();
        if cur_ctx < 40_000 || prev.total_input() < 30_000 {
            continue;
        }
        let prev_hit = prev.cache_hit_rate();
        let cur_hit = cur.cache_hit_rate();
        let reheated = cur.uncached_and_write();
        if prev_hit < 65.0 || cur_hit >= 40.0 || reheated < 30_000 {
            continue;
        }
        let gap_secs = match (prev.ts_ms, cur.ts_ms) {
            (p, c) if p != SAMPLE_TS_NONE && c != SAMPLE_TS_NONE && c >= p => {
                ((c - p) / 1000) as u64
            }
            _ => 0,
        };
        // Trigger if either the gap crossed the ~5m TTL boundary (>=270s) OR cache hit collapsed <25% on >=50K ctx.
        let is_ttl_cliff = gap_secs >= 270;
        let is_hard_drop = cur_ctx >= 50_000 && cur_hit < 25.0 && reheated >= 40_000;
        if !is_ttl_cliff && !is_hard_drop {
            continue;
        }
        let wasted_usd = rate
            .map(|r| {
                let paid_cold = ((cur.input_tokens as f64) * r.input
                    + (cur.cache_write_tokens as f64) * r.cache_write)
                    / 1_000_000.0;
                let warm_equiv = (reheated as f64 / 1_000_000.0) * r.cache_read;
                (paid_cold - warm_equiv).max(0.0)
            })
            .unwrap_or(0.0);
        return Some(CacheCliffEvent {
            gap_secs,
            prev_hit_pct: prev_hit,
            cur_hit_pct: cur_hit,
            reheated_tokens: reheated,
            wasted_usd,
            turn_ts_ms: cur.ts_ms,
        });
    }
    None
}

fn detect_burn_loop(
    samples: &[HealthTurnSample],
    rate: Option<ModelRate>,
) -> Option<BurnLoopInfo> {
    if samples.len() < 5 {
        return None;
    }

    let mut streak = 0u32;
    let mut sum_input = 0u64;
    let mut sum_output = 0u64;
    let mut low_cache_turns = 0u32;
    let mut sum_usd = 0.0_f64;

    for s in samples.iter().rev() {
        // A compaction checkpoint resets the spin streak.
        if s.is_checkpoint() {
            break;
        }
        let ctx = s.total_input();
        let out = s.output_tokens as u64;
        let ratio = if ctx > 0 { out as f64 / ctx as f64 } else { 1.0 };
        let is_spin_turn = (ctx >= 80_000 && out <= 1_200 && ratio < 0.01)
            || (ctx >= 150_000 && out <= 1_800 && ratio < 0.01);
        if !is_spin_turn {
            break;
        }
        streak += 1;
        sum_input = sum_input.saturating_add(ctx);
        sum_output = sum_output.saturating_add(out);
        if s.cache_hit_rate() < 60.0 {
            low_cache_turns += 1;
        }
        if let Some(r) = rate {
            sum_usd += r
                .calculate(
                    s.input_tokens as u64,
                    s.cache_read_tokens as u64,
                    s.cache_write_tokens as u64,
                    out,
                )
                .total_usd();
        }
    }

    if streak < 5 {
        return None;
    }
    let avg_ctx = sum_input / streak as u64;
    let avg_out = sum_output / streak as u64;
    let latest_ctx = samples.last().map(HealthTurnSample::total_input).unwrap_or(0);

    let is_crit = streak >= 9
        || (streak >= 6 && sum_input >= 1_200_000 && avg_out <= 800)
        || (streak >= 6 && low_cache_turns >= 3);
    let is_warn = (streak >= 6 && sum_input >= 550_000)
        || (streak >= 5 && latest_ctx >= 150_000 && sum_input >= 750_000);

    if !is_crit && !is_warn {
        return None;
    }

    Some(BurnLoopInfo {
        streak_turns: streak,
        total_input_tokens: sum_input,
        total_output_tokens: sum_output,
        avg_context: avg_ctx,
        avg_output: avg_out,
        low_cache_turns,
        estimated_streak_usd: sum_usd,
        severity: if is_crit {
            AlertSeverity::Critical
        } else {
            AlertSeverity::Warn
        },
    })
}

fn compact_target_context(latest_ctx: u64) -> u64 {
    if latest_ctx == 0 {
        return 0;
    }
    ((latest_ctx / 4).max(20_000)).min(latest_ctx)
}

fn new_session_target_context(latest_ctx: u64) -> u64 {
    latest_ctx.min(15_000)
}

impl ActiveSessionHealth {
    /// Builds an active-session health descriptor from a `SessionInfo` and a `HealthTail`.
    /// Works identically in both `summary_only` (pill) mode and full-turn (dashboard/CLI) mode.
    pub fn from_parts(
        session: &SessionInfo,
        tail: &HealthTail,
        pricing: &PricingCatalog,
    ) -> Option<Self> {
        let (buf, n) = tail.ordered_samples();
        let samples = &buf[..n];
        let latest = samples.last().copied().or_else(|| {
            session.turns.last().map(HealthTurnSample::from_turn)
        })?;

        let latest_context = latest.total_input().max(session.latest_context());
        let model = session
            .turns
            .last()
            .map(|t| t.model_str())
            .filter(|m| !m.is_empty() && *m != "unknown" && !crate::stats::is_compaction_model(m))
            .unwrap_or_else(|| session.primary_model())
            .to_string();

        let limits = context_limits_for_model(&model, latest_context.max(session.counts.peak_context));
        let last_turn_utc = latest
            .timestamp_utc()
            .or_else(|| session.last_time.map(|t| t.with_timezone(&Utc)));
        let last_activity_utc = match (last_turn_utc, session.last_file_mtime_utc) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let local_date = session.last_time.map(|t| t.date_naive());

        let uses_1h_cache = samples.iter().rev().take(4).any(HealthTurnSample::has_1h_cache);
        let cache_ttl_secs = if uses_1h_cache { 3_600 } else { 300 };
        let uses_prompt_cache = samples
            .iter()
            .rev()
            .take(4)
            .any(|s| s.cache_read_tokens > 0 || s.cache_write_tokens > 0);

        let cur_rate = rate_for_ctx(pricing, &model, latest_context, local_date);
        let compact_ctx = compact_target_context(latest_context);
        let fresh_ctx = new_session_target_context(latest_context);
        let compact_rate = rate_for_ctx(pricing, &model, compact_ctx, local_date);
        let fresh_rate = rate_for_ctx(pricing, &model, fresh_ctx, local_date);

        let recent_cliff = detect_recent_cache_cliff(samples, cur_rate);
        let burn_loop = detect_burn_loop(samples, cur_rate);
        let turns_count = session.counts.calls.max(session.turns.len() as u64) as usize;

        Some(Self {
            conversation_id: session.conversation_id.clone(),
            title: session.title.clone(),
            source: session.source,
            is_subagent: session.is_subagent,
            model,
            is_running: session.is_running_hint,
            turns_count,
            compaction_count: session.compaction_count,
            latest_context,
            peak_context: session.counts.peak_context.max(latest_context),
            limits,
            last_turn_utc,
            last_activity_utc,
            cache_ttl_secs,
            uses_prompt_cache,
            latest_cache_hit_pct: latest.cache_hit_rate(),
            recent_cliff,
            burn_loop,
            cur_rate,
            compact_rate,
            fresh_rate,
        })
    }

    /// Builds an `ActiveSessionHealth` directly from a full-turn `SessionInfo`.
    pub fn from_session(session: &SessionInfo, pricing: &PricingCatalog) -> Option<Self> {
        let tail = HealthTail::from_turns(&session.turns);
        Self::from_parts(session, &tail, pricing)
    }

    /// Time-quantized state bucket for desktop pill & tray cache invalidation.
    ///
    /// - Returns `0` once the session has left the 30m active window (`!is_live_active`), ensuring
    ///   any stale radar badge clears immediately instead of staying frozen on the pill.
    /// - Returns a 15-second bucket during the active TTL expiry countdown (`ExpiringSoon`).
    /// - Returns a 60-second bucket during post-expiry idle (`ExpiredIdle`) so hover tooltips
    ///   refresh minute counts cleanly with zero 15s repaint churn.
    /// - Returns constant `1` otherwise while active so healthy/running pills trigger zero repaints.
    pub fn active_ttl_bucket(&self, now_utc: DateTime<Utc>) -> i64 {
        let idle_i64 = self
            .last_turn_utc
            .or(self.last_activity_utc)
            .map(|t| (now_utc - t).num_seconds().max(0));
        let is_live_active = self.is_running
            || idle_i64.is_some_and(|s| s <= ACTIVE_HEALTH_WINDOW_SECS);
        if !is_live_active {
            return 0;
        }
        if self.is_running || !self.uses_prompt_cache || self.latest_context < 40_000 {
            return 1;
        }
        let Some(idle) = idle_i64 else {
            return 1;
        };
        let ttl = self.cache_ttl_secs as i64;
        let warn_lead = if self.cache_ttl_secs >= 3_600 { 300 } else { 90 };
        if idle < ttl && ttl - idle <= warn_lead {
            // Distinct high range so countdown buckets never collide with `0`, `1`, or minute buckets.
            1_000_000 + now_utc.timestamp().div_euclid(15)
        } else if idle >= ttl && idle <= ACTIVE_HEALTH_WINDOW_SECS && self.latest_context >= 60_000 {
            100 + (idle / 60)
        } else {
            1
        }
    }

    /// Evaluates live desktop radar status at `now_utc` (strictly scoped to sessions active within 30 min).
    pub fn evaluate_live(&self, now_utc: DateTime<Utc>) -> HealthAssessment {
        self.evaluate_internal(now_utc, true)
    }

    /// Evaluates health for post-mortem inspection (e.g., Sessions tab): retains structural Burn Loop,
    /// Cache Cliff, and Compaction signals on historical sessions while gating live TTL countdowns to active ones.
    pub fn evaluate_for_inspection(&self, now_utc: DateTime<Utc>) -> HealthAssessment {
        self.evaluate_internal(now_utc, false)
    }

    fn evaluate_internal(&self, now_utc: DateTime<Utc>, live_only: bool) -> HealthAssessment {
        let idle_secs_i64 = self
            .last_turn_utc
            .or(self.last_activity_utc)
            .map(|t| (now_utc - t).num_seconds().max(0));
        let idle_secs = idle_secs_i64.map(|s| s as u64);

        let is_live_active = self.is_running
            || idle_secs_i64.is_some_and(|s| s <= ACTIVE_HEALTH_WINDOW_SECS);

        if live_only && !is_live_active {
            return HealthAssessment {
                is_live_active: false,
                idle_secs,
                ..Default::default()
            };
        }

        let cold_reheat_usd = cold_reheat_penalty_usd(self.latest_context, self.cur_rate);

        // 1) Prompt-cache expiry cliff status
        let mut cache_cliff = CacheCliffStatus::Healthy;
        let mut cache_sev = AlertSeverity::Normal;

        if let Some(ev) = self.recent_cliff {
            let cliff_fresh = if live_only {
                let cliff_age = if ev.turn_ts_ms != SAMPLE_TS_NONE {
                    DateTime::from_timestamp_millis(ev.turn_ts_ms)
                        .map(|t| (now_utc - t).num_seconds().max(0))
                        .unwrap_or(0)
                } else {
                    idle_secs_i64.unwrap_or(0)
                };
                cliff_age <= 900
            } else {
                true
            };
            if cliff_fresh {
                cache_cliff = CacheCliffStatus::JustHit(ev);
                cache_sev = if ev.wasted_usd >= 0.30
                    || (self.latest_context >= 150_000 && ev.cur_hit_pct < 25.0)
                {
                    AlertSeverity::Critical
                } else {
                    AlertSeverity::Warn
                };
            }
        }

        // Live TTL countdown / post-expiry idle check (never clobbers an already-recorded JustHit cliff)
        if is_live_active
            && !self.is_running
            && self.uses_prompt_cache
            && self.latest_context >= 40_000
            && !matches!(cache_cliff, CacheCliffStatus::JustHit(_))
        {
            if let Some(idle) = idle_secs {
                let ttl = self.cache_ttl_secs as u64;
                let warn_lead = if self.cache_ttl_secs >= 3_600 { 300 } else { 90 };
                if idle < ttl && ttl - idle <= warn_lead {
                    let rem = (ttl - idle) as u32;
                    cache_cliff = CacheCliffStatus::ExpiringSoon {
                        ttl_secs: self.cache_ttl_secs,
                        remaining_secs: rem,
                        cold_reheat_usd,
                    };
                    cache_sev = cache_sev.max(AlertSeverity::Warn);
                } else if idle >= ttl
                    && idle <= ACTIVE_HEALTH_WINDOW_SECS as u64
                    && self.latest_context >= 60_000
                {
                    cache_cliff = CacheCliffStatus::ExpiredIdle {
                        ttl_secs: self.cache_ttl_secs,
                        idle_secs: idle,
                        cold_reheat_usd,
                    };
                    cache_sev = cache_sev.max(AlertSeverity::Warn);
                }
            }
        }

        // 2) Burn Loop status
        let burn_loop = self.burn_loop;
        let burn_sev = burn_loop.map_or(AlertSeverity::Normal, |b| b.severity);

        // 3) Context compaction / pricing tier cliff pressure
        let mut comp_sev = AlertSeverity::Normal;
        let compaction = if self.latest_context >= self.limits.crit_ctx {
            comp_sev = AlertSeverity::Critical;
            let pct = (self.latest_context as f64 / self.limits.window.max(1) as f64) * 100.0;
            CompactionStatus::NearCompaction {
                current_ctx: self.latest_context,
                limit_ctx: self.limits.window,
                pct: pct.min(100.0),
                compactions: self.compaction_count,
                critical: true,
            }
        } else if self.latest_context >= self.limits.warn_ctx {
            comp_sev = AlertSeverity::Warn;
            let pct = (self.latest_context as f64 / self.limits.window.max(1) as f64) * 100.0;
            CompactionStatus::NearCompaction {
                current_ctx: self.latest_context,
                limit_ctx: self.limits.window,
                pct: pct.min(100.0),
                compactions: self.compaction_count,
                critical: false,
            }
        } else if let Some(cliff) = self.limits.tier_cliff {
            let warn_start = (cliff as f64 * 0.85) as u64;
            if self.latest_context > cliff {
                comp_sev = AlertSeverity::Warn;
                let pct = (self.latest_context as f64 / cliff as f64) * 100.0;
                CompactionStatus::ExceededTierCliff {
                    current_ctx: self.latest_context,
                    tier_cliff: cliff,
                    pct,
                }
            } else if self.latest_context >= warn_start {
                comp_sev = AlertSeverity::Warn;
                let pct = (self.latest_context as f64 / cliff as f64) * 100.0;
                CompactionStatus::ApproachingTierCliff {
                    current_ctx: self.latest_context,
                    tier_cliff: cliff,
                    pct,
                }
            } else {
                CompactionStatus::Normal
            }
        } else {
            CompactionStatus::Normal
        };

        // 4) Next-10-turn savings projection (`/compact` vs New Session)
        let cache_already_cold = matches!(
            cache_cliff,
            CacheCliffStatus::ExpiredIdle { .. } | CacheCliffStatus::JustHit(_)
        );
        let savings = self.estimate_savings(cache_already_cold, cold_reheat_usd);

        let severity = cache_sev.max(burn_sev).max(comp_sev);

        // 5) Choose the single clearest recommended action
        let action = if severity == AlertSeverity::Normal {
            HealthAction::None
        } else if burn_loop.is_some()
            || matches!(
                compaction,
                CompactionStatus::NearCompaction { critical: true, .. }
            )
            || (matches!(
                compaction,
                CompactionStatus::NearCompaction { compactions, .. } if compactions >= 2
            ))
            || (cache_already_cold && self.latest_context >= 100_000)
        {
            HealthAction::NewSession
        } else if !matches!(compaction, CompactionStatus::Normal) {
            HealthAction::Compact
        } else if let CacheCliffStatus::ExpiringSoon { remaining_secs, .. } = cache_cliff {
            HealthAction::KeepWarm { remaining_secs }
        } else if cache_already_cold {
            HealthAction::NewSession
        } else {
            HealthAction::None
        };

        HealthAssessment {
            is_live_active,
            idle_secs,
            severity,
            action,
            cache_cliff,
            burn_loop,
            compaction,
            savings,
        }
    }

    fn estimate_savings(&self, cache_already_cold: bool, cold_reheat_usd: f64) -> SavingsEstimate {
        let c = self.latest_context;
        let n = SAVINGS_HORIZON_TURNS;
        let compact_target = compact_target_context(c);
        let fresh_target = new_session_target_context(c);
        let compact_save_tokens = c.saturating_sub(compact_target).saturating_mul(n as u64);
        let new_session_save_tokens = c.saturating_sub(fresh_target).saturating_mul(n as u64);

        let Some(cur_r) = self.cur_rate else {
            return SavingsEstimate {
                horizon_turns: n,
                has_price: false,
                cold_reheat_usd: 0.0,
                stay_next_usd: 0.0,
                compact_target_ctx: compact_target,
                compact_save_tokens,
                compact_save_usd: 0.0,
                new_session_target_ctx: fresh_target,
                new_session_save_tokens,
                new_session_save_usd: 0.0,
            };
        };
        let cmp_r = self.compact_rate.unwrap_or(cur_r);
        let fresh_r = self.fresh_rate.unwrap_or(cur_r);

        // Conservative stay-put baseline: N warm cache-read turns of context `c` (plus 1 cold penalty if cache expired).
        // When prompt caching is inactive (or model has zero cache_read pricing), fall back to uncached input pricing.
        let use_cache_pricing = self.uses_prompt_cache && cur_r.cache_read > 0.0;
        let cur_read_unit = if use_cache_pricing { cur_r.cache_read } else { cur_r.input };
        let cmp_read_unit = if use_cache_pricing && cmp_r.cache_read > 0.0 {
            cmp_r.cache_read
        } else {
            cmp_r.input
        };
        let fresh_read_unit = if use_cache_pricing && fresh_r.cache_read > 0.0 {
            fresh_r.cache_read
        } else {
            fresh_r.input
        };
        let cold_pen = if use_cache_pricing && cache_already_cold {
            cold_reheat_usd
        } else {
            0.0
        };

        let stay_warm_per_turn = (c as f64 / 1_000_000.0) * cur_read_unit;
        let stay_next_usd = stay_warm_per_turn * (n as f64) + cold_pen;

        // `/compact`: 1 compaction pass (~reading `c` + 2.5K summary output) + 1 warm write of compact_target + (N-1) warm reads.
        let compact_op_usd = (c as f64 / 1_000_000.0) * cur_read_unit
            + cold_pen
            + (2_500.0 / 1_000_000.0) * cur_r.output;
        let compact_cold_first = (compact_target as f64 / 1_000_000.0) * cmp_r.input.max(cmp_r.cache_write);
        let compact_warm_rest =
            (compact_target as f64 / 1_000_000.0) * cmp_read_unit * ((n.saturating_sub(1)) as f64);
        let compact_next_usd = compact_op_usd + compact_cold_first + compact_warm_rest;

        // New Session: 1 fresh cold primer of `fresh_target` + (N-1) warm reads of `fresh_target`.
        let new_cold_first = (fresh_target as f64 / 1_000_000.0) * fresh_r.input.max(fresh_r.cache_write);
        let new_warm_rest =
            (fresh_target as f64 / 1_000_000.0) * fresh_read_unit * ((n.saturating_sub(1)) as f64);
        let new_next_usd = new_cold_first + new_warm_rest;

        SavingsEstimate {
            horizon_turns: n,
            has_price: true,
            cold_reheat_usd,
            stay_next_usd,
            compact_target_ctx: compact_target,
            compact_save_tokens,
            compact_save_usd: (stay_next_usd - compact_next_usd).max(0.0),
            new_session_target_ctx: fresh_target,
            new_session_save_tokens,
            new_session_save_usd: (stay_next_usd - new_next_usd).max(0.0),
        }
    }
}

#[inline]
fn ttl_window_label(ttl_secs: u32) -> &'static str {
    if ttl_secs >= 3_600 {
        "1h"
    } else {
        "5m"
    }
}

impl HealthAssessment {
    pub fn primary_reason_label_cn(&self) -> &'static str {
        if self.burn_loop.is_some() {
            "连续打转"
        } else if matches!(
            self.compaction,
            CompactionStatus::NearCompaction { critical: true, .. }
        ) {
            "上下文逼近上限"
        } else if matches!(self.cache_cliff, CacheCliffStatus::JustHit(_)) {
            "缓存跌崖"
        } else if let CacheCliffStatus::ExpiringSoon { ttl_secs, .. } = self.cache_cliff {
            if ttl_secs >= 3_600 {
                "1h缓存将过期"
            } else {
                "5m缓存将过期"
            }
        } else if let CacheCliffStatus::ExpiredIdle { ttl_secs, .. } = self.cache_cliff {
            if ttl_secs >= 3_600 {
                "1h缓存已过期"
            } else {
                "5m缓存已过期"
            }
        } else if matches!(self.compaction, CompactionStatus::ExceededTierCliff { .. }) {
            "已越阶梯涨价线"
        } else if matches!(self.compaction, CompactionStatus::ApproachingTierCliff { .. }) {
            "逼近阶梯涨价线"
        } else if matches!(self.compaction, CompactionStatus::NearCompaction { .. }) {
            "逼近上下文压缩"
        } else {
            "健康"
        }
    }

    /// Formats the best savings snippet for the recommended action (USD when priced, tokens otherwise).
    pub fn primary_savings_short(&self) -> String {
        match self.action {
            HealthAction::Compact => {
                if self.savings.has_price && self.savings.compact_save_usd >= 0.01 {
                    fmt_usd_compact(self.savings.compact_save_usd)
                } else if self.savings.compact_save_tokens > 0 {
                    fmt_compact(self.savings.compact_save_tokens)
                } else {
                    String::new()
                }
            }
            HealthAction::NewSession => {
                if self.savings.has_price && self.savings.new_session_save_usd >= 0.01 {
                    fmt_usd_compact(self.savings.new_session_save_usd)
                } else if self.savings.new_session_save_tokens > 0 {
                    fmt_compact(self.savings.new_session_save_tokens)
                } else {
                    String::new()
                }
            }
            HealthAction::KeepWarm { .. } => {
                if self.savings.has_price && self.savings.cold_reheat_usd >= 0.01 {
                    fmt_usd_compact(self.savings.cold_reheat_usd)
                } else {
                    String::new()
                }
            }
            HealthAction::None => String::new(),
        }
    }

    /// Ultra-compact pure-ASCII indicator for the floating desktop pill (only when `Warn` or `Critical`).
    pub fn pill_badge_text(&self) -> Option<String> {
        if self.severity == AlertSeverity::Normal {
            return None;
        }
        let sav = self.primary_savings_short();
        let text = match self.action {
            HealthAction::KeepWarm { remaining_secs } => format!("TTL {}s", remaining_secs),
            HealthAction::Compact => {
                if sav.is_empty() {
                    "/cmp".to_string()
                } else {
                    format!("/cmp -{sav}")
                }
            }
            HealthAction::NewSession => {
                let tag = if self.burn_loop.is_some() {
                    "LOOP"
                } else if let CacheCliffStatus::ExpiredIdle { ttl_secs, .. } = self.cache_cliff {
                    if ttl_secs >= 3_600 { "1h!" } else { "5m!" }
                } else if matches!(self.cache_cliff, CacheCliffStatus::JustHit(_)) {
                    "5m!"
                } else {
                    "NEW"
                };
                if sav.is_empty() {
                    tag.to_string()
                } else {
                    format!("{tag} -{sav}")
                }
            }
            HealthAction::None => return None,
        };
        Some(text)
    }

    /// Short Chinese summary appended to the system tray tooltip when `Warn` or `Critical`.
    pub fn tray_hint(&self) -> Option<String> {
        if self.severity == AlertSeverity::Normal {
            return None;
        }
        let reason = self.primary_reason_label_cn();
        let sav = self.primary_savings_short();
        let act = match self.action {
            HealthAction::KeepWarm { remaining_secs } => format!("剩{remaining_secs}s保活"),
            HealthAction::Compact => {
                if sav.is_empty() {
                    "建议/compact".to_string()
                } else {
                    format!("建议/compact省{sav}")
                }
            }
            HealthAction::NewSession => {
                if sav.is_empty() {
                    "建议开新会话".to_string()
                } else {
                    format!("建议开新会话省{sav}")
                }
            }
            HealthAction::None => return None,
        };
        Some(format!("护航:{reason}·{act}"))
    }

    /// 3–4 clean Chinese lines for the floating pill hover tooltip (only shown when alerted).
    pub fn tooltip_lines(
        &self,
        health: &ActiveSessionHealth,
        display_title: &str,
    ) -> Vec<String> {
        let mut lines = Vec::with_capacity(4);
        let sev_tag = match self.severity {
            AlertSeverity::Critical => "高危预警",
            AlertSeverity::Warn => "护航提醒",
            AlertSeverity::Normal => "健康",
        };
        lines.push(format!(
            "活跃会话防雪崩雷达 · {sev_tag} ({})",
            self.primary_reason_label_cn()
        ));

        let ctx_pct = ((health.latest_context as f64 / health.limits.window.max(1) as f64) * 100.0)
            .min(100.0);
        let title_cut = truncate_chars_simple(display_title, 22);
        lines.push(format!(
            "{} · {} · Ctx {} ({:.0}%)",
            title_cut,
            health.model,
            fmt_compact(health.latest_context),
            ctx_pct,
        ));

        let mut reasons: Vec<String> = Vec::new();
        if let Some(bl) = self.burn_loop {
            reasons.push(format!(
                "连续{}轮高入低出打转(均{}入/{}出)",
                bl.streak_turns,
                fmt_compact(bl.avg_context),
                fmt_compact(bl.avg_output),
            ));
        }
        match self.cache_cliff {
            CacheCliffStatus::ExpiringSoon {
                ttl_secs,
                remaining_secs,
                cold_reheat_usd,
            } => {
                let wl = ttl_window_label(ttl_secs);
                if self.savings.has_price && cold_reheat_usd >= 0.01 {
                    reasons.push(format!(
                        "{wl}缓存剩{}s过期(重热约{})",
                        remaining_secs,
                        fmt_usd_compact(cold_reheat_usd)
                    ));
                } else {
                    reasons.push(format!("{wl}缓存剩{}s过期", remaining_secs));
                }
            }
            CacheCliffStatus::ExpiredIdle {
                ttl_secs,
                idle_secs,
                cold_reheat_usd,
            } => {
                let wl = ttl_window_label(ttl_secs);
                let mins = idle_secs / 60;
                if self.savings.has_price && cold_reheat_usd >= 0.01 {
                    reasons.push(format!(
                        "空闲{}m已过{wl}缓存窗(下轮重热约{})",
                        mins,
                        fmt_usd_compact(cold_reheat_usd)
                    ));
                } else {
                    reasons.push(format!("空闲{}m已过{wl}缓存窗", mins));
                }
            }
            CacheCliffStatus::JustHit(ev) => {
                if self.savings.has_price && ev.wasted_usd >= 0.01 {
                    reasons.push(format!(
                        "刚发生缓存跌崖({:.0}%→{:.0}%, 额外耗{})",
                        ev.prev_hit_pct,
                        ev.cur_hit_pct,
                        fmt_usd_compact(ev.wasted_usd)
                    ));
                } else {
                    reasons.push(format!(
                        "刚发生缓存跌崖({:.0}%→{:.0}%)",
                        ev.prev_hit_pct, ev.cur_hit_pct
                    ));
                }
            }
            CacheCliffStatus::Healthy => {}
        }
        match self.compaction {
            CompactionStatus::NearCompaction { pct, compactions, .. } => {
                if compactions > 0 {
                    reasons.push(format!("上下文达{:.0}%(已压缩{}次)", pct, compactions));
                } else {
                    reasons.push(format!("逼近上下文压缩({:.0}%)", pct));
                }
            }
            CompactionStatus::ExceededTierCliff { tier_cliff, pct, .. } => {
                reasons.push(format!(
                    "已越过{}阶梯涨价线({:.0}%)",
                    fmt_compact(tier_cliff),
                    pct
                ));
            }
            CompactionStatus::ApproachingTierCliff { tier_cliff, pct, .. } => {
                reasons.push(format!(
                    "逼近{}阶梯涨价线({:.0}%)",
                    fmt_compact(tier_cliff),
                    pct
                ));
            }
            CompactionStatus::Normal => {}
        }
        if !reasons.is_empty() {
            lines.push(reasons.join(" · "));
        }

        let rec = self.recommendation_detail_cn();
        if !rec.is_empty() {
            lines.push(rec);
        }
        lines
    }

    pub fn recommendation_detail_cn(&self) -> String {
        let h = self.savings.horizon_turns;
        match self.action {
            HealthAction::KeepWarm { remaining_secs } => {
                if self.savings.has_price && self.savings.new_session_save_usd >= 0.01 {
                    format!(
                        "建议: {}s 内发消息保活；若已收尾则开新会话(后{}轮约省 {} / {})",
                        remaining_secs,
                        h,
                        fmt_usd_compact(self.savings.new_session_save_usd),
                        fmt_compact(self.savings.new_session_save_tokens),
                    )
                } else {
                    format!("建议: {}s 内发消息保活，或直接开新会话", remaining_secs)
                }
            }
            HealthAction::Compact => {
                if self.savings.has_price && self.savings.compact_save_usd >= 0.01 {
                    format!(
                        "建议: 执行 /compact 预计后{}轮省 {} ({} tok)；开新会话约省 {}",
                        h,
                        fmt_usd_compact(self.savings.compact_save_usd),
                        fmt_compact(self.savings.compact_save_tokens),
                        fmt_usd_compact(self.savings.new_session_save_usd),
                    )
                } else {
                    format!(
                        "建议: 执行 /compact 预计后{}轮省 {} tok（开新会话省 {} tok）",
                        h,
                        fmt_compact(self.savings.compact_save_tokens),
                        fmt_compact(self.savings.new_session_save_tokens),
                    )
                }
            }
            HealthAction::NewSession => {
                if self.savings.has_price && self.savings.new_session_save_usd >= 0.01 {
                    let cmp_part = if self.savings.compact_save_usd >= 0.01 {
                        format!("；/compact 约省 {}", fmt_usd_compact(self.savings.compact_save_usd))
                    } else {
                        String::new()
                    };
                    format!(
                        "建议: 开新会话预计后{}轮省 {} ({} tok){}",
                        h,
                        fmt_usd_compact(self.savings.new_session_save_usd),
                        fmt_compact(self.savings.new_session_save_tokens),
                        cmp_part,
                    )
                } else {
                    format!(
                        "建议: 开新会话预计后{}轮省 {} tok（/compact 省 {} tok）",
                        h,
                        fmt_compact(self.savings.new_session_save_tokens),
                        fmt_compact(self.savings.compact_save_tokens),
                    )
                }
            }
            HealthAction::None => String::new(),
        }
    }

    /// Single-line banner summary for the Overview tab.
    pub fn dashboard_banner_summary(
        &self,
        health: &ActiveSessionHealth,
        display_title: &str,
    ) -> String {
        let title_cut = truncate_chars_simple(display_title, 18);
        let mut parts: Vec<String> = Vec::with_capacity(4);
        parts.push(format!("{} ({})", title_cut, fmt_compact(health.latest_context)));
        if let Some(bl) = self.burn_loop {
            parts.push(format!(
                "连续{}轮打转(均{}入/{}出)",
                bl.streak_turns,
                fmt_compact(bl.avg_context),
                fmt_compact(bl.avg_output)
            ));
        }
        match self.cache_cliff {
            CacheCliffStatus::ExpiringSoon { ttl_secs, remaining_secs, .. } => {
                parts.push(format!("{}缓存剩{}s", ttl_window_label(ttl_secs), remaining_secs));
            }
            CacheCliffStatus::ExpiredIdle { ttl_secs, idle_secs, cold_reheat_usd } => {
                let wl = ttl_window_label(ttl_secs);
                if self.savings.has_price && cold_reheat_usd >= 0.01 {
                    parts.push(format!(
                        "{wl}缓存已过窗({}m·重热{})",
                        idle_secs / 60,
                        fmt_usd_compact(cold_reheat_usd)
                    ));
                } else {
                    parts.push(format!("{wl}缓存已过窗({}m)", idle_secs / 60));
                }
            }
            CacheCliffStatus::JustHit(ev) => {
                parts.push(format!("缓存跌崖({:.0}%→{:.0}%)", ev.prev_hit_pct, ev.cur_hit_pct));
            }
            CacheCliffStatus::Healthy => {}
        }
        match self.compaction {
            CompactionStatus::NearCompaction { pct, .. } => {
                parts.push(format!("上下文{:.0}%", pct));
            }
            CompactionStatus::ExceededTierCliff { tier_cliff, .. } => {
                parts.push(format!("已越{}涨价线", fmt_compact(tier_cliff)));
            }
            CompactionStatus::ApproachingTierCliff { tier_cliff, .. } => {
                parts.push(format!("逼近{}涨价线", fmt_compact(tier_cliff)));
            }
            CompactionStatus::Normal => {}
        }
        let sav = self.primary_savings_short();
        let rec = match self.action {
            HealthAction::KeepWarm { remaining_secs } => format!("{}s内保活或开新会话", remaining_secs),
            HealthAction::Compact => {
                if sav.is_empty() {
                    "建议 /compact".to_string()
                } else {
                    format!("建议 /compact (后10轮省 {sav})")
                }
            }
            HealthAction::NewSession => {
                if sav.is_empty() {
                    "建议开新会话".to_string()
                } else {
                    format!("建议开新会话 (后10轮省 {sav})")
                }
            }
            HealthAction::None => String::new(),
        };
        if !rec.is_empty() {
            parts.push(rec);
        }
        parts.join(" · ")
    }

    /// Single-line diagnostic strip for the Sessions tab detail view (returns `None` when healthy).
    pub fn session_strip_summary(&self) -> Option<String> {
        if self.severity == AlertSeverity::Normal {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(bl) = self.burn_loop {
            parts.push(format!(
                "连续{}轮高入低出打转(均{}入/{}出)",
                bl.streak_turns,
                fmt_compact(bl.avg_context),
                fmt_compact(bl.avg_output)
            ));
        }
        match self.cache_cliff {
            CacheCliffStatus::ExpiringSoon {
                ttl_secs,
                remaining_secs,
                cold_reheat_usd,
            } => {
                let wl = ttl_window_label(ttl_secs);
                if self.savings.has_price && cold_reheat_usd >= 0.01 {
                    parts.push(format!("{wl}缓存剩{}s(重热约{})", remaining_secs, fmt_usd_compact(cold_reheat_usd)));
                } else {
                    parts.push(format!("{wl}缓存剩{}s", remaining_secs));
                }
            }
            CacheCliffStatus::ExpiredIdle {
                ttl_secs,
                idle_secs,
                cold_reheat_usd,
            } => {
                let wl = ttl_window_label(ttl_secs);
                if self.savings.has_price && cold_reheat_usd >= 0.01 {
                    parts.push(format!(
                        "已过{wl}缓存窗({}m·重热约{})",
                        idle_secs / 60,
                        fmt_usd_compact(cold_reheat_usd)
                    ));
                } else {
                    parts.push(format!("已过{wl}缓存窗({}m)", idle_secs / 60));
                }
            }
            CacheCliffStatus::JustHit(ev) => {
                if self.savings.has_price && ev.wasted_usd >= 0.01 {
                    parts.push(format!(
                        "缓存跌崖({:.0}%→{:.0}%·多耗{})",
                        ev.prev_hit_pct,
                        ev.cur_hit_pct,
                        fmt_usd_compact(ev.wasted_usd)
                    ));
                } else {
                    parts.push(format!("缓存跌崖({:.0}%→{:.0}%)", ev.prev_hit_pct, ev.cur_hit_pct));
                }
            }
            CacheCliffStatus::Healthy => {}
        }
        match self.compaction {
            CompactionStatus::NearCompaction { current_ctx, limit_ctx, pct, compactions, .. } => {
                let cp = if compactions > 0 {
                    format!("·已压缩{}次", compactions)
                } else {
                    String::new()
                };
                parts.push(format!(
                    "上下文 {}/{} ({:.0}%{})",
                    fmt_compact(current_ctx),
                    fmt_compact(limit_ctx),
                    pct,
                    cp
                ));
            }
            CompactionStatus::ExceededTierCliff { current_ctx, tier_cliff, pct } => {
                parts.push(format!(
                    "已越过{}阶梯价({} · {:.0}%)",
                    fmt_compact(tier_cliff),
                    fmt_compact(current_ctx),
                    pct
                ));
            }
            CompactionStatus::ApproachingTierCliff { current_ctx, tier_cliff, pct } => {
                parts.push(format!(
                    "逼近{}阶梯价({} · {:.0}%)",
                    fmt_compact(tier_cliff),
                    fmt_compact(current_ctx),
                    pct
                ));
            }
            CompactionStatus::Normal => {}
        }
        let rec = self.recommendation_detail_cn();
        if !rec.is_empty() {
            parts.push(rec);
        }
        Some(parts.join(" · "))
    }

    /// Compact one-liner suffix for `gauge-cli --compact`.
    pub fn compact_cli_hint(&self) -> Option<String> {
        let badge = self.pill_badge_text()?;
        let lvl = match self.severity {
            AlertSeverity::Critical => "CRIT",
            AlertSeverity::Warn => "WARN",
            AlertSeverity::Normal => return None,
        };
        Some(format!("radar={lvl}:{badge}"))
    }

    /// Serializes active-session health assessment to structured JSON for `gauge-cli --format json`.
    pub fn to_json(
        &self,
        health: &ActiveSessionHealth,
        cid_display: &str,
        title_display: &str,
    ) -> Value {
        let severity_str = match self.severity {
            AlertSeverity::Normal => "normal",
            AlertSeverity::Warn => "warn",
            AlertSeverity::Critical => "critical",
        };
        let cache_cliff_json = match self.cache_cliff {
            CacheCliffStatus::Healthy => json!({ "status": "healthy" }),
            CacheCliffStatus::ExpiringSoon {
                ttl_secs,
                remaining_secs,
                cold_reheat_usd,
            } => json!({
                "status": "expiring_soon",
                "ttl_secs": ttl_secs,
                "remaining_secs": remaining_secs,
                "cold_reheat_usd": round_usd(cold_reheat_usd),
            }),
            CacheCliffStatus::ExpiredIdle {
                ttl_secs,
                idle_secs,
                cold_reheat_usd,
            } => json!({
                "status": "expired_idle",
                "ttl_secs": ttl_secs,
                "idle_secs": idle_secs,
                "cold_reheat_usd": round_usd(cold_reheat_usd),
            }),
            CacheCliffStatus::JustHit(ev) => json!({
                "status": "just_hit",
                "gap_secs": ev.gap_secs,
                "prev_hit_pct": round_pct(ev.prev_hit_pct),
                "cur_hit_pct": round_pct(ev.cur_hit_pct),
                "reheated_tokens": ev.reheated_tokens,
                "wasted_usd": round_usd(ev.wasted_usd),
            }),
        };
        let burn_loop_json = self.burn_loop.map(|b| {
            json!({
                "streak_turns": b.streak_turns,
                "total_input_tokens": b.total_input_tokens,
                "total_output_tokens": b.total_output_tokens,
                "avg_context": b.avg_context,
                "avg_output": b.avg_output,
                "low_cache_turns": b.low_cache_turns,
                "estimated_streak_usd": round_usd(b.estimated_streak_usd),
            })
        });
        let compaction_json = match self.compaction {
            CompactionStatus::Normal => json!({ "status": "normal" }),
            CompactionStatus::ApproachingTierCliff {
                current_ctx,
                tier_cliff,
                pct,
            } => json!({
                "status": "approaching_tier_cliff",
                "current_ctx": current_ctx,
                "tier_cliff": tier_cliff,
                "pct": round_pct(pct),
            }),
            CompactionStatus::ExceededTierCliff {
                current_ctx,
                tier_cliff,
                pct,
            } => json!({
                "status": "exceeded_tier_cliff",
                "current_ctx": current_ctx,
                "tier_cliff": tier_cliff,
                "pct": round_pct(pct),
            }),
            CompactionStatus::NearCompaction {
                current_ctx,
                limit_ctx,
                pct,
                compactions,
                critical,
            } => json!({
                "status": if critical { "critical" } else { "near_compaction" },
                "current_ctx": current_ctx,
                "limit_ctx": limit_ctx,
                "pct": round_pct(pct),
                "compactions": compactions,
            }),
        };

        json!({
            "conversation_id": cid_display,
            "title": title_display,
            "source": health.source.as_str(),
            "agent": health.source.agent_family().as_str(),
            "is_subagent": health.is_subagent,
            "model": health.model,
            "is_running": health.is_running,
            "is_live_active": self.is_live_active,
            "idle_secs": self.idle_secs,
            "severity": severity_str,
            "reason": self.primary_reason_label_cn(),
            "recommended_action": self.action.as_str(),
            "latest_context": health.latest_context,
            "context_window": health.limits.window,
            "context_utilization_pct": round_pct((health.latest_context as f64 / health.limits.window.max(1) as f64) * 100.0),
            "compaction_count": health.compaction_count,
            "cache_ttl_secs": health.cache_ttl_secs,
            "latest_cache_hit_pct": round_pct(health.latest_cache_hit_pct),
            "cache_cliff": cache_cliff_json,
            "burn_loop": burn_loop_json,
            "compaction": compaction_json,
            "savings_estimate": {
                "horizon_turns": self.savings.horizon_turns,
                "has_price": self.savings.has_price,
                "cold_reheat_usd": round_usd(self.savings.cold_reheat_usd),
                "stay_next_usd": round_usd(self.savings.stay_next_usd),
                "compact_target_ctx": self.savings.compact_target_ctx,
                "compact_save_tokens": self.savings.compact_save_tokens,
                "compact_save_usd": round_usd(self.savings.compact_save_usd),
                "new_session_target_ctx": self.savings.new_session_target_ctx,
                "new_session_save_tokens": self.savings.new_session_save_tokens,
                "new_session_save_usd": round_usd(self.savings.new_session_save_usd),
            },
            "recommendation": self.recommendation_detail_cn(),
        })
    }
}

type ActiveHealthPriorityKey = (bool, bool, u8, bool, i64);

/// Selects the highest-priority active session to monitor from a slice of `(SessionInfo, Option<HealthTail>)`
/// pairs, strictly ignoring archived sessions and sessions idle longer than `ACTIVE_HEALTH_WINDOW_SECS`.
pub fn select_active_session_health<'a, I>(
    candidates: I,
    pricing: &PricingCatalog,
    now_utc: DateTime<Utc>,
) -> Option<ActiveSessionHealth>
where
    I: IntoIterator<Item = (&'a SessionInfo, Option<&'a HealthTail>)>,
{
    let mut best: Option<(ActiveHealthPriorityKey, ActiveSessionHealth)> = None;

    for (sess, tail_opt) in candidates {
        if sess.is_archived || sess.counts.calls == 0 {
            continue;
        }
        let act_utc = sess
            .last_time
            .map(|t| t.with_timezone(&Utc))
            .or(sess.last_file_mtime_utc);
        let recent = sess.is_running_hint
            || act_utc.is_some_and(|t| (now_utc - t).num_seconds() <= ACTIVE_HEALTH_WINDOW_SECS);
        if !recent {
            continue;
        }
        let health = if let Some(tail) = tail_opt {
            ActiveSessionHealth::from_parts(sess, tail, pricing)
        } else {
            ActiveSessionHealth::from_session(sess, pricing)
        };
        let Some(h) = health else { continue };
        let eval = h.evaluate_live(now_utc);
        let sev_rank = match eval.severity {
            AlertSeverity::Normal => 0u8,
            AlertSeverity::Warn => 1u8,
            AlertSeverity::Critical => 2u8,
        };
        let ts_ms = h
            .last_activity_utc
            .or(h.last_turn_utc)
            .map(|t| t.timestamp_millis())
            .unwrap_or(0);
        let active_or_alert = h.is_running || sev_rank > 0;
        // Priority: active/alerted root sessions outrank swarm subagents; otherwise catch runaway subagents.
        let key = (!sess.is_subagent && active_or_alert, active_or_alert, sev_rank, !sess.is_subagent, ts_ms);
        if best.as_ref().is_none_or(|(bk, _)| key > *bk) {
            best = Some((key, h));
        }
    }

    best.map(|(_, h)| h)
}

fn round_usd(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn round_pct(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn truncate_chars_simple(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::CostBreakdown;
    use crate::stats::{intern_str, intern_str_id, TokenCounts};
    use chrono::{Duration, Local};
    use std::collections::BTreeSet;
    use std::sync::Arc;

    #[allow(clippy::too_many_arguments)]
    fn mk_turn(
        step: i64,
        ts: DateTime<Utc>,
        model: &str,
        is_cp: bool,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        cache_write_1h: u64,
        output: u64,
    ) -> TurnRecord {
        TurnRecord::new(
            step,
            Some(ts),
            intern_str_id(model),
            is_cp,
            input,
            cache_read,
            cache_write,
            cache_write_1h,
            output,
            0,
            0,
            0,
            0,
            None,
            CostBreakdown::default(),
        )
    }

    fn mk_session(model: &str, turns: Vec<TurnRecord>, running: bool) -> SessionInfo {
        let mut counts = TokenCounts::default();
        for t in &turns {
            counts.add_call(
                t.input_tokens(),
                t.cache_read_tokens(),
                t.cache_write_tokens(),
                t.output_tokens(),
            );
        }
        let first = turns.first().and_then(TurnRecord::timestamp_utc);
        let last = turns.last().and_then(TurnRecord::timestamp_utc);
        let compactions = turns.iter().filter(|t| t.is_checkpoint()).count() as u32;
        let mut models = BTreeSet::new();
        models.insert(model.to_string());
        SessionInfo {
            conversation_id: "sess-radar-1".to_string(),
            title: "Refactor auth pipeline".to_string(),
            workspace: r"C:\work\demo".to_string(),
            source: SourceKind::ClaudeCode,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: Arc::from(turns),
            tool_pool: Arc::from([]),
            counts,
            models,
            first_time: first.map(|t| t.with_timezone(&Local)),
            last_time: last.map(|t| t.with_timezone(&Local)),
            last_file_mtime_utc: last,
            is_running_hint: running,
            primary_model: intern_str(model),
            active_duration_secs: 120,
            compaction_count: compactions,
            thinking_turns: 0,
        }
    }

    #[test]
    fn test_health_tail_ring_order_and_summary_parity() {
        let mut tail = HealthTail::new();
        let base = Utc::now() - Duration::minutes(10);
        for i in 0..16u64 {
            tail.push_fields(
                Some(base + Duration::seconds((i * 10) as i64)),
                false,
                100 + i,
                10_000,
                0,
                0,
                50,
            );
        }
        assert_eq!(tail.len(), HEALTH_TAIL_CAP);
        let (ordered, n) = tail.ordered_samples();
        assert_eq!(n, HEALTH_TAIL_CAP);
        assert_eq!(ordered[0].input_tokens, 104);
        assert_eq!(ordered[n - 1].input_tokens, 115);
    }

    #[test]
    fn test_5m_cache_expiry_countdown_and_idle_cliff_and_1h_exemption() {
        let pricing = PricingCatalog::new(None);
        let now = Utc::now();
        let t0 = now - Duration::seconds(260); // 40s left before 5m TTL
        let turns = vec![
            mk_turn(1, t0 - Duration::seconds(30), "claude-sonnet-4", false, 5_000, 115_000, 0, 0, 900),
            mk_turn(2, t0, "claude-sonnet-4", false, 4_000, 120_000, 0, 0, 1_100),
        ];
        let sess = mk_session("claude-sonnet-4", turns, false);
        let health = ActiveSessionHealth::from_session(&sess, &pricing).expect("health");

        // At +260s (40s left): ExpiringSoon Warn -> KeepWarm
        let a_soon = health.evaluate_live(now);
        assert_eq!(a_soon.severity, AlertSeverity::Warn);
        assert!(matches!(
            a_soon.cache_cliff,
            CacheCliffStatus::ExpiringSoon { remaining_secs: 40, .. }
        ));
        assert_eq!(a_soon.action, HealthAction::KeepWarm { remaining_secs: 40 });
        assert_eq!(a_soon.pill_badge_text().as_deref(), Some("TTL 40s"));
        assert!(a_soon.savings.cold_reheat_usd > 0.25);

        // At +360s (6m idle, expired): ExpiredIdle Warn -> NewSession with positive savings
        let a_exp = health.evaluate_live(t0 + Duration::seconds(360));
        assert_eq!(a_exp.severity, AlertSeverity::Warn);
        assert!(matches!(a_exp.cache_cliff, CacheCliffStatus::ExpiredIdle { .. }));
        assert_eq!(a_exp.action, HealthAction::NewSession);
        assert!(a_exp.savings.new_session_save_usd > 0.30);
        assert!(a_exp.savings.new_session_save_tokens > 1_000_000);

        // At +40m idle: quiet (outside active 30m window)
        let a_stale = health.evaluate_live(t0 + Duration::minutes(40));
        assert!(!a_stale.is_live_active);
        assert_eq!(a_stale.severity, AlertSeverity::Normal);
        assert!(a_stale.pill_badge_text().is_none());

        // 1h ephemeral cache write must NOT false-alarm at 4m20s!
        let turns_1h = vec![
            mk_turn(1, t0, "claude-sonnet-4", false, 2_000, 100_000, 20_000, 20_000, 900),
        ];
        let sess_1h = mk_session("claude-sonnet-4", turns_1h, false);
        let h_1h = ActiveSessionHealth::from_session(&sess_1h, &pricing).expect("1h health");
        assert_eq!(h_1h.cache_ttl_secs, 3_600);
        assert_eq!(h_1h.evaluate_live(now).severity, AlertSeverity::Normal);
    }

    #[test]
    fn test_observed_cache_cliff_drop_and_burn_loop_and_compaction_savings() {
        let pricing = PricingCatalog::new(None);
        let now = Utc::now();

        // Case A: Observed 5m cache cliff after a 6-minute gap (92% -> 5% hit rate on 120K ctx)
        let cliff_turns = vec![
            mk_turn(1, now - Duration::seconds(380), "claude-sonnet-4", false, 9_600, 110_400, 0, 0, 1_200),
            mk_turn(2, now - Duration::seconds(10), "claude-sonnet-4", false, 114_000, 6_000, 0, 0, 800),
        ];
        let cliff_sess = mk_session("claude-sonnet-4", cliff_turns, false);
        let cliff_h = ActiveSessionHealth::from_session(&cliff_sess, &pricing).expect("cliff health");
        let cliff_eval = cliff_h.evaluate_live(now);
        assert_eq!(cliff_eval.severity, AlertSeverity::Critical);
        assert!(matches!(cliff_eval.cache_cliff, CacheCliffStatus::JustHit(ev) if ev.gap_secs >= 360 && ev.wasted_usd > 0.25));

        // Case B: Burn Loop (7 consecutive turns at 130K ctx producing ~220 output tokens each)
        let mut loop_turns = Vec::new();
        for i in 0..7i64 {
            loop_turns.push(mk_turn(
                i + 1,
                now - Duration::seconds((7 - i) * 15),
                "claude-sonnet-4",
                false,
                5_000,
                125_000,
                0,
                0,
                220,
            ));
        }
        let loop_sess = mk_session("claude-sonnet-4", loop_turns, true);
        let loop_h = ActiveSessionHealth::from_session(&loop_sess, &pricing).expect("loop health");
        let loop_eval = loop_h.evaluate_live(now);
        assert!(loop_eval.burn_loop.is_some());
        assert_eq!(loop_eval.burn_loop.unwrap().streak_turns, 7);
        assert_eq!(loop_eval.action, HealthAction::NewSession);
        assert!(loop_eval.pill_badge_text().unwrap().starts_with("LOOP -"));
        assert!(loop_eval.savings.new_session_save_usd > 0.20);

        // Case C: Productive high-context session near compaction -> recommends `/compact`
        let prod_turns = vec![
            mk_turn(1, now - Duration::seconds(40), "claude-sonnet-4", false, 5_000, 155_000, 0, 0, 2_800),
            mk_turn(2, now - Duration::seconds(15), "claude-sonnet-4", false, 5_000, 160_000, 0, 0, 3_100),
        ];
        let prod_sess = mk_session("claude-sonnet-4", prod_turns, false);
        let prod_h = ActiveSessionHealth::from_session(&prod_sess, &pricing).expect("prod health");
        let prod_eval = prod_h.evaluate_live(now);
        assert_eq!(prod_eval.severity, AlertSeverity::Warn);
        assert!(prod_eval.burn_loop.is_none());
        assert!(matches!(prod_eval.compaction, CompactionStatus::NearCompaction { critical: false, .. }));
        assert_eq!(prod_eval.action, HealthAction::Compact);
        assert!(prod_eval.pill_badge_text().unwrap().starts_with("/cmp -"));
        assert!(prod_eval.savings.compact_save_tokens > 1_000_000);
    }

    #[test]
    fn test_compaction_checkpoint_resets_burn_loop_and_normal_exploration_stays_quiet() {
        let pricing = PricingCatalog::new(None);
        let now = Utc::now();

        // 4 normal tool-use turns at 90K ctx should NOT trigger Burn Loop
        let mut explore = Vec::new();
        for i in 0..4i64 {
            explore.push(mk_turn(
                i + 1,
                now - Duration::seconds((4 - i) * 10),
                "gemini-4-neon",
                false,
                2_000,
                88_000,
                0,
                0,
                200,
            ));
        }
        let ex_sess = mk_session("gemini-4-neon", explore, true);
        let ex_h = ActiveSessionHealth::from_session(&ex_sess, &pricing).expect("explore health");
        assert_eq!(ex_h.evaluate_live(now).severity, AlertSeverity::Normal);

        // 6 spin turns followed by a compaction checkpoint and 2 post-compaction turns -> streak reset!
        let mut reset_turns = Vec::new();
        for i in 0..6i64 {
            reset_turns.push(mk_turn(
                i + 1,
                now - Duration::seconds((10 - i) * 15),
                "claude-sonnet-4",
                false,
                5_000,
                125_000,
                0,
                0,
                200,
            ));
        }
        reset_turns.push(mk_turn(7, now - Duration::seconds(40), "(上下文压缩)", true, 1_000, 120_000, 0, 0, 2_000));
        reset_turns.push(mk_turn(8, now - Duration::seconds(20), "claude-sonnet-4", false, 3_000, 32_000, 0, 0, 1_200));
        let reset_sess = mk_session("claude-sonnet-4", reset_turns, true);
        let reset_h = ActiveSessionHealth::from_session(&reset_sess, &pricing).expect("reset health");
        assert!(reset_h.burn_loop.is_none());
        assert_eq!(reset_h.evaluate_live(now).severity, AlertSeverity::Normal);
    }

    #[test]
    fn test_tiered_pricing_cliff_and_unpriced_model_token_savings() {
        let pricing = PricingCatalog::new(None);
        let now = Utc::now();

        // Gemini 3.1 Pro at 185K ctx approaches the 200K 2x pricing cliff
        let g_turns = vec![mk_turn(1, now - Duration::seconds(10), "gemini-3.1-pro", false, 5_000, 180_000, 0, 0, 2_500)];
        let g_sess = mk_session("gemini-3.1-pro", g_turns, false);
        let g_h = ActiveSessionHealth::from_session(&g_sess, &pricing).expect("g health");
        let g_eval = g_h.evaluate_live(now);
        assert_eq!(g_eval.severity, AlertSeverity::Warn);
        assert!(matches!(g_eval.compaction, CompactionStatus::ApproachingTierCliff { tier_cliff: 200_000, .. }));
        assert_eq!(g_eval.action, HealthAction::Compact);

        // Unpriced custom model still produces clean token savings without bogus "$0.00"
        let u_turns = vec![mk_turn(1, now - Duration::seconds(10), "local-unknown-llm", false, 5_000, 170_000, 0, 0, 2_000)];
        let u_sess = mk_session("local-unknown-llm", u_turns, false);
        let u_h = ActiveSessionHealth::from_session(&u_sess, &pricing).expect("u health");
        let u_eval = u_h.evaluate_live(now);
        assert!(!u_eval.savings.has_price);
        assert!(u_eval.savings.compact_save_tokens > 1_000_000);
        let badge = u_eval.pill_badge_text().expect("badge");
        assert!(badge.contains("/cmp -") && !badge.contains('$'));
    }

    #[test]
    fn test_select_active_session_health_prefers_active_root_over_subagent() {
        let pricing = PricingCatalog::new(None);
        let now = Utc::now();

        let mut sub_turns = Vec::new();
        for i in 0..7i64 {
            sub_turns.push(mk_turn(
                i + 1,
                now - Duration::seconds((7 - i) * 10),
                "claude-sonnet-4",
                false,
                4_000,
                140_000,
                0,
                0,
                200,
            ));
        }
        let mut sub = mk_session("claude-sonnet-4", sub_turns, true);
        sub.conversation_id = "sub-1".to_string();
        sub.is_subagent = true;

        let root_turns = vec![mk_turn(
            1,
            now - Duration::seconds(20),
            "claude-sonnet-4",
            false,
            5_000,
            165_000,
            0,
            0,
            2_400,
        )];
        let mut root = mk_session("claude-sonnet-4", root_turns, true);
        root.conversation_id = "root-1".to_string();
        root.is_subagent = false;

        // Active root session takes precedence over swarm subagent
        let picked = select_active_session_health(
            [(&sub, None), (&root, None)],
            &pricing,
            now,
        )
        .expect("picked");
        assert_eq!(picked.conversation_id, "root-1");
        assert!(!picked.is_subagent);

        // When no root session is active, runaway subagent is still caught
        let picked_sub = select_active_session_health([(&sub, None)], &pricing, now).expect("sub");
        assert_eq!(picked_sub.conversation_id, "sub-1");
        assert!(picked_sub.is_subagent);
    }

    #[test]
    fn test_exceeded_tier_cliff_bedrock_norm_post_compact_no_false_cliff_and_bucket_expiry() {
        let pricing = PricingCatalog::new(None);
        let now = Utc::now();

        // 1) Crossing the 200K Gemini Pro pricing cliff (e.g. 240K) MUST remain warned (ExceededTierCliff), not vanish!
        let g_over = vec![mk_turn(
            1,
            now - Duration::seconds(10),
            "gemini-3.1-pro",
            false,
            5_000,
            235_000,
            0,
            0,
            2_500,
        )];
        let g_sess = mk_session("gemini-3.1-pro", g_over, false);
        let g_h = ActiveSessionHealth::from_session(&g_sess, &pricing).expect("g_over health");
        let g_eval = g_h.evaluate_live(now);
        assert_eq!(g_eval.severity, AlertSeverity::Warn);
        assert!(matches!(
            g_eval.compaction,
            CompactionStatus::ExceededTierCliff { tier_cliff: 200_000, .. }
        ));
        assert_eq!(g_eval.action, HealthAction::Compact);
        assert!(g_eval.savings.compact_save_usd > 0.30);

        // Bedrock/Vertex prefixed Claude models resolve to Claude 200K limits, and grok-4 has no false tier_cliff.
        let br_limits = context_limits_for_model("us.anthropic.claude-sonnet-4-20250514-v1:0", 120_000);
        assert_eq!(br_limits.window, 200_000);
        assert_eq!(br_limits.warn_ctx, 150_000);
        assert_eq!(context_limits_for_model("grok-4", 180_000).tier_cliff, None);
        assert_eq!(context_limits_for_model("grok-4.7-build-fast", 180_000).tier_cliff, Some(200_000));

        // 2) Post-`/compact` turn (0% cache hit on 50K compacted summary) MUST NOT false-positive as CacheCliffStatus::JustHit!
        let post_compact = vec![
            mk_turn(1, now - Duration::seconds(90), "claude-sonnet-4", false, 10_000, 190_000, 0, 0, 2_000),
            mk_turn(2, now - Duration::seconds(40), "(上下文压缩)", true, 1_000, 190_000, 0, 0, 2_200),
            mk_turn(3, now - Duration::seconds(10), "claude-sonnet-4", false, 50_000, 0, 0, 0, 1_800),
        ];
        let pc_sess = mk_session("claude-sonnet-4", post_compact, false);
        let pc_h = ActiveSessionHealth::from_session(&pc_sess, &pricing).expect("post_compact");
        assert!(pc_h.recent_cliff.is_none(), "checkpoint must act as cache-cliff barrier");
        assert_eq!(pc_h.evaluate_live(now).severity, AlertSeverity::Normal);

        // 3) active_ttl_bucket transitions cleanly to 0 after 30m even when prompt cache is unused (clears stale pill badge!)
        let uncached_turns = vec![mk_turn(
            1,
            now - Duration::seconds(10),
            "claude-sonnet-4",
            false,
            165_000,
            0,
            0,
            0,
            2_000,
        )];
        let uc_sess = mk_session("claude-sonnet-4", uncached_turns, false);
        let uc_h = ActiveSessionHealth::from_session(&uc_sess, &pricing).expect("uncached");
        assert!(!uc_h.uses_prompt_cache);
        let uc_eval = uc_h.evaluate_live(now);
        assert!(uc_eval.savings.compact_save_usd > 1.0, "uncached stay-put must use input rate, not $0");
        assert_ne!(uc_h.active_ttl_bucket(now), 0);
        assert_eq!(uc_h.active_ttl_bucket(now + Duration::minutes(35)), 0);
    }
}
