//! OpenAI Codex CLI official `rate_limits` quota model and [`QuotaProvider`] implementation.
//!
//! Data originates strictly read-only from `event_msg` (`token_count`) records inside
//! `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` and `archived_sessions/rollout-*.jsonl`.

use chrono::{DateTime, Duration, Utc};

use super::types::{
    ProviderQuotaSnapshot, QuotaBucket, QuotaProvider, QuotaProviderKind,
};

const MIN_VALID_EPOCH_SECS: i64 = 1_577_836_800; // 2020-01-01T00:00:00Z

/// Single sliding rate-limit window reported by Codex CLI (`primary` or `secondary`).
#[derive(Debug, Clone, PartialEq)]
pub struct CodexRateLimitWindow {
    /// Percentage of the window consumed (`0.0..=100.0`, occasionally >100 if overdrawn).
    pub used_percent: f64,
    /// Sliding window length in minutes (typically `300` for 5h primary, `10080` for 7d secondary).
    pub window_minutes: Option<u64>,
    /// Absolute UTC reset timestamp (`resets_at`).
    pub resets_at_utc: Option<DateTime<Utc>>,
    /// Relative reset countdown in seconds (`resets_in_seconds`), when provided.
    pub resets_in_seconds: Option<i64>,
}

impl CodexRateLimitWindow {
    pub fn remaining_fraction(&self) -> f64 {
        if !self.used_percent.is_finite() {
            return 1.0;
        }
        ((100.0 - self.used_percent) / 100.0).clamp(0.0, 1.0)
    }

    pub fn effective_reset_time(&self, captured_at_utc: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if let Some(rt) = self.resets_at_utc {
            if rt.timestamp() > MIN_VALID_EPOCH_SECS {
                return Some(rt);
            }
        }
        self.resets_in_seconds
            .filter(|&s| s > 0)
            .map(|s| captured_at_utc + Duration::seconds(s))
    }
}

/// Optional prepaid/overflow credit balance metadata attached to Codex `rate_limits`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CodexCreditsSnapshot {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}

/// Structured snapshot parsed from a Codex CLI rollout `rate_limits` JSON object.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexRateLimitsSnapshot {
    pub captured_at_utc: DateTime<Utc>,
    pub limit_id: Option<String>,
    pub limit_name: Option<String>,
    pub plan_type: Option<String>,
    pub primary: Option<CodexRateLimitWindow>,
    pub secondary: Option<CodexRateLimitWindow>,
    pub credits: Option<CodexCreditsSnapshot>,
}

impl CodexRateLimitsSnapshot {
    pub fn has_any_window(&self) -> bool {
        self.primary.is_some() || self.secondary.is_some()
    }

    /// Returns `true` when `self` should supersede `other` as the freshest official reading.
    ///
    /// Strictly prefers newer `captured_at_utc`; on identical timestamps, prefers snapshots
    /// carrying more populated windows, and then higher `used_percent` (anti-rollback).
    pub fn is_fresher_than(&self, other: &Self) -> bool {
        if self.captured_at_utc != other.captured_at_utc {
            return self.captured_at_utc > other.captured_at_utc;
        }
        let self_wins = usize::from(self.primary.is_some()) + usize::from(self.secondary.is_some());
        let other_wins =
            usize::from(other.primary.is_some()) + usize::from(other.secondary.is_some());
        if self_wins != other_wins {
            return self_wins > other_wins;
        }
        let self_used = self
            .primary
            .as_ref()
            .map(|w| w.used_percent)
            .unwrap_or(0.0)
            + self
                .secondary
                .as_ref()
                .map(|w| w.used_percent)
                .unwrap_or(0.0);
        let other_used = other
            .primary
            .as_ref()
            .map(|w| w.used_percent)
            .unwrap_or(0.0)
            + other
                .secondary
                .as_ref()
                .map(|w| w.used_percent)
                .unwrap_or(0.0);
        self_used >= other_used
    }

    pub fn credits_summary(&self) -> Option<String> {
        let c = self.credits.as_ref()?;
        if c.unlimited {
            return Some("Unlimited".to_string());
        }
        if !c.has_credits {
            return None;
        }
        match c.balance.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(bal) => {
                if bal.starts_with('$') {
                    Some(format!("Credits {bal}"))
                } else if bal.parse::<f64>().is_ok() {
                    Some(format!("Credits ${bal}"))
                } else {
                    Some(format!("Credits {bal}"))
                }
            }
            None => Some("Credits active".to_string()),
        }
    }

    pub fn format_plan_tier(&self) -> String {
        let raw = self.plan_type.as_deref().unwrap_or("").trim();
        if raw.is_empty() {
            return String::new();
        }
        match raw.to_ascii_lowercase().as_str() {
            "plus" => "ChatGPT Plus".to_string(),
            "pro" => "ChatGPT Pro".to_string(),
            "prolite" | "pro_lite" | "pro-lite" => "ChatGPT Pro Lite".to_string(),
            "team" => "ChatGPT Team".to_string(),
            "business" => "ChatGPT Business".to_string(),
            "enterprise" => "ChatGPT Enterprise".to_string(),
            "edu" => "ChatGPT Edu".to_string(),
            "free" => "ChatGPT Free".to_string(),
            _ => raw.to_string(),
        }
    }

    fn custom_limit_tag(&self) -> Option<String> {
        let id = self.limit_id.as_deref().map(str::trim).unwrap_or("");
        if id.is_empty() || id.eq_ignore_ascii_case("codex") || id.eq_ignore_ascii_case("default") {
            return None;
        }
        let slug: String = id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(24)
            .collect();
        (!slug.is_empty()).then_some(slug.to_ascii_lowercase())
    }

    fn bucket_from_window(
        &self,
        win: &CodexRateLimitWindow,
        is_primary: bool,
        now_utc: DateTime<Utc>,
    ) -> QuotaBucket {
        let default_mins: u64 = if is_primary { 300 } else { 10_080 };
        let effective_mins = win.window_minutes.filter(|&m| m > 0).unwrap_or(default_mins);
        let window_seconds = Some((effective_mins as i64).saturating_mul(60));
        let (id_span, label_span) = classify_window_span(effective_mins, is_primary);

        let custom_tag = self.custom_limit_tag();
        let id = match custom_tag.as_deref() {
            Some(tag) => format!("codex-{tag}-{id_span}"),
            None => format!("codex-{id_span}"),
        };
        let label = if let Some(name) = self
            .limit_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("codex"))
        {
            if name.to_ascii_lowercase().contains("codex") {
                format!("{name} {label_span}")
            } else {
                format!("Codex {name} {label_span}")
            }
        } else if let Some(tag) = custom_tag.as_deref() {
            format!("Codex ({tag}) {label_span}")
        } else {
            format!("Codex {label_span}")
        };

        let reset_time_utc = win.effective_reset_time(self.captured_at_utc);
        let reset_in_seconds = reset_time_utc
            .map(|rt| (rt - now_utc).num_seconds().max(0))
            .or_else(|| {
                win.resets_in_seconds.map(|r| {
                    let age = (now_utc - self.captured_at_utc).num_seconds().max(0);
                    (r - age).max(0)
                })
            });
        let expired = reset_time_utc.is_some_and(|rt| rt <= now_utc);

        QuotaBucket {
            id,
            label,
            remaining_fraction: Some(win.remaining_fraction()),
            remaining_amount: None,
            reset_time_utc,
            reset_in_seconds,
            window_seconds,
            disabled: expired,
            observed_at_utc: Some(self.captured_at_utc),
            anchor_day_key: None,
            anchor_day_units: None,
            pct_per_usd: None,
            calib_samples: 0,
            calib_ref_fraction: None,
            calib_ref_day_key: None,
            calib_ref_day_units: None,
            projected_remaining_fraction: None,
            delta_units_since_anchor: 0.0,
        }
    }

    pub fn to_quota_buckets(&self, now_utc: DateTime<Utc>) -> Vec<QuotaBucket> {
        let mut buckets = Vec::with_capacity(2);
        if let Some(ref primary) = self.primary {
            buckets.push(self.bucket_from_window(primary, true, now_utc));
        }
        if let Some(ref secondary) = self.secondary {
            buckets.push(self.bucket_from_window(secondary, false, now_utc));
        }
        buckets.sort_by(|a, b| {
            a.disabled
                .cmp(&b.disabled)
                .then_with(|| {
                    a.remaining_fraction
                        .unwrap_or(2.0)
                        .total_cmp(&b.remaining_fraction.unwrap_or(2.0))
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        buckets
    }

    pub fn to_provider_snapshot(&self, now_utc: DateTime<Utc>) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot {
            provider: QuotaProviderKind::Codex,
            captured_at_utc: self.captured_at_utc,
            plan_tier: self.format_plan_tier(),
            model_display: String::new(),
            source_note: "Codex CLI rollout rate_limits".to_string(),
            buckets: self.to_quota_buckets(now_utc),
            credits_summary: self.credits_summary(),
        }
    }
}

fn classify_window_span(window_minutes: u64, is_primary: bool) -> (String, String) {
    if window_minutes == 300 || (is_primary && (240..=360).contains(&window_minutes)) {
        return ("5h".to_string(), "5h".to_string());
    }
    if window_minutes == 10_080 || (6 * 1440..=8 * 1440).contains(&window_minutes) {
        return ("weekly".to_string(), "7d".to_string());
    }
    if window_minutes == 1440 {
        return ("daily".to_string(), "24h".to_string());
    }
    if (28 * 1440..=31 * 1440).contains(&window_minutes) {
        return ("monthly".to_string(), "30d".to_string());
    }
    if window_minutes % 1440 == 0 {
        let d = window_minutes / 1440;
        return (format!("{d}d"), format!("{d}d"));
    }
    if window_minutes % 60 == 0 {
        let h = window_minutes / 60;
        return (format!("{h}h"), format!("{h}h"));
    }
    (format!("{window_minutes}m"), format!("{window_minutes}m"))
}

/// [`QuotaProvider`] wrapping the freshest OpenAI Codex CLI `rate_limits` reading observed
/// across scanned local rollout logs.
#[derive(Debug, Clone, Default)]
pub struct CodexQuotaProvider {
    latest: Option<CodexRateLimitsSnapshot>,
}

impl CodexQuotaProvider {
    pub fn new(latest: Option<CodexRateLimitsSnapshot>) -> Self {
        Self { latest }
    }

    pub fn latest(&self) -> Option<&CodexRateLimitsSnapshot> {
        self.latest.as_ref()
    }

    pub fn update(&mut self, next: Option<CodexRateLimitsSnapshot>) -> bool {
        if self.latest == next {
            return false;
        }
        self.latest = next;
        true
    }

    /// Selects the single freshest snapshot (with at least one quota window) from an iterator.
    pub fn pick_freshest<'a>(
        iter: impl IntoIterator<Item = &'a CodexRateLimitsSnapshot>,
    ) -> Option<&'a CodexRateLimitsSnapshot> {
        let mut best: Option<&'a CodexRateLimitsSnapshot> = None;
        for cand in iter {
            if !cand.has_any_window() {
                continue;
            }
            if best.is_none_or(|cur| cand.is_fresher_than(cur)) {
                best = Some(cand);
            }
        }
        best
    }
}

impl QuotaProvider for CodexQuotaProvider {
    fn kind(&self) -> QuotaProviderKind {
        QuotaProviderKind::Codex
    }

    fn snapshot(&self, now_utc: DateTime<Utc>) -> Option<ProviderQuotaSnapshot> {
        let latest = self.latest.as_ref().filter(|s| s.has_any_window())?;
        Some(latest.to_provider_snapshot(now_utc))
    }
}
