//! Shared quota types, bucket math, provenance labels, and `QuotaProvider` abstraction.

use chrono::{DateTime, Utc};

pub(crate) const STATUSLINE_STALE_SECS: i64 = 600; // 10 minutes before official quota snapshot is marked cached/stale
pub(crate) const MIN_CALIB_PCT_PER_USD: f64 = 0.005;
pub(crate) const MAX_CALIB_PCT_PER_USD: f64 = 80.0;
pub(crate) const MAX_LONG_WINDOW_PCT_PER_USD: f64 = 20.0;
pub(crate) const SHORT_WINDOW_MIN_CALIB_DROP_PCT: f64 = 0.4;
pub(crate) const SHORT_WINDOW_MIN_CALIB_DELTA_UNITS: f64 = 0.50;
pub(crate) const LONG_WINDOW_MIN_CALIB_DROP_PCT: f64 = 1.0;
pub(crate) const LONG_WINDOW_MIN_CALIB_DELTA_UNITS: f64 = 5.0;
pub(crate) const LONG_WINDOW_MIN_PROJ_SAMPLES: u32 = 2;
pub(crate) const WINDOW_RATE_CAP_HEADROOM: f64 = 1.6;
pub(crate) const PROJECTION_DISPLAY_THRESHOLD_PCT: f64 = 0.8; // Show ~projection once estimated drop >= 0.8%
pub(crate) const LAG_UNSCALED_UNITS_THRESHOLD: f64 = 0.5; // $0.50 canonical burn without official change signals lag
pub(crate) const REBOUND_MIN_JUMP_FRAC: f64 = 0.01; // >= +1.0% upward jump in same window signals potential server-side restoration/bump
pub(crate) const REBOUND_CONFIRM_SECS: i64 = 90; // >= 90s (1+ full agy 60s quota refresh cycle) of unbroken higher readings confirms single-bucket rebound
pub(crate) const REBOUND_STREAK_MAX_AGE_SECS: i64 = 600; // Expire stale rebound streak after 10m so isolated dormant wakes never combine
pub(crate) const REBOUND_CONFIRM_MIN_SAMPLES: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaProvenance {
    OfficialLive,
    OfficialProjected,
    OfficialStale,
    LocalEstimate,
}

impl QuotaProvenance {
    pub fn label_cn(self) -> &'static str {
        match self {
            QuotaProvenance::OfficialLive => "官方实时",
            QuotaProvenance::OfficialProjected => "本地推演",
            QuotaProvenance::OfficialStale => "官方缓存",
            QuotaProvenance::LocalEstimate => "本地估算",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            QuotaProvenance::OfficialLive => "official",
            QuotaProvenance::OfficialProjected => "official_projected",
            QuotaProvenance::OfficialStale => "official_cached",
            QuotaProvenance::LocalEstimate => "local_estimate",
        }
    }
}

/// Identifies which AI agent / quota telemetry provider produced a `ProviderQuotaSnapshot`.
///
/// `Antigravity`, `Codex`, and `ClaudeCode` implement [`QuotaProvider`]; `GeminiCli` remains
/// a lightweight placeholder for future official rate-limit telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum QuotaProviderKind {
    Antigravity,
    Codex,
    ClaudeCode,
    GeminiCli,
}

impl QuotaProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::ClaudeCode => "claude_code",
            Self::GeminiCli => "gemini_cli",
        }
    }

    pub fn label_short(self) -> &'static str {
        match self {
            Self::Antigravity => "AGY",
            Self::Codex => "Codex",
            Self::ClaudeCode => "Claude",
            Self::GeminiCli => "Gemini",
        }
    }

    pub fn label_full(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity CLI",
            Self::Codex => "OpenAI Codex CLI",
            Self::ClaudeCode => "Claude Code",
            Self::GeminiCli => "Gemini CLI",
        }
    }
}

/// Provider pool family linking official Antigravity quota buckets to local transcript models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuotaFamily {
    Gemini,
    ThirdParty,
    Argon,
    Other,
}

impl QuotaFamily {
    pub fn from_bucket_id(id: &str) -> Self {
        let low = id.to_ascii_lowercase();
        if low.contains("argon") {
            Self::Argon
        } else if low.contains("3p")
            || low.contains("third")
            || low.contains("claude")
            || low.contains("anthropic")
            || low.contains("gpt")
            || low.contains("openai")
        {
            Self::ThirdParty
        } else if low.contains("gemini") {
            Self::Gemini
        } else {
            Self::Other
        }
    }

    pub fn from_model_name(model: &str) -> Self {
        let low = model.trim().to_ascii_lowercase();
        if low.is_empty() || low == "unknown" || low.contains("compaction") {
            return Self::Other;
        }
        if low.contains("argon") {
            Self::Argon
        } else if low.contains("claude")
            || low.contains("opus")
            || low.contains("sonnet")
            || low.contains("haiku")
            || low.contains("gpt")
            || low.contains("openai")
            || low.contains("3p")
            || low.starts_with("o1")
            || low.starts_with("o3")
            || low.starts_with("o4")
            || low.contains("-o1")
            || low.contains("-o3")
            || low.contains("-o4")
        {
            Self::ThirdParty
        } else if low.contains("gemini") {
            Self::Gemini
        } else {
            Self::Other
        }
    }
}

/// Canonical local Antigravity API-equivalent burn units (builtin rates, independent of custom
/// `pricing.json` overrides) split by quota family, used for self-calibrating shadow projection.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct QuotaFamilyBurn {
    pub gemini: f64,
    pub third_party: f64,
    pub argon: f64,
}

impl QuotaFamilyBurn {
    #[inline]
    pub fn get(self, fam: QuotaFamily) -> f64 {
        match fam {
            QuotaFamily::Gemini => self.gemini,
            QuotaFamily::ThirdParty => self.third_party,
            QuotaFamily::Argon => self.argon,
            QuotaFamily::Other => 0.0,
        }
    }

    #[inline]
    pub fn add(&mut self, fam: QuotaFamily, units: f64) {
        if !units.is_finite() || units <= 0.0 {
            return;
        }
        match fam {
            QuotaFamily::Gemini => self.gemini += units,
            QuotaFamily::ThirdParty => self.third_party += units,
            QuotaFamily::Argon => self.argon += units,
            QuotaFamily::Other => {}
        }
    }

    #[inline]
    pub fn merge(&mut self, other: Self) {
        self.gemini += other.gemini;
        self.third_party += other.third_party;
        self.argon += other.argon;
    }
}

/// Snapshot of local Antigravity canonical burn units gathered in a read-only transcript scan,
/// used to anchor official quota observations and online-calibrate burn slope (`pct_per_usd`).
#[derive(Debug, Clone, Default)]
pub struct QuotaBurnContext {
    /// Local calendar date (`YYYY-MM-DD`) of `now`.
    pub today_key: String,
    /// Optional exact UTC start of `today_key` (local midnight), used for zero-I/O
    /// in-window burn rate ceiling checks without timezone guesswork.
    pub today_start_utc: Option<DateTime<Utc>>,
    /// Cumulative Antigravity canonical units on `today_key` up to now.
    pub today_burn: QuotaFamilyBurn,
    /// Optional cumulative Antigravity canonical units across all dates `d >= day_key`
    /// for earlier anchor dates (e.g. across midnight).
    pub since_day_burn: Vec<(String, QuotaFamilyBurn)>,
    /// Optional per-bucket cumulative Antigravity canonical units inside the active short
    /// reset window (`[reset_time - window_secs, now]`), enabling zero-wait cold-start calibration.
    pub window_burn_by_bucket: Vec<(String, f64)>,
}

impl QuotaBurnContext {
    pub fn query_since_day(&self, day_key: &str, fam: QuotaFamily) -> Option<f64> {
        if fam == QuotaFamily::Other || day_key.is_empty() {
            return None;
        }
        if day_key == self.today_key {
            return Some(self.today_burn.get(fam));
        }
        self.since_day_burn
            .iter()
            .find(|(k, _)| k == day_key)
            .map(|(_, b)| b.get(fam))
    }

    pub fn window_burn(&self, bucket_id: &str) -> Option<f64> {
        self.window_burn_by_bucket
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(bucket_id))
            .map(|(_, v)| *v)
    }

    /// Returns a lower bound on local canonical burn strictly inside `[win_start_utc, now]`
    /// using already-scanned totals (zero extra I/O).
    pub fn known_in_window_burn(
        &self,
        bucket_id: &str,
        fam: QuotaFamily,
        win_start_utc: DateTime<Utc>,
    ) -> Option<f64> {
        let mut best = self
            .window_burn(bucket_id)
            .filter(|v| v.is_finite() && *v > 0.0);
        if fam != QuotaFamily::Other {
            if let Some(today_start) = self.today_start_utc {
                if today_start >= win_start_utc {
                    let t = self.today_burn.get(fam);
                    if t.is_finite() && t > 0.0 {
                        best = Some(best.map_or(t, |prev| prev.max(t)));
                    }
                }
                // Conservative 25h margin handles DST transitions when checking yesterday's start.
                let yesterday_safe_start = today_start - chrono::Duration::hours(25);
                if yesterday_safe_start >= win_start_utc {
                    for (_, b) in &self.since_day_burn {
                        let u = b.get(fam);
                        if u.is_finite() && u > 0.0 {
                            best = Some(best.map_or(u, |prev| prev.max(u)));
                        }
                    }
                }
            }
        }
        best
    }
}

#[derive(Debug, Clone)]
pub struct QuotaBucket {
    pub id: String,
    pub label: String,
    pub remaining_fraction: Option<f64>,
    pub remaining_amount: Option<f64>,
    pub reset_time_utc: Option<DateTime<Utc>>,
    pub reset_in_seconds: Option<i64>,
    /// Optional explicit window length in seconds (e.g. from Codex `window_minutes * 60`).
    /// When `None`, `inferred_window_secs` infers the window from `id` or remaining countdown.
    pub window_seconds: Option<i64>,
    pub disabled: bool,
    /// Exact UTC time when `remaining_fraction` or `reset_time_utc` last genuinely changed.
    pub observed_at_utc: Option<DateTime<Utc>>,
    /// Local date (`YYYY-MM-DD`) of `observed_at_utc` for O(1) delta calculation across midnight.
    pub anchor_day_key: Option<String>,
    /// Cumulative local Antigravity canonical burn units on `anchor_day_key` at `observed_at_utc`.
    pub anchor_day_units: Option<f64>,
    /// Self-calibrated burn slope: percentage points of this pool consumed per 1.0 canonical unit.
    pub pct_per_usd: Option<f64>,
    /// Number of real official drop intervals that have refined `pct_per_usd`.
    pub calib_samples: u32,
    /// Calibration interval start official remaining fraction (kept across sub-threshold drops
    /// so lagging batch settlements are measured over the full cumulative local burn).
    pub calib_ref_fraction: Option<f64>,
    /// Local date (`YYYY-MM-DD`) of `calib_ref_fraction`.
    pub calib_ref_day_key: Option<String>,
    /// Cumulative local Antigravity canonical burn units on `calib_ref_day_key` at `calib_ref_fraction`.
    pub calib_ref_day_units: Option<f64>,
    /// Ephemeral live local projection (in-memory only; never overwrites official `remaining_fraction`).
    pub projected_remaining_fraction: Option<f64>,
    /// Ephemeral local canonical burn units accumulated strictly after `observed_at_utc`.
    pub delta_units_since_anchor: f64,
    /// UTC timestamp when an unbroken streak of strictly higher official readings started
    /// within the same active reset window (used to accept genuine server-side quota refills
    /// without breaking dormant-terminal anti-rollback).
    pub rebound_since_utc: Option<DateTime<Utc>>,
    /// Number of consecutive higher readings observed since `rebound_since_utc` (capped).
    pub rebound_count: u8,
}

impl QuotaBucket {
    pub fn family(&self) -> QuotaFamily {
        QuotaFamily::from_bucket_id(&self.id)
    }

    /// Concise statusline/pill tag such as `G5h`, `G7d`, `3p7d`, `C5h`, `A5h`, `Cx5h`.
    pub fn compact_tag(&self) -> String {
        let low = self.id.to_ascii_lowercase();
        let prov = if low.contains("codex") {
            "Cx"
        } else if low.contains("argon") {
            "A"
        } else if low.contains("claude") || low.contains("anthropic") {
            "C"
        } else if low.contains("3p") || low.contains("third") {
            "3p"
        } else if low.contains("gpt") || low.contains("openai") {
            "O"
        } else if low.contains("gemini") {
            "G"
        } else {
            "Q"
        };
        let span = if low.contains("5h") || low.contains("5-hour") || low.contains("session") {
            "5h"
        } else if low.contains("week") || low.contains("7d") || low.contains("7-day") {
            "7d"
        } else if low.contains("day") || low.contains("daily") || low.contains("24h") {
            "1d"
        } else if low.contains("month") || low.contains("30d") {
            "30d"
        } else {
            ""
        };
        format!("{prov}{span}")
    }

    pub fn remaining_pct(&self) -> Option<f64> {
        self.remaining_fraction.map(|f| (f * 100.0).clamp(0.0, 100.0))
    }

    /// Effective remaining percentage: live local projection when active, otherwise official value.
    pub fn effective_remaining_pct(&self) -> Option<f64> {
        self.projected_remaining_fraction
            .or(self.remaining_fraction)
            .map(|f| (f * 100.0).clamp(0.0, 100.0))
    }

    pub fn is_projected(&self) -> bool {
        self.projected_remaining_fraction.is_some()
    }

    pub fn projected_drop_pct(&self) -> Option<f64> {
        let off = self.remaining_fraction?;
        let proj = self.projected_remaining_fraction?;
        Some(((off - proj).max(0.0)) * 100.0)
    }

    pub fn effective_observed_at(&self, fallback_captured_at: DateTime<Utc>) -> DateTime<Utc> {
        self.observed_at_utc.unwrap_or(fallback_captured_at)
    }

    pub fn used_pct(&self) -> Option<f64> {
        self.remaining_pct().map(|r| (100.0 - r).clamp(0.0, 100.0))
    }

    pub fn effective_used_pct(&self) -> Option<f64> {
        self.effective_remaining_pct()
            .map(|r| (100.0 - r).clamp(0.0, 100.0))
    }

    pub fn live_remaining_secs(
        &self,
        captured_at: DateTime<Utc>,
        now_utc: DateTime<Utc>,
    ) -> Option<i64> {
        if let Some(rt) = valid_quota_reset_time(self) {
            return Some((rt - now_utc).num_seconds().max(0));
        }
        self.reset_in_seconds.map(|r| {
            let age = (now_utc - captured_at).num_seconds().max(0);
            (r - age).max(0)
        })
    }

    pub fn inferred_window_secs(&self, live_rem: Option<i64>) -> i64 {
        if let Some(ws) = self.window_seconds.filter(|&w| w > 0) {
            return ws;
        }
        let low = self.id.to_ascii_lowercase();
        if low.contains("5h") || low.contains("5-hour") || low.contains("session") {
            return 5 * 3600;
        }
        if low.contains("week") || low.contains("7d") || low.contains("7-day") {
            return 7 * 86_400;
        }
        if low.contains("day") || low.contains("daily") || low.contains("24h") {
            return 86_400;
        }
        if low.contains("month") || low.contains("30d") {
            return 30 * 86_400;
        }
        match live_rem {
            Some(r) if r <= 5 * 3600 + 300 => 5 * 3600,
            Some(r) if r <= 86_400 + 300 => 86_400,
            _ => 7 * 86_400,
        }
    }

    pub fn is_long_window_at(&self, captured_at: DateTime<Utc>, now_utc: DateTime<Utc>) -> bool {
        self.inferred_window_secs(self.live_remaining_secs(captured_at, now_utc)) > 86_400
    }

    pub fn is_long_window_hint(&self) -> bool {
        if let Some(ws) = self.window_seconds.filter(|&w| w > 0) {
            return ws > 86_400;
        }
        let low = self.id.to_ascii_lowercase();
        if low.contains("5h")
            || low.contains("5-hour")
            || low.contains("session")
            || low.contains("day")
            || low.contains("daily")
            || low.contains("24h")
        {
            return false;
        }
        if low.contains("week")
            || low.contains("7d")
            || low.contains("7-day")
            || low.contains("month")
            || low.contains("30d")
        {
            return true;
        }
        self.reset_in_seconds.is_some_and(|r| r > 86_400 + 300)
    }

    pub fn max_calib_rate_at(&self, captured_at: DateTime<Utc>, now_utc: DateTime<Utc>) -> f64 {
        if self.is_long_window_at(captured_at, now_utc) {
            MAX_LONG_WINDOW_PCT_PER_USD
        } else {
            MAX_CALIB_PCT_PER_USD
        }
    }

    /// Scalar sort key for picking the tightest bucket: gives long-window local projections
    /// a small 2% hysteresis cushion (capped at official %) so marginal projection jitter
    /// does not preempt a live short-window pool like `G5h`, while preserving strict total order.
    pub(crate) fn priority_remaining_pct(&self) -> f64 {
        let eff = self.effective_remaining_pct().unwrap_or(100.0);
        if self.is_projected() && self.is_long_window_hint() {
            let off = self.remaining_pct().unwrap_or(eff);
            (eff + 2.0).min(off)
        } else {
            eff
        }
    }

    /// Time elapsed fraction in `[0, 100]` for pace comparison against `used_pct()`.
    pub fn time_elapsed_pct(
        &self,
        captured_at: DateTime<Utc>,
        now_utc: DateTime<Utc>,
    ) -> Option<f64> {
        let rem = self.live_remaining_secs(captured_at, now_utc)?;
        let win = self.inferred_window_secs(Some(rem)).max(60);
        let elapsed = (win - rem).clamp(0, win);
        Some((elapsed as f64 / win as f64) * 100.0)
    }

    /// Positive means burning faster than steady pace (`effective_used_pct - time_elapsed_pct`).
    pub fn pace_delta_pct(
        &self,
        captured_at: DateTime<Utc>,
        now_utc: DateTime<Utc>,
    ) -> Option<f64> {
        Some(self.effective_used_pct()? - self.time_elapsed_pct(captured_at, now_utc)?)
    }
}

pub(crate) fn valid_quota_reset_time(b: &QuotaBucket) -> Option<DateTime<Utc>> {
    // Filter out placeholder epoch timestamps (`1970-01-01T00:00:00Z`) emitted for untouched windows.
    b.reset_time_utc.filter(|t| t.timestamp() > 1_577_836_800)
}

pub fn friendly_bucket_label(id: &str) -> String {
    let low = id.to_ascii_lowercase();
    let provider = if low.contains("codex") {
        "Codex"
    } else if low.contains("argon") {
        "Argon"
    } else if low.contains("claude") || low.contains("anthropic") {
        "Claude"
    } else if low.contains("3p") || low.contains("third") {
        "3P"
    } else if low.contains("gpt") || low.contains("openai") {
        "GPT"
    } else if low.contains("gemini") {
        "Gemini"
    } else {
        ""
    };
    let span = if low.contains("5h") || low.contains("5-hour") {
        "5h"
    } else if low.contains("week") || low.contains("7d") {
        "7d"
    } else if low.contains("day") || low.contains("daily") || low.contains("24h") {
        "24h"
    } else if low.contains("month") || low.contains("30d") {
        "30d"
    } else {
        ""
    };
    match (provider.is_empty(), span.is_empty()) {
        (false, false) => format!("{provider} {span}"),
        (false, true) => provider.to_string(),
        (true, false) => format!("{id} ({span})"),
        (true, true) => id.to_string(),
    }
}

/// Normalized, provider-agnostic official quota snapshot consumed by the floating pill,
/// dashboard views, tray tooltip, and alert evaluator.
#[derive(Debug, Clone)]
pub struct ProviderQuotaSnapshot {
    pub provider: QuotaProviderKind,
    pub captured_at_utc: DateTime<Utc>,
    pub plan_tier: String,
    pub model_display: String,
    pub source_note: String,
    pub buckets: Vec<QuotaBucket>,
    pub credits_summary: Option<String>,
}

impl ProviderQuotaSnapshot {
    pub fn has_any_projection(&self) -> bool {
        self.buckets.iter().any(|b| !b.disabled && b.is_projected())
    }

    pub fn active_buckets(&self, now_utc: DateTime<Utc>) -> Vec<&QuotaBucket> {
        self.buckets
            .iter()
            .filter(|b| {
                if b.disabled || b.effective_remaining_pct().is_none() {
                    return false;
                }
                if self.provider != QuotaProviderKind::Antigravity
                    && valid_quota_reset_time(b).is_some_and(|rt| rt <= now_utc)
                {
                    return false;
                }
                true
            })
            .collect()
    }

    pub fn effective_observed_at(
        &self,
        active_model_hint: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> DateTime<Utc> {
        if let Some(primary) = self.primary_bucket(active_model_hint, now_utc) {
            if let Some(obs) = primary.observed_at_utc {
                return obs;
            }
        }
        self.active_buckets(now_utc)
            .into_iter()
            .filter_map(|b| b.observed_at_utc)
            .max()
            .unwrap_or(self.captured_at_utc)
    }

    pub fn effective_observed_age_secs(
        &self,
        active_model_hint: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> i64 {
        (now_utc - self.effective_observed_at(active_model_hint, now_utc))
            .num_seconds()
            .max(0)
    }

    pub fn provenance(&self, now_utc: DateTime<Utc>) -> QuotaProvenance {
        let active = self.active_buckets(now_utc);
        if active.is_empty() {
            return QuotaProvenance::LocalEstimate;
        }
        if self.has_any_projection() {
            return QuotaProvenance::OfficialProjected;
        }
        let heartbeat_age = (now_utc - self.captured_at_utc).num_seconds();
        if heartbeat_age > STATUSLINE_STALE_SECS {
            return QuotaProvenance::OfficialStale;
        }
        if self.provider == QuotaProviderKind::Antigravity {
            if let Some(primary) = self.primary_bucket(None, now_utc) {
                let obs_age =
                    (now_utc - primary.effective_observed_at(self.captured_at_utc)).num_seconds();
                if obs_age > STATUSLINE_STALE_SECS
                    && primary.delta_units_since_anchor >= LAG_UNSCALED_UNITS_THRESHOLD
                {
                    return QuotaProvenance::OfficialStale;
                }
            }
        }
        QuotaProvenance::OfficialLive
    }

    pub fn primary_bucket(
        &self,
        active_model_hint: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> Option<&QuotaBucket> {
        let active = self.active_buckets(now_utc);
        if active.is_empty() {
            return None;
        }
        if self.provider == QuotaProviderKind::Antigravity {
            let hint_fam = active_model_hint
                .map(QuotaFamily::from_model_name)
                .filter(|&f| f != QuotaFamily::Other)
                .unwrap_or_else(|| QuotaFamily::from_model_name(&self.model_display));
            let matched: Vec<&QuotaBucket> = if hint_fam != QuotaFamily::Other {
                active
                    .iter()
                    .copied()
                    .filter(|b| b.family() == hint_fam)
                    .collect()
            } else {
                Vec::new()
            };
            let pool = if !matched.is_empty() { &matched } else { &active };
            return pool.iter().copied().min_by(|a, b| {
                a.priority_remaining_pct()
                    .total_cmp(&b.priority_remaining_pct())
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        active.into_iter().min_by(|a, b| {
            a.priority_remaining_pct()
                .total_cmp(&b.priority_remaining_pct())
                .then_with(|| a.id.cmp(&b.id))
        })
    }

    pub fn prioritized_active_buckets(
        &self,
        active_model_hint: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> Vec<&QuotaBucket> {
        let mut active = self.active_buckets(now_utc);
        if self.provider == QuotaProviderKind::Antigravity {
            let hint_fam = active_model_hint
                .map(QuotaFamily::from_model_name)
                .filter(|&f| f != QuotaFamily::Other)
                .unwrap_or_else(|| QuotaFamily::from_model_name(&self.model_display));
            active.sort_by(|a, b| {
                let a_match = hint_fam != QuotaFamily::Other && a.family() == hint_fam;
                let b_match = hint_fam != QuotaFamily::Other && b.family() == hint_fam;
                b_match
                    .cmp(&a_match)
                    .then_with(|| {
                        a.priority_remaining_pct()
                            .total_cmp(&b.priority_remaining_pct())
                    })
                    .then_with(|| a.id.cmp(&b.id))
            });
        } else {
            active.sort_by(|a, b| {
                a.priority_remaining_pct()
                    .total_cmp(&b.priority_remaining_pct())
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        active
    }
}

/// Unified read-only quota provider interface.
///
/// Providers convert agent-specific telemetry (Antigravity `statusline_state.json`,
/// Codex CLI rollout `rate_limits`, or future Claude/Gemini official quota sources)
/// into normalized [`ProviderQuotaSnapshot`] readings.
pub trait QuotaProvider {
    fn kind(&self) -> QuotaProviderKind;

    fn display_name(&self) -> &'static str {
        self.kind().label_full()
    }

    /// Polls/refreshes underlying read-only state if applicable. Returns `true` on change.
    fn refresh(&mut self) -> bool {
        false
    }

    /// Returns the provider's latest normalized quota snapshot if available.
    fn snapshot(&self, now_utc: DateTime<Utc>) -> Option<ProviderQuotaSnapshot>;
}

/// Picks the most relevant `(provider, bucket)` across all available official providers.
///
/// Preference order:
///   1. `preferred_provider` (e.g. matching the currently active/freshest agent session) when it has active official buckets.
///   2. Any live/projected official provider (most recently captured first).
///   3. Any cached/stale official provider (most recently captured first).
pub fn select_primary_provider_bucket<'a>(
    providers: &'a [ProviderQuotaSnapshot],
    preferred_provider: Option<QuotaProviderKind>,
    agy_model_hint: Option<&str>,
    now_utc: DateTime<Utc>,
) -> Option<(&'a ProviderQuotaSnapshot, &'a QuotaBucket)> {
    let pick_bucket = |p: &'a ProviderQuotaSnapshot| -> Option<(&'a ProviderQuotaSnapshot, &'a QuotaBucket)> {
        let hint = if p.provider == QuotaProviderKind::Antigravity {
            agy_model_hint
        } else {
            None
        };
        if p.provenance(now_utc) == QuotaProvenance::LocalEstimate {
            return None;
        }
        p.primary_bucket(hint, now_utc).map(|b| (p, b))
    };

    if let Some(pref) = preferred_provider {
        if let Some(found) = providers
            .iter()
            .find(|p| p.provider == pref)
            .and_then(pick_bucket)
        {
            return Some(found);
        }
    }

    let mut candidates: Vec<(&'a ProviderQuotaSnapshot, &'a QuotaBucket, u8)> = providers
        .iter()
        .filter_map(|p| {
            let (ps, b) = pick_bucket(p)?;
            let tier = match ps.provenance(now_utc) {
                QuotaProvenance::OfficialLive | QuotaProvenance::OfficialProjected => 0,
                QuotaProvenance::OfficialStale => 1,
                QuotaProvenance::LocalEstimate => 2,
            };
            Some((ps, b, tier))
        })
        .collect();

    candidates.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then_with(|| b.0.captured_at_utc.cmp(&a.0.captured_at_utc))
            .then_with(|| a.0.provider.cmp(&b.0.provider))
    });
    candidates.into_iter().next().map(|(p, b, _)| (p, b))
}
